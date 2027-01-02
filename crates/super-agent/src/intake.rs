//! A receipt identifies one accepted owner input. Assignments are separate facts.
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use baybo_model::event_log::EventScope;
use baybo_model::{ChannelType, EventId, SessionId, WorkId};
use baybo_store::work::intake::{InputCommit, SuperAgentInputAccepted, content_digest};
use baybo_store::work::{WorkChange, WorkRow};
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    CurrentGrant, Deliverable, Error, Grant, MAX_CONFLICTS, Question, Result, SuperAgentManager,
    WorkAccess, WorkSpec, WorkState, decision::check_row_grant,
};

mod read;

pub use baybo_store::work::intake::{EffectEvidence, InputIntent, IntakeLimits, MaterialUsage};
pub use read::{AcceptedInput, MAX_PAGE_SIZE, WorkPage, WorkStatus, WorkView};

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

    async fn plan(
        &self,
        id: WorkId,
        input: &SuperAgentInputAccepted,
        now: DateTime<Utc>,
    ) -> Result<(WorkRow, WorkChange)> {
        let source = input.receipt_id;
        if let InputIntent::New { access } = input.intent {
            let spec = WorkSpec {
                goal: source,
                required: Deliverable::Summary,
                super_agent_session_id: self.super_agent_session_id.clone(),
                grant: self.new_grant(id, access, now)?,
                notify: true,
                attempt_limit: self.config.attempt_limit.get(),
                calls_per_attempt: self.config.calls_per_attempt,
                retry_limit: self.config.retry_limit,
            };
            return Ok((
                self.config.manager.new_row(id, spec, now)?,
                WorkChange::Create(source),
            ));
        }
        let mut row = self.owned(id).await?;
        self.authorize(&row)?;
        let answer = if let InputIntent::Answer {
            question_id,
            evidence,
            ..
        } = input.intent
        {
            let verify = matches!(
                row.state,
                WorkState::WaitingUser {
                    question: Question::VerifyEffects,
                    ..
                }
            );
            if verify != evidence.is_some() {
                return Err(Error::InvalidInput);
            }
            // Bind the ceiling to this Work, including retries and later input
            // batches that no longer carry the verification material.
            if evidence == Some(EffectEvidence::ConfirmedApplied)
                && row.spec.grant.agent.access == WorkAccess::Inherit
            {
                row.spec.grant.agent.access = WorkAccess::ReadOnly;
            }
            Some(question_id)
        } else {
            None
        };
        let change = SuperAgentManager::add_source(&mut row, source, answer, None, now)?;
        // A full batch must still admit the answer needed to resume verification.
        if answer.is_none()
            && row.input_seq - row.consumed_seq > u64::from(self.config.limits.pending_per_work)
        {
            return Err(Error::Full);
        }
        Ok((row, change))
    }

    async fn replay(
        &self,
        saved: SuperAgentInputAccepted,
        intent: InputIntent,
        digest: &str,
    ) -> Result<Receipt> {
        self.check_recipient(&saved)?;
        if saved.intent != intent || saved.content_digest != digest {
            return Err(Error::InputConflict);
        }
        let (receipt, _) = self.assigned_work(&saved).await?;
        Ok(receipt)
    }

    /// The authenticated boundary applies inbound leak rules before passing text here.
    /// Supply a nonblocking scheduler hint. The Worker owns a reader built from this
    /// intake, so retaining its control handle here would create an Arc cycle.
    pub async fn accept(
        &self,
        client_event_id: impl Into<ClientEventId>,
        intent: InputIntent,
        text: String,
        wake: impl FnOnce(),
    ) -> Result<Receipt> {
        let ClientEventId { uuid, original } = client_event_id.into();
        if text.trim().is_empty() || text.len() > MAX_TEXT_BYTES || uuid.is_nil() {
            return Err(Error::InvalidRequest);
        }
        let store = &self.config.manager.store;
        let scope = self.scope();
        let digest = content_digest(&text);
        if let Some(saved) = store.accepted(scope, uuid).await? {
            return self.replay(saved, intent, &digest).await;
        }
        let work_id = match intent.target() {
            Some(target) => target,
            None => WorkId::new(),
        };
        let input = SuperAgentInputAccepted {
            receipt_id: EventId::new(),
            client_event_id: original,
            owner: self.owner().to_owned(),
            super_agent_session_id: self.super_agent_session_id.clone(),
            intent,
            material_id: Uuid::new_v4(),
            content_digest: digest,
        };
        let replay = |saved| self.replay(saved, intent, &input.content_digest);
        let mut pending = Some(text);
        for _ in 0..MAX_CONFLICTS {
            let (row, change) = match self.plan(work_id, &input, Utc::now()).await {
                Ok(plan) => plan,
                Err(err) => {
                    // A concurrent answer may already have closed this very question.
                    return match store.accepted(scope, uuid).await? {
                        Some(saved) => replay(saved).await,
                        None => Err(err),
                    };
                }
            };
            if let Some(text) = pending.take() {
                let creates = u32::from(matches!(change, WorkChange::Create(_)));
                match store
                    .stage_input(scope, &input, text, creates, self.config.limits)
                    .await?
                {
                    InputCommit::Saved => {}
                    InputCommit::Existing(saved) => return replay(saved).await,
                    InputCommit::Full => return Err(Error::Full),
                    InputCommit::Stale => return Err(Error::Contended),
                }
            }
            if let Err(err) = self.authorize(&row) {
                return match store.accepted(scope, uuid).await? {
                    Some(saved) => replay(saved).await,
                    None => Err(err),
                };
            }
            match store
                .accept(
                    scope,
                    &input,
                    vec![(row, change)],
                    self.config.limits,
                    Utc::now(),
                )
                .await?
            {
                InputCommit::Saved => {
                    self.config.manager.session_wake().notify_one();
                    wake();
                    return Ok(Receipt {
                        receipt_id: input.receipt_id,
                        work_ids: vec![work_id],
                    });
                }
                InputCommit::Existing(saved) => return replay(saved).await,
                InputCommit::Full => return Err(Error::Full),
                InputCommit::Stale => continue,
            }
        }
        Err(Error::Contended)
    }
}
