//! Super Agent work persistence, assignment, execution and delivery events.

use std::num::NonZeroU32;

use async_trait::async_trait;
use baybo_model::event_log::{EventScope, EventSubject};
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
            home_session_id: SessionId,
        }
        WorkStateChanged(version = 1) {
            work_id: WorkId,
            version: u64,
            decision: Decision,
        }
    }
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
pub enum Failure {
    InvalidReport,
    Permission,
    Budget,
    Blocked,
    RetryLimit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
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
    /// Scoped intake event containing the restricted goal reference.
    pub goal: EventId,
    pub required: Deliverable,
    pub grant: Grant,
    pub home: SessionId,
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
    pub state: WorkState,
}

pub enum WorkChange {
    Create(EventId),
    Assign(EventId),
    Wake(EventId),
    Claim {
        active_limit: u32,
    },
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
    async fn candidates(
        &self,
        scope: &EventScope,
        now: DateTime<Utc>,
        after: Option<WorkId>,
        limit: u32,
    ) -> Result<Vec<WorkId>, StorageError>;
    async fn load(&self, scope: &EventScope, id: WorkId) -> Result<Option<WorkRow>, StorageError>;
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
