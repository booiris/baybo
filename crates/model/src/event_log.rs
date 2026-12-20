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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BusinessEvent {
    Project(ProjectEvent),
    Work(WorkEvent),
    Cron(CronEvent),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueRunOutcome {
    Done,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ProjectEvent {
    IssueRunSettled {
        project_id: ProjectId,
        issue_id: IssueId,
        run_id: IssueRunId,
        timeline_id: IssueEventId,
        outcome: IssueRunOutcome,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum WorkEvent {
    InputAssigned {
        work_id: WorkId,
        input_seq: u64,
        source_event_id: EventId,
    },
    AttemptClaimed {
        work_id: WorkId,
        attempt_id: AttemptId,
        session_id: SessionId,
        turn_id: TurnId,
        through_seq: u64,
    },
    AttemptEnded {
        work_id: WorkId,
        attempt_id: AttemptId,
        turn_id: TurnId,
    },
    Completed {
        work_id: WorkId,
        result_version: u64,
    },
    NotificationRequested {
        work_id: WorkId,
        result_version: u64,
        home_session_id: SessionId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum CronEvent {
    ExecutionRecorded {
        job_id: String,
        execution_id: String,
        scheduled_fire_time: DateTime<Utc>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventKind {
    IssueRunSettled,
    WorkInputAssigned,
    AttemptClaimed,
    AttemptEnded,
    WorkCompleted,
    NotificationRequested,
    CronExecutionRecorded,
}

impl BusinessEvent {
    pub fn kind(&self) -> EventKind {
        match self {
            Self::Project(ProjectEvent::IssueRunSettled { .. }) => EventKind::IssueRunSettled,
            Self::Work(event) => match event {
                WorkEvent::InputAssigned { .. } => EventKind::WorkInputAssigned,
                WorkEvent::AttemptClaimed { .. } => EventKind::AttemptClaimed,
                WorkEvent::AttemptEnded { .. } => EventKind::AttemptEnded,
                WorkEvent::Completed { .. } => EventKind::WorkCompleted,
                WorkEvent::NotificationRequested { .. } => EventKind::NotificationRequested,
            },
            Self::Cron(CronEvent::ExecutionRecorded { .. }) => EventKind::CronExecutionRecorded,
        }
    }

    pub fn subject(&self) -> EventSubject {
        match self {
            Self::Project(ProjectEvent::IssueRunSettled { run_id, .. }) => {
                EventSubject::IssueRun(run_id.clone())
            }
            Self::Work(
                WorkEvent::InputAssigned { work_id, .. }
                | WorkEvent::AttemptClaimed { work_id, .. }
                | WorkEvent::AttemptEnded { work_id, .. }
                | WorkEvent::Completed { work_id, .. }
                | WorkEvent::NotificationRequested { work_id, .. },
            ) => EventSubject::Work(*work_id),
            Self::Cron(CronEvent::ExecutionRecorded { job_id, .. }) => {
                EventSubject::CronJob(job_id.clone())
            }
        }
    }
}
