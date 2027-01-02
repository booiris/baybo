//! Owner input facts. The acceptance event ID is also the durable receipt ID.
use baybo_model::event_log::EventSubject;
use baybo_model::{AttemptId, ChannelType, EventId, SessionId, TurnId, WorkId};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{WorkAccess, WorkInputAssigned, WorkRow};
use crate::event_log::{LoggedEvent, domain_events};

fn receipt_subject(receipt_id: &EventId) -> EventSubject {
    EventSubject::new("receipt", receipt_id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EffectEvidence {
    ConfirmedApplied,
    ConfirmedNotApplied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HandledAs {
    Reply,
    Clarification,
    Status,
    Changed,
    AtCapacity,
    Unavailable,
    StopPrompt {
        work_id: WorkId,
        version: u64,
    },
    Stop {
        work_id: WorkId,
        version: u64,
        prompt: EventId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum WorkAction {
    Create {
        work_id: WorkId,
        access: Option<WorkAccess>,
    },
    Supplement {
        work_id: WorkId,
        version: u64,
    },
    Answer {
        work_id: WorkId,
        version: u64,
        question_id: AttemptId,
    },
}

impl WorkAction {
    pub fn work_id(self) -> WorkId {
        match self {
            Self::Create { work_id, .. }
            | Self::Supplement { work_id, .. }
            | Self::Answer { work_id, .. } => work_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum InputDisposition {
    Handled(HandledAs),
    Assigned {
        actions: Vec<WorkAction>,
        // Only a trusted verification can supply evidence, for one answer.
        #[serde(skip_serializing_if = "Option::is_none")]
        verification: Option<EffectEvidence>,
    },
}

impl InputDisposition {
    pub fn actions(&self) -> &[WorkAction] {
        match self {
            Self::Handled(_) => &[],
            Self::Assigned { actions, .. } => actions,
        }
    }
}

/// Byte ranges in the verified owner material, in assignment order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Excerpt {
    pub start: usize,
    pub end: usize,
    pub prior: Option<ClarifiedExcerpt>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClarifiedExcerpt {
    pub receipt: EventId,
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ReplyEvidence {
    Text {
        digest: String,
    },
    Guarded {
        digest: String,
        work: Vec<WorkId>,
        denied: String,
    },
    Stop {
        cancelled: String,
        finished: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum DecisionOrigin {
    Route {
        turn_id: TurnId,
        attempt: u8,
        excerpts: Vec<Excerpt>,
        reply: Option<ReplyEvidence>,
    },
    Trusted,
}

domain_events! {
    "intake", receipt_subject(receipt_id) {
        SuperAgentInputAccepted(version = 1) {
            receipt_id: EventId,
            client_event_id: String,
            owner: String,
            super_agent_session_id: SessionId,
            material_id: Uuid,
            content_digest: String,
        }
        SuperAgentInputDecided(version = 2) {
            receipt_id: EventId,
            ordinal: i64,
            disposition: InputDisposition,
            origin: DecisionOrigin,
        }
        StopPromptDelivered(version = 1) {
            receipt_id: EventId,
            prompt: EventId,
            ordinal: i64,
        }
    }
}

impl SuperAgentInputAccepted {
    pub fn matches_recipient(&self, session: &SessionId, owner: &str) -> bool {
        self.super_agent_session_id == *session
            && self.owner == owner
            && !self.client_event_id.is_empty()
            && self.client_event_id.trim() == self.client_event_id
    }

    pub fn client_uuid(&self) -> Result<Uuid, uuid::Error> {
        Uuid::try_parse(&self.client_event_id)
    }

    pub fn key(client_event_id: Uuid) -> String {
        format!("accept:{client_event_id}")
    }

    pub fn matches_source(&self, source: &LoggedEvent) -> bool {
        source.reference.id == self.receipt_id
            && source.cause.is_none()
            && self
                .client_uuid()
                .is_ok_and(|id| !id.is_nil() && source.dedup_key == Self::key(id))
    }

    pub fn matches_work(&self, row: &WorkRow) -> bool {
        let agent = &row.spec.grant.agent;
        self.matches_recipient(&row.spec.super_agent_session_id, &agent.owner)
            && agent.channel == ChannelType::owner()
    }
}

impl SuperAgentInputDecided {
    pub fn reply(&self) -> Option<HandledAs> {
        match (&self.disposition, &self.origin) {
            (InputDisposition::Handled(kind), DecisionOrigin::Route { .. }) => Some(*kind),
            _ => None,
        }
    }

    pub fn matches_source(&self, event: &LoggedEvent) -> bool {
        event.cause == Some(self.receipt_id) && event.dedup_key == Self::key(self.receipt_id)
    }

    pub fn key(receipt: EventId) -> String {
        format!("decide:{receipt}")
    }
}

impl StopPromptDelivered {
    pub fn key(prompt: EventId) -> String {
        format!("stop-prompt:{prompt}")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EchoedInput {
    pub source: baybo_model::event_log::EventRef,
    pub ordinal: i64,
}

pub struct InputSnapshot {
    pub ordinal: Option<i64>,
    pub decision: Option<SuperAgentInputDecided>,
    pub assignments: Vec<(WorkInputAssigned, WorkRow)>,
}

pub struct RouteWindow {
    pub incomplete: bool,
    pub work: Vec<WorkRow>,
    pub stop_prompt: Option<EventId>,
}

#[derive(Clone, Copy)]
pub struct IntakeLimits {
    pub open_work: u32,
    pub pending_per_work: u32,
    pub materials: u32,
    pub material_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaterialUsage {
    pub count: u64,
    pub bytes: u64,
    /// Includes writes in progress. These counts are never authority to unlink bytes.
    pub unreferenced_count: u64,
    pub unreferenced_bytes: u64,
}

pub enum InputCommit {
    Saved,
    Existing(SuperAgentInputAccepted),
    Full,
}

pub fn content_digest(text: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(text.as_bytes()))
}
