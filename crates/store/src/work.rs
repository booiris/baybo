//! Super Agent work persistence, assignment, execution and delivery events.

pub mod intake;

use intake::{
    EchoedInput, InputCommit, InputSnapshot, IntakeLimits, MaterialUsage, SuperAgentInputAccepted,
    SuperAgentInputDecided,
};
use std::num::NonZeroU32;

use async_trait::async_trait;
use baybo_model::event_log::{EventPosition, EventScope, EventSubject};
use baybo_model::{AttemptId, EventId, IssueRunId, SessionId, TurnId, WorkId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::StorageError;
use crate::event_log::{LoggedEvent, domain_events};

pub fn work_subject(work_id: &WorkId) -> EventSubject {
    EventSubject::new("work", work_id)
}

domain_events! {
    "work", work_subject(work_id) {
        WorkInputAssigned(version = 1) {
            work_id: WorkId,
            input_seq: u64,
            source_event_id: EventId,
        }
        AttemptClaimed(version = 1) {
            work_id: WorkId,
            attempt_id: AttemptId,
            session_id: SessionId,
            turn_id: TurnId,
            through_seq: u64,
        }
        AttemptEnded(version = 1) {
            work_id: WorkId,
            attempt_id: AttemptId,
            turn_id: TurnId,
        }
        WorkCompleted(version = 1) {
            work_id: WorkId,
            result_version: u64,
        }
        NotificationRequested(version = 1) {
            work_id: WorkId,
            result_version: u64,
            super_agent_session_id: SessionId,
        }
        NotificationSuppressed(version = 1) {
            work_id: WorkId,
            result_version: u64,
            reason: SuppressionReason,
        }
        WorkStateChanged(version = 1) {
            work_id: WorkId,
            version: u64,
            decision: Decision,
        }
        WorkExecutionDenied(version = 1) {
            work_id: WorkId,
            version: u64,
            denial: ExecutionDenial,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SuppressionReason {
    Superseded,
    Stopped,
    Unauthorized,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Decision {
    Completed,
    Queued,
    WaitingUser,
    WaitingEvent,
    Stopping,
    Suppressed,
    Failed(Failure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GrantDenial {
    Revoked,
    Expired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Failure {
    InvalidReport,
    Permission,
    Budget,
    Blocked,
    RetryLimit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionDenial {
    pub reason: GrantDenial,
    pub verify_effects: Option<AttemptId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentGrant {
    pub owner: String,
    pub profile: baybo_model::AgentProfileId,
    pub channel: baybo_model::ChannelType,
    pub workspace: std::path::PathBuf,
    /// Identifies the immutable Agent policy at the grant revision.
    pub basis: String,
    #[serde(default)]
    pub access: WorkAccess,
}

impl AgentGrant {
    /// Public Turn projections must neither disclose nor carry usable authority.
    pub fn redacted() -> Self {
        Self {
            owner: String::new(),
            profile: baybo_model::AgentProfileId::builtin(),
            channel: baybo_model::ChannelType::from(""),
            workspace: std::path::PathBuf::new(),
            basis: String::new(),
            access: WorkAccess::Deny,
        }
    }

    fn is_redacted(&self) -> bool {
        self.owner.is_empty()
    }

    pub fn valid(&self) -> bool {
        !self.owner.trim().is_empty()
            && !self.basis.trim().is_empty()
            && self.workspace.is_absolute()
            && !self.channel.as_str().trim().is_empty()
    }
}

/// The optional Work-specific ceiling, applied on top of ordinary policy.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkAccess {
    #[default]
    Inherit,
    /// Native Read of regular files under the workspace work directory.
    ReadOnly,
    /// Only the brief, its authorized sources and the Work's own history.
    MaterialsOnly,
    Deny,
}

impl WorkAccess {
    pub fn permits(self, requested: Self) -> bool {
        match requested {
            Self::Deny => false,
            Self::MaterialsOnly => self != Self::Deny,
            Self::ReadOnly => matches!(self, Self::Inherit | Self::ReadOnly),
            Self::Inherit => self == Self::Inherit,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    #[serde(skip_serializing_if = "AgentGrant::is_redacted")]
    pub agent: AgentGrant,
    pub revision: u64,
    pub expires_at: DateTime<Utc>,
    pub project_run: Option<IssueRunId>,
    pub private_draft: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Deliverable {
    Summary,
    PrivateDraft,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkSpec {
    /// Scoped event identifying the goal.
    pub goal: EventId,
    pub required: Deliverable,
    pub grant: Grant,
    pub super_agent_session_id: SessionId,
    pub notify: bool,
    pub attempt_limit: u32,
    pub calls_per_attempt: NonZeroU32,
    pub retry_limit: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attempt {
    pub attempt_id: AttemptId,
    pub turn_id: TurnId,
    pub after_seq: u64,
    pub through_seq: u64,
}

impl AttemptClaimed {
    pub fn matches_attempt(&self, id: WorkId, attempt: Attempt) -> bool {
        self.work_id == id
            && self.attempt_id == attempt.attempt_id
            && self.turn_id == attempt.turn_id
            && self.through_seq == attempt.through_seq
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Question {
    Material,
    Clarification,
    VerifyEffects,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum WorkState {
    Queued {
        #[serde(with = "chrono::serde::ts_microseconds")]
        retry_at: DateTime<Utc>,
    },
    Running {
        active: Attempt,
    },
    WaitingEvent {
        run_id: IssueRunId,
    },
    WaitingUser {
        question_id: AttemptId,
        question: Question,
    },
    Stopping {
        active: Attempt,
    },
    Done {
        result: TurnId,
    },
    Failed {
        reason: Failure,
    },
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkRow {
    pub scope: EventScope,
    pub id: WorkId,
    pub version: u64,
    pub input_seq: u64,
    pub consumed_seq: u64,
    pub spec: WorkSpec,
    pub session_id: SessionId,
    pub remaining: u32,
    pub retries: u8,
    /// Last effectful Turn observed at load. End must compare it along with the version.
    pub effect_turn: Option<TurnId>,
    /// Required for permission failures, from the matching WorkExecutionDenied fact.
    pub denial: Option<ExecutionDenial>,
    pub state: WorkState,
}

pub enum WorkChange {
    Create(EventId),
    Assign(EventId),
    Wake(EventId),
    Claim {
        active_limit: u32,
    },
    DenyQueued,
    End {
        attempt: Attempt,
        decision: Decision,
        notify: bool,
    },
    Stop(Decision),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Commit {
    Saved,
    Stale,
    AtCapacity,
}

/// Persistence boundary for Super Agent. A write advances one version and
/// records all corresponding facts or has no effect.
#[async_trait]
pub trait WorkStore: Send + Sync {
    /// Verify the original settlement request and any previous suppression.
    async fn notification_pending(
        &self,
        scope: &EventScope,
        source: EventId,
        request: &NotificationRequested,
    ) -> Result<bool, StorageError>;

    async fn suppress_notification(
        &self,
        scope: &EventScope,
        source: EventId,
        request: &NotificationRequested,
        reason: SuppressionReason,
        now: DateTime<Utc>,
    ) -> Result<(), StorageError>;

    async fn page(
        &self,
        scope: &EventScope,
        owner: &str,
        super_agent_session_id: &SessionId,
        after: Option<WorkId>,
        limit: u32,
    ) -> Result<Vec<WorkRow>, StorageError>;
    /// Owner commitments originating before both bounds and any missing predecessor.
    async fn route_window(
        &self,
        scope: &EventScope,
        owner: &str,
        session: &SessionId,
        echo: EchoedInput,
        limit: u32,
    ) -> Result<(bool, Vec<WorkRow>), StorageError>;

    /// One snapshot of the echo, decision and assignments in publication order.
    async fn input_snapshot(
        &self,
        scope: &EventScope,
        input: &SuperAgentInputAccepted,
    ) -> Result<InputSnapshot, StorageError>;
    async fn pending_inputs(
        &self,
        scope: &EventScope,
        owner: &str,
        session: &SessionId,
        after: EventPosition,
        limit: u32,
    ) -> Result<Vec<EchoedInput>, StorageError>;
    async fn material_usage(&self, scope: &EventScope) -> Result<MaterialUsage, StorageError>;
    async fn accept(
        &self,
        scope: &EventScope,
        input: &SuperAgentInputAccepted,
        text: String,
        limits: IntakeLimits,
    ) -> Result<InputCommit, StorageError>;
    async fn read_input(
        &self,
        scope: &EventScope,
        input: &SuperAgentInputAccepted,
    ) -> Result<Option<String>, StorageError>;
    async fn decide_input(
        &self,
        scope: &EventScope,
        input: &SuperAgentInputAccepted,
        decision: &SuperAgentInputDecided,
        assignments: Vec<(WorkRow, WorkChange)>,
        open_limit: u32,
        now: DateTime<Utc>,
    ) -> Result<Commit, StorageError>;
    async fn begin_effect(
        &self,
        scope: &EventScope,
        id: WorkId,
        turn: TurnId,
    ) -> Result<bool, StorageError>;
    async fn candidates(
        &self,
        scope: &EventScope,
        now: DateTime<Utc>,
        after: Option<WorkId>,
        limit: u32,
    ) -> Result<Vec<WorkId>, StorageError>;
    async fn load(&self, scope: &EventScope, id: WorkId) -> Result<Option<WorkRow>, StorageError>;
    async fn load_claim(
        &self,
        scope: &EventScope,
        id: WorkId,
        attempt: AttemptId,
    ) -> Result<AttemptClaimed, StorageError>;
    async fn source(
        &self,
        scope: &EventScope,
        id: EventId,
    ) -> Result<Option<LoggedEvent>, StorageError>;
    async fn assignment(
        &self,
        scope: &EventScope,
        id: WorkId,
        source: EventId,
    ) -> Result<Option<WorkInputAssigned>, StorageError>;
    async fn inputs(
        &self,
        scope: &EventScope,
        id: WorkId,
        attempt: Attempt,
    ) -> Result<Vec<WorkInputAssigned>, StorageError>;
    /// Last user question before this work version, paired with its waking assignment.
    async fn latest_answer(
        &self,
        scope: &EventScope,
        id: WorkId,
        version: u64,
    ) -> Result<Option<(AttemptClaimed, WorkInputAssigned)>, StorageError>;
    async fn decision(
        &self,
        scope: &EventScope,
        id: WorkId,
        attempt: Attempt,
    ) -> Result<Option<Decision>, StorageError>;
    async fn commit(
        &self,
        row: WorkRow,
        change: WorkChange,
        now: DateTime<Utc>,
    ) -> Result<Commit, StorageError>;
}
