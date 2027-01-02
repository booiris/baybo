//! A receipt identifies one accepted owner input. Assignments are separate facts.
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use baybo_model::event_log::{EventPosition, EventRef, EventScope};
use baybo_model::{AttemptId, ChannelType, EventId, SessionId, WorkId};
use baybo_store::work::intake::{
    InputCommit, InputSnapshot, SuperAgentInputAccepted, content_digest,
};
use baybo_store::work::{Commit, WorkChange, WorkRow};
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    CurrentGrant, Deliverable, Error, Grant, Question, Result, SuperAgentManager, WorkAccess,
    WorkSpec, WorkState, decision::check_row_grant,
};

mod read;
pub mod route;
mod routing;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

pub use baybo_store::work::intake::{
    DecisionOrigin, EchoedInput, EffectEvidence, Excerpt, HandledAs, InputDisposition,
    IntakeLimits, MaterialUsage, SuperAgentInputDecided, WorkAction,
};
pub use read::{
    AcceptedInput, InputState, MAX_PAGE_SIZE, ReceiptProgress, WorkPage, WorkStatus, WorkView,
};
pub use routing::Routing;

pub const MAX_TEXT_BYTES: usize = 32 * 1024;
pub const DEFAULT_LIMITS: IntakeLimits = IntakeLimits {
    open_work: 256,
    pending_per_work: 256,
    materials: 100_000,
    material_bytes: 512 * 1024 * 1024,
};

pub struct IntakeConfig {
    pub manager: SuperAgentManager,
    pub owner: String,
    pub workspace: PathBuf,
    pub current_grant: CurrentGrant,
    pub limits: IntakeLimits,
    pub attempt_limit: NonZeroU32,
    pub calls_per_attempt: NonZeroU32,
    pub retry_limit: u8,
}

#[derive(Clone)]
pub struct Intake {
    config: Arc<IntakeConfig>,
    super_agent_session_id: SessionId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub receipt_id: EventId,
    pub work_ids: Vec<WorkId>,
}

/// Retries compare UUIDs. Chat point lookups compare the original spelling.
#[derive(serde::Deserialize)]
#[serde(try_from = "String")]
pub struct ClientEventId {
    uuid: Uuid,
    original: String,
}

impl TryFrom<String> for ClientEventId {
    type Error = uuid::Error;

    fn try_from(original: String) -> std::result::Result<Self, Self::Error> {
        let uuid = Uuid::try_parse(&original)?;
        Ok(Self { uuid, original })
    }
}

impl From<Uuid> for ClientEventId {
    fn from(uuid: Uuid) -> Self {
        Self {
            uuid,
            original: uuid.to_string(),
        }
    }
}

impl Intake {
    pub fn from_config(config: IntakeConfig) -> Result<Self> {
        let scope = &config.manager.scope;
        if scope.0.trim().is_empty()
            || config.owner.trim().is_empty()
            || !config.workspace.is_absolute()
        {
            return Err(Error::InvalidSpec);
        }
        // The trusted manager scope already includes the persistent node and owner.
        // "super-agent-" is reserved for private Worker sessions.
        let digest = Sha256::digest(scope.0.as_bytes());
        Ok(Self {
            super_agent_session_id: SessionId::from(format!("superagent-session-{digest:x}")),
            config: Arc::new(config),
        })
    }

    pub fn scope(&self) -> &EventScope {
        &self.config.manager.scope
    }

    pub fn owner(&self) -> &str {
        &self.config.owner
    }

    pub fn workspace(&self) -> &Path {
        &self.config.workspace
    }

    pub fn super_agent_session_id(&self) -> &SessionId {
        &self.super_agent_session_id
    }

    async fn owned(&self, id: WorkId) -> Result<WorkRow> {
        let row = self.config.manager.row(id).await?;
        if row.spec.grant.agent.owner != self.owner()
            || row.spec.super_agent_session_id != self.super_agent_session_id
            || row.spec.grant.agent.channel != ChannelType::owner()
        {
            return Err(Error::NotFound);
        }
        Ok(row)
    }

    fn authorize(&self, row: &WorkRow) -> Result<()> {
        if row.spec.grant.agent.workspace != self.config.workspace {
            return Err(Error::Denied);
        }
        let current = (self.config.current_grant)(row.id);
        check_row_grant(row, current.as_ref().map_err(|e| *e), Utc::now())?;
        Ok(())
    }

    fn new_grant(
        &self,
        id: WorkId,
        access: Option<WorkAccess>,
        now: DateTime<Utc>,
    ) -> Result<Grant> {
        let mut grant = (self.config.current_grant)(id)?;
        let agent = &mut grant.agent;
        if !agent.valid()
            || agent.owner != self.owner()
            || agent.channel != ChannelType::owner()
            || agent.workspace != self.config.workspace
            || grant.revision == 0
            || grant.expires_at <= now
        {
            return Err(Error::Denied);
        }
        let requested = access.unwrap_or(agent.access);
        if !agent.access.permits(requested) {
            return Err(Error::Denied);
        }
        agent.access = requested;
        grant.project_run = None;
        Ok(grant)
    }

    /// The authenticated boundary applies inbound leak rules before passing text here.
    pub async fn accept(
        &self,
        client_event_id: impl Into<ClientEventId>,
        text: String,
    ) -> Result<Receipt> {
        let ClientEventId { uuid, original } = client_event_id.into();
        if text.trim().is_empty() || text.len() > MAX_TEXT_BYTES || uuid.is_nil() {
            return Err(Error::InvalidRequest);
        }
        let input = SuperAgentInputAccepted {
            receipt_id: EventId::new(),
            client_event_id: original,
            owner: self.owner().to_owned(),
            super_agent_session_id: self.super_agent_session_id.clone(),
            material_id: Uuid::new_v4(),
            content_digest: content_digest(&text),
        };
        match self
            .config
            .manager
            .store
            .accept(self.scope(), &input, text, self.config.limits)
            .await?
        {
            InputCommit::Saved => {
                self.config.manager.session_wake().notify_one();
                Ok(Receipt {
                    receipt_id: input.receipt_id,
                    work_ids: Vec::new(),
                })
            }
            InputCommit::Existing(saved) => {
                self.check_recipient(&saved)?;
                if saved.content_digest != input.content_digest {
                    return Err(Error::InputConflict);
                }
                let snapshot = self.snapshot(&saved).await?;
                Ok(Receipt::from_snapshot(saved.receipt_id, &snapshot))
            }
            InputCommit::Full => Err(Error::Full),
        }
    }
}
