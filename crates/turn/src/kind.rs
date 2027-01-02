//! `TurnInputKind`, `TurnInput`, `TurnOutput`.
//!
//! A turn carries two orthogonal descriptors, each with a single
//! source of truth:
//! - **input kind** ([`TurnInputKind`]) — what payload fed it; a
//!   projection of [`TurnInput`].
//! - **origin** ([`baybo_model::TriggerKind`], stored on `Turn`) — the
//!   owning session's root trigger, recorded as-is at creation. Not
//!   asserted against the payload: a maintenance turn runs inside a
//!   `User`-trigger session and records `origin = User` honestly.

use baybo_model::{AttemptId, ContentBlock, EventId, SessionId, TurnId, WorkId};
use baybo_store::work::{Attempt, Deliverable, Grant, WorkInputAssigned};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::num::NonZeroU32;

/// What payload fed this turn, projected from [`TurnInput`] for display
/// and kind-level predicates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnInputKind {
    UserChat,
    Cron,
    CronNotification,
    Compact,
    Spawned,
    SubagentNotification,
    /// One execution of a board issue by its assignee.
    IssueRun,
    SuperAgentRoute,
    SuperAgentRun,
    /// Continuation of a turn whose ask was answered after the asking actor
    /// was gone: the chat Resume door. Applies the answers, then carries on
    /// with the conversation and ends in a reply.
    Resume,
    /// A door's prelude: put a result on the transcript for every ask the
    /// session left unapplied, before the door's own turn. Calls no LLM and
    /// produces no reply.
    AskSettlement,
}

impl TurnInputKind {
    /// Whether a turn of this kind is a **chat turn** — see
    /// [`crate::Turn::is_chat_turn`], which delegates here so the two can't
    /// drift. Kind-level because display surfaces (the trace viewer) receive
    /// the projected kind, not the `TurnInput` payload.
    ///
    /// An ask settlement counts: it can re-execute a call the user approved,
    /// and `/stop` and the issue-run stopper find the turn to cancel through
    /// this predicate.
    pub fn is_chat_turn(self) -> bool {
        !matches!(self, Self::Compact | Self::CronNotification)
    }

    /// A human can see and answer asks raised by this turn.
    pub fn is_attended(self) -> bool {
        match self {
            Self::UserChat
            | Self::SubagentNotification
            | Self::Compact
            | Self::Resume
            | Self::AskSettlement
            | Self::IssueRun => true,
            Self::Cron
            | Self::CronNotification
            | Self::Spawned
            | Self::SuperAgentRun
            | Self::SuperAgentRoute => false,
        }
    }

