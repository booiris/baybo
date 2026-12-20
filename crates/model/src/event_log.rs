//! Business facts shared across domains. Only the producer owns the payload schema.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    AttemptId, EventId, IssueEventId, IssueId, IssueRunId, ProjectId, SessionId, TurnId, WorkId,
};

/// Zero denotes the start of the log. Committed positions can have gaps.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct EventPosition(pub i64);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EventScope(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventSubject {
    IssueRun(IssueRunId),
    Work(WorkId),
    CronJob(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventRef {
    pub id: EventId,
    pub position: EventPosition,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventFact {
    pub scope: EventScope,
    pub dedup_key: String,
    pub cause: Option<EventId>,
    pub occurred_at: DateTime<Utc>,
    pub event: BusinessEvent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueRunOutcome {
    Done,
    Failed,
    Cancelled,
}

// Payload tags and indexed kinds can differ. WorkEvent::InputAssigned
// uses the log kind WorkInputAssigned.
macro_rules! business_events {
    ($(
        $(#[$domain_attr:meta])*
        $domain:ident($events:ident, $producer:literal) {
            $(
                $(#[$attr:meta])*
                $variant:ident => $kind:ident $(as $name:literal)?
                (version = $version:literal, subject = $subject:ident($id:ident))
                { $($fields:tt)* }
            )+
        }
    )+) => {
        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        pub enum BusinessEvent {
            $($(#[$domain_attr])* $domain($events),)+
        }

        $(
            #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
            #[serde(deny_unknown_fields)]
            pub enum $events {
                $($(#[$attr])* $variant { $($fields)* },)+
            }
        )+

        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum EventKind {
            $($($kind,)+)+
        }

        $($(const _: () = assert!($version > 0);)+)+

        impl BusinessEvent {
            pub fn kind(&self) -> EventKind {
                match self {
                    $($(Self::$domain($events::$variant { .. }) => EventKind::$kind,)+)+
                }
            }

            pub fn subject(&self) -> EventSubject {
                match self {
                    $($(
                        Self::$domain($events::$variant { $id, .. }) =>
                            EventSubject::$subject($id.to_owned()),
                    )+)+
                }
            }
        }

        impl EventKind {
            pub const fn producer(self) -> &'static str {
                match self {
                    $($(Self::$kind)|+ => $producer,)+
                }
            }

            pub const fn as_str(self) -> &'static str {
                match self {
                    $($(Self::$kind => business_events!(@name $kind $($name)?),)+)+
                }
            }

            pub const fn schema_version(self) -> u32 {
                match self {
                    $($(Self::$kind => $version,)+)+
                }
            }
        }
    };
    (@name $kind:ident) => { stringify!($kind) };
    (@name $kind:ident $name:literal) => { $name };
}

business_events! {
    Project(ProjectEvent, "project") {
        IssueRunSettled => IssueRunSettled(version = 1, subject = IssueRun(run_id)) {
            project_id: ProjectId,
            issue_id: IssueId,
            run_id: IssueRunId,
            timeline_id: IssueEventId,
            outcome: IssueRunOutcome,
        }
    }
    Work(WorkEvent, "work") {
        InputAssigned => WorkInputAssigned(version = 1, subject = Work(work_id)) {
            work_id: WorkId,
            input_seq: u64,
            source_event_id: EventId,
        }
        AttemptClaimed => AttemptClaimed(version = 1, subject = Work(work_id)) {
            work_id: WorkId,
            attempt_id: AttemptId,
            session_id: SessionId,
            turn_id: TurnId,
            through_seq: u64,
        }
        AttemptEnded => AttemptEnded(version = 1, subject = Work(work_id)) {
            work_id: WorkId,
            attempt_id: AttemptId,
            turn_id: TurnId,
        }
        Completed => WorkCompleted(version = 1, subject = Work(work_id)) {
            work_id: WorkId,
            result_version: u64,
        }
        NotificationRequested => NotificationRequested(version = 1, subject = Work(work_id)) {
            work_id: WorkId,
            result_version: u64,
            home_session_id: SessionId,
        }
    }
    Cron(CronEvent, "cron") {
        ExecutionRecorded => CronExecutionRecorded(version = 1, subject = CronJob(job_id)) {
            job_id: String,
            execution_id: String,
            scheduled_fire_time: DateTime<Utc>,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Deserialize, EventSubject, IssueRunId, Serialize};

    #[test]
    fn rust_renames_preserve_tags_and_versions_are_per_kind() {
        business_events! {
            #[serde(rename = "Project")]
            Board(BoardEvent, "project") {
                #[serde(rename = "Closed")]
                Settled => RunSettled as "RunClosed"(version = 2, subject = IssueRun(run_id)) {
                    run_id: IssueRunId,
                }
                Started => Started(version = 1, subject = IssueRun(run_id)) {
                    run_id: IssueRunId,
                }
            }
        }

        let payload = r#"{"Project":{"Closed":{"run_id":"r1"}}}"#;
        let event: BusinessEvent = serde_json::from_str(payload).unwrap();
        assert_eq!(serde_json::to_string(&event).unwrap(), payload);
        assert_eq!(event.kind(), EventKind::RunSettled);
        assert_eq!(
            event.subject(),
            EventSubject::IssueRun(IssueRunId::from("r1"))
        );
        assert_eq!(event.kind().producer(), "project");
        assert_eq!(event.kind().as_str(), "RunClosed");
        assert_eq!(event.kind().schema_version(), 2);
        assert_eq!(EventKind::Started.as_str(), "Started");
        assert_eq!(EventKind::Started.schema_version(), 1);
    }
}
