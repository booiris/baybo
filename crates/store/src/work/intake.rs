//! Owner input facts. The acceptance event ID is also the durable receipt ID.
use baybo_model::event_log::EventSubject;
use baybo_model::{AttemptId, ChannelType, EventId, SessionId, WorkId};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{WorkAccess, WorkRow};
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
#[serde(tag = "intent", deny_unknown_fields)]
pub enum InputIntent {
    New {
        access: Option<WorkAccess>,
    },
    FollowUp {
        work_id: WorkId,
    },
    Answer {
        work_id: WorkId,
        question_id: AttemptId,
        evidence: Option<EffectEvidence>,
    },
}

impl InputIntent {
    pub fn target(self) -> Option<WorkId> {
        match self {
            Self::New { .. } => None,
            Self::FollowUp { work_id } | Self::Answer { work_id, .. } => Some(work_id),
        }
    }
}

domain_events! {
    "intake", receipt_subject(receipt_id) {
        SuperAgentInputAccepted(version = 1) {
            receipt_id: EventId,
            client_event_id: String,
            owner: String,
            super_agent_session_id: SessionId,
            intent: InputIntent,
            material_id: Uuid,
            content_digest: String,
        }
    }
}

impl SuperAgentInputAccepted {
    pub fn matches_target(&self, source: EventId, session: &SessionId, owner: &str) -> bool {
        self.receipt_id == source && self.matches_recipient(session, owner)
    }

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

    pub fn permits_assignment(&self, row: &WorkRow) -> bool {
        let agent = &row.spec.grant.agent;
        self.matches_recipient(&row.spec.super_agent_session_id, &agent.owner)
            && agent.channel == ChannelType::owner()
            && self.intent.target().is_none_or(|id| id == row.id)
            && match self.intent {
                InputIntent::New {
                    access: Some(limit),
                } => limit.permits(agent.access),
                _ => true,
            }
    }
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
    Stale,
    Full,
}

pub fn content_digest(text: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(text.as_bytes()))
}