    /// The user is directly in this conversation, so a failure surfaces to
    /// them as a notice.
    pub fn is_user_facing(self) -> bool {
        matches!(self, Self::UserChat | Self::Resume)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContentInput {
    pub content: Vec<ContentBlock>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CronInput {
    pub action_payload: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpawnedInput {
    pub initial_prompt: Vec<ContentBlock>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueRunInput {
    pub run_id: baybo_model::IssueRunId,
    /// The dispatcher reads the card before checkout and Turn creation.
    pub briefed_at: chrono::DateTime<chrono::Utc>,
    pub brief: Vec<ContentBlock>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResumeInput {
    pub resumed_turn_id: TurnId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Verification {
    pub question_id: AttemptId,
    pub answer: WorkInputAssigned,
}

/// The exact echo and the digest of the bounded read-only model context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuperAgentRouteInput {
    pub echo: baybo_store::work::intake::EchoedInput,
    pub attempt: u8,
    pub context_digest: String,
}

/// Complete frozen claim. Only references travel with the Turn input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuperAgentRunInput {
    pub work_id: WorkId,
    pub session_id: SessionId,
    pub attempt: Attempt,
    pub goal: EventId,
    pub required: Deliverable,
    pub grant: Grant,
    pub call_limit: NonZeroU32,
    /// Resolve before acting on the batch. This grants no permission to retry.
    pub verification: Option<Verification>,
    pub inputs: Vec<WorkInputAssigned>,
}

impl SuperAgentRunInput {
    pub fn turn_spec(&self) -> crate::TurnSpec {
        crate::TurnSpec {
            session_id: self.session_id.clone(),
            origin: baybo_model::TriggerKind::SuperAgentWork,
            input: TurnInput::SuperAgentRun(Box::new(self.clone())),
            parent_turn_id: None,
        }
    }
}

/// What initially fed this turn.
///
/// `CronInput::action_payload` is an opaque trace blob written by the cron
/// router (currently `{cron_job_id, prompt}`). Kept as `Value` here so
/// `baybo-turn` does not depend on `baybo-cron`, which would invert the
/// layer order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnInput {
    UserChat(ContentInput),
    Cron(CronInput),
    /// Delivery of a one-shot cron fire's result into the conversation that
    /// scheduled it. Runs **no inference** — the actor appends the framed
    /// result and dispatches it — but opens a real turn so the delivery has
    /// lifecycle, and so its `Completed { reply_ordinal }` edge drives the
    /// push dispatcher off the row it just appended (the same durable-row
    /// contract as a user turn). `content` is the notification as persisted.
    CronNotification(ContentInput),
    /// User-requested foreground compaction (`/compact`). It opens a real turn
    /// so compression steps and spans have lifecycle, but it is not a chat
    /// turn and must not drive TurnState or push notifications.
    Compact,
    Spawned(SpawnedInput),
    /// The parent session's autonomous turn reacting to one or more
    /// finished background subagents. Allowed under any root trigger
    /// (like `Spawned`); `content` is the synthesized XML notification.
    SubagentNotification(ContentInput),
    /// One execution of a board issue. The run id rides in the payload so
    /// a session hosting several runs can still say which turn belongs to
    /// which — the reconcile path has no other way to tell them apart.
    IssueRun(IssueRunInput),
    SuperAgentRoute(SuperAgentRouteInput),
    SuperAgentRun(Box<SuperAgentRunInput>),
    /// Continuation of `resumed_turn_id`, the turn that parked on asks,
    /// after they were answered with no live actor to receive the answers.
    /// Which asks it applied is the ledger's to say (every unapplied ask of
    /// the session), not the payload's.
    Resume(ResumeInput),
    /// A door's prelude settling the session's unapplied asks. No payload:
    /// what it settles is whatever the ledger holds when it runs.
    AskSettlement,
}

impl TurnInput {
    pub fn input_kind(&self) -> TurnInputKind {
        match self {
            TurnInput::UserChat(_) => TurnInputKind::UserChat,
            TurnInput::Cron(_) => TurnInputKind::Cron,
            TurnInput::CronNotification(_) => TurnInputKind::CronNotification,
            TurnInput::Compact => TurnInputKind::Compact,
            TurnInput::Spawned(_) => TurnInputKind::Spawned,
            TurnInput::SubagentNotification(_) => TurnInputKind::SubagentNotification,
            TurnInput::IssueRun(_) => TurnInputKind::IssueRun,
            TurnInput::SuperAgentRoute(_) => TurnInputKind::SuperAgentRoute,
            TurnInput::SuperAgentRun(_) => TurnInputKind::SuperAgentRun,
            TurnInput::Resume(_) => TurnInputKind::Resume,
            TurnInput::AskSettlement => TurnInputKind::AskSettlement,
        }
    }
}

/// What the turn produced as its contractual output (the value that
/// acceptance / review workflows judge against).
///
/// Progress messages emitted **mid-turn** do not live here — they are in
/// the trace tree, indexed by `Turn.emitted_span_ids`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnOutput {
    /// The final user-facing reply (for chat-style turns). `ordinal` is the
    /// persisted `session_messages.ordinal` of that reply row, captured from the
    /// store append; it rides the `Completed` lifecycle event so the push
    /// dispatcher reads exactly this reply without a read-after-write poll.
    /// `None` means no reply ordinal was recorded.
    Message {
        content: Vec<ContentBlock>,
        ordinal: Option<i64>,
    },
    /// Structured payload (for tool-direct cron jobs, maintenance turns whose
    /// product is structured data, etc.).
    Structured { value: Value },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_kind_matches_variant() {
        let i = TurnInput::UserChat(ContentInput { content: vec![] });
        assert_eq!(i.input_kind(), TurnInputKind::UserChat);

        let i = TurnInput::Cron(CronInput {
            action_payload: serde_json::json!({}),
        });
        assert_eq!(i.input_kind(), TurnInputKind::Cron);

        let i = TurnInput::Compact;
        assert_eq!(i.input_kind(), TurnInputKind::Compact);

        let i = TurnInput::Spawned(SpawnedInput {
            initial_prompt: vec![],
        });
        assert_eq!(i.input_kind(), TurnInputKind::Spawned);

        let i = TurnInput::SubagentNotification(ContentInput { content: vec![] });
        assert_eq!(i.input_kind(), TurnInputKind::SubagentNotification);

        assert_eq!(resume_input().input_kind(), TurnInputKind::Resume);
        assert_eq!(
            TurnInput::AskSettlement.input_kind(),
            TurnInputKind::AskSettlement
        );
    }

    fn resume_input() -> TurnInput {
        TurnInput::Resume(ResumeInput {
            resumed_turn_id: TurnId::new(),
        })
    }

    #[test]
    fn attendedness_and_user_facing_follow_the_spec_table() {
        use TurnInputKind::*;
        for (kind, attended, user_facing, chat) in [
            (UserChat, true, true, true),
            (Resume, true, true, true),
            (AskSettlement, true, false, true),
            (SubagentNotification, true, false, true),
            (Compact, true, false, false),
            (IssueRun, true, false, true),
            (SuperAgentRoute, false, false, true),
            (SuperAgentRun, false, false, true),
            (Cron, false, false, true),
            (CronNotification, false, false, false),
            (Spawned, false, false, true),
        ] {
            assert_eq!(kind.is_attended(), attended, "{kind:?} attended");
            assert_eq!(kind.is_user_facing(), user_facing, "{kind:?} user-facing");
            assert_eq!(kind.is_chat_turn(), chat, "{kind:?} chat turn");
        }
    }

    #[test]
    fn issue_run_requires_brief_time() {
        let fields = serde_json::json!({
            "run_id": baybo_model::IssueRunId::generate(),
            "brief": [],
        });
        let error = serde_json::from_value::<IssueRunInput>(fields).unwrap_err();
        assert!(error.to_string().contains("briefed_at"));
    }

    #[test]
    fn input_round_trips_through_serde_and_storage() {
        use crate::Turn;
        use baybo_model::{IssueRunId, SessionId, TriggerKind};

        for input in [
            TurnInput::UserChat(ContentInput { content: vec![] }),
            TurnInput::Cron(CronInput {
                action_payload: serde_json::json!({"cron_job_id": "c1", "kind": "nested"}),
            }),
            TurnInput::CronNotification(ContentInput { content: vec![] }),
            TurnInput::Compact,
            TurnInput::Spawned(SpawnedInput {
                initial_prompt: vec![ContentBlock::Text("task".into())],
            }),
            TurnInput::SubagentNotification(ContentInput { content: vec![] }),
            TurnInput::IssueRun(IssueRunInput {
                run_id: IssueRunId::generate(),
                briefed_at: chrono::Utc::now(),
                brief: vec![],
            }),
            TurnInput::SuperAgentRoute(SuperAgentRouteInput {
                echo: baybo_store::work::intake::EchoedInput {
                    source: baybo_model::event_log::EventRef {
                        id: EventId::new(),
                        position: baybo_model::event_log::EventPosition(12),
                    },
                    ordinal: 5,
                },
                attempt: 1,
                context_digest: "digest".into(),
            }),
            resume_input(),
            TurnInput::AskSettlement,
        ] {
            let s = serde_json::to_string(&input).unwrap();
            let back: TurnInput = serde_json::from_str(&s).unwrap();
            assert_eq!(back, input);
            let turn = Turn::new(SessionId::from("s"), TriggerKind::User, input, None);
            let row = turn.to_row().unwrap();
            let mut expected = serde_json::to_value(&turn.input).unwrap();
            assert_eq!(
                expected.as_object_mut().unwrap().remove("kind").unwrap(),
                row.header.kind
            );
            assert_eq!(serde_json::from_str::<Value>(&row.input).unwrap(), expected);
            assert_eq!(
                serde_json::to_value(turn.input_kind()).unwrap(),
                row.header.kind
            );
            assert_eq!(Turn::from_row(row).unwrap().input, turn.input);
        }
    }

    #[test]
    fn output_round_trips_through_serde() {
        let o = TurnOutput::Message {
            content: vec![],
            ordinal: None,
        };
        let s = serde_json::to_string(&o).unwrap();
        let _: TurnOutput = serde_json::from_str(&s).unwrap();
    }
}
