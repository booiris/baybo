//! Scoped Super Agent work decisions. The scheduler owns execution and liveness.

mod decision;
mod error;
pub mod intake;
pub mod super_agent_session;
mod worker;

use std::num::NonZeroU32;
use std::sync::Arc;

use baybo_model::event_log::EventScope;
use baybo_model::{AttemptId, EventId, SessionId, TurnId, WorkId};
use baybo_store::event_log::LoggedEvent;
use baybo_store::project::IssueRunSettled;
use baybo_store::work::intake::SuperAgentInputAccepted;
use baybo_store::work::{Commit, WorkChange, WorkRow, WorkStore};
use baybo_turn::TurnIdle;
use chrono::{DateTime, Utc};

pub use baybo_store::work::{
    AgentGrant, Attempt, Decision, Deliverable, ExecutionDenial, Failure, Grant, GrantDenial,
    Question, WorkAccess, WorkSpec, WorkState,
};
pub use baybo_turn::{SuperAgentRunInput as ExecutionRequest, Verification};
pub use decision::{
    Execution, Outcome, REPORT_VERSION, WorkerReport, authorized, check_current, check_grant,
};
pub use error::{GrantError, SuperAgentError};
pub use worker::WorkerOutput;

use SuperAgentError as Error;
use decision::{SettlementGrant, conclude, deny};

type Result<T> = std::result::Result<T, SuperAgentError>;
pub type GrantResult<T> = std::result::Result<T, GrantError>;
pub type CurrentGrant = Arc<dyn Fn(WorkId) -> GrantResult<Grant> + Send + Sync>;
const MAX_INPUTS: u64 = 64;
const CANDIDATE_PAGE: u32 = 128;
const MAX_CONFLICTS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkSnapshot {
    pub version: u64,
    pub input_seq: u64,
    pub consumed_seq: u64,
    pub remaining: u32,
    pub denial: Option<ExecutionDenial>,
    pub state: WorkState,
}

impl From<WorkRow> for WorkSnapshot {
    fn from(row: WorkRow) -> Self {
        Self {
            version: row.version,
            input_seq: row.input_seq,
            consumed_seq: row.consumed_seq,
            remaining: row.remaining,
            denial: row.denial,
            state: row.state,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingTurn {
    Unstarted,
    UncertainEffects,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settlement {
    Applied(Decision),
    Duplicate(Decision),
    Suppressed,
}

#[derive(Clone)]
pub struct SuperAgentManager {
    store: Arc<dyn WorkStore>,
    scope: EventScope,
    active_limit: NonZeroU32,
    session_wake: Arc<tokio::sync::Notify>,
}

impl SuperAgentManager {
    /// Assembly binds one authenticated instance and owner to a log scope.
    pub fn new(store: Arc<dyn WorkStore>, scope: EventScope, active_limit: NonZeroU32) -> Self {
        Self {
            store,
            scope,
            active_limit,
            session_wake: Arc::default(),
        }
    }

    /// One consumer per scope. Hints coalesce, the durable cursor owns ordering.
    pub fn session_wake(&self) -> &tokio::sync::Notify {
        &self.session_wake
    }

    pub fn active_limit(&self) -> NonZeroU32 {
        self.active_limit
    }

    async fn row(&self, id: WorkId) -> Result<WorkRow> {
        self.store
            .load(&self.scope, id)
            .await?
            .ok_or(Error::NotFound)
    }

    /// Due and in-flight IDs for reconciliation, in key order. Each claim
    /// still checks the current version, due time, grant and capacity.
    pub async fn candidates(
        &self,
        now: DateTime<Utc>,
        after: Option<WorkId>,
    ) -> Result<Vec<WorkId>> {
        Ok(self
            .store
            .candidates(&self.scope, now, after, CANDIDATE_PAGE)
            .await?)
    }

    pub async fn snapshot(&self, id: WorkId) -> Result<WorkSnapshot> {
        Ok(self.row(id).await?.into())
    }

    async fn owned(&self, id: WorkId, owner: &str) -> Result<WorkRow> {
        let row = self.row(id).await?;
        if row.spec.grant.agent.owner != owner {
            return Err(Error::Denied);
        }
        Ok(row)
    }

    pub async fn owner_snapshot(&self, id: WorkId, owner: &str) -> Result<WorkSnapshot> {
        Ok(self.owned(id, owner).await?.into())
    }

    pub async fn authorized_snapshot(
        &self,
        id: WorkId,
        owner: &str,
        current: &CurrentGrant,
    ) -> Result<WorkSnapshot> {
        let row = self.owned(id, owner).await?;
        decision::check_row_grant(&row, current(id).as_ref().map_err(|e| *e), Utc::now())?;
        Ok(row.into())
    }

    fn new_row(&self, id: WorkId, spec: WorkSpec, now: DateTime<Utc>) -> Result<WorkRow> {
        if spec.attempt_limit == 0
            || !spec.grant.agent.valid()
            || spec.super_agent_session_id.as_str().trim().is_empty()
            || spec.grant.revision == 0
            || spec.grant.expires_at <= now
            || spec
                .grant
                .project_run
                .as_ref()
                .is_some_and(|run| run.as_str().trim().is_empty())
            || (spec.required == Deliverable::PrivateDraft && !spec.grant.private_draft)
        {
            return Err(Error::InvalidSpec);
        }
        Ok(WorkRow {
            scope: self.scope.clone(),
            id,
            version: 1,
            input_seq: 1,
            consumed_seq: 0,
            session_id: SessionId::new_worker(),
            remaining: spec.attempt_limit,
            retries: 0,
            effect_turn: None,
            denial: None,
            state: WorkState::Queued { retry_at: now },
            spec,
        })
    }

    async fn routing_source(&self, row: &WorkRow, source: EventId) -> Result<LoggedEvent> {
        let event = self
            .store
            .source(&self.scope, source)
            .await?
            .ok_or(Error::NotFound)?;
        if event
            .decode::<SuperAgentInputAccepted>()
            .map_err(|_| Error::InvalidInput)?
            .is_some_and(|input| !input.matches_source(&event) || !input.permits_assignment(row))
        {
            return Err(Error::InvalidInput);
        }
        Ok(event)
    }

    /// The router must reuse the work ID on a repeated creation decision.
    pub async fn create(&self, id: WorkId, spec: WorkSpec, now: DateTime<Utc>) -> Result<()> {
        let goal = spec.goal;
        if self.store.load(&self.scope, id).await?.is_none() {
            let row = self.new_row(id, spec.clone(), now)?;
            self.routing_source(&row, goal).await?;
            if self
                .store
                .commit(row, WorkChange::Create(goal), now)
                .await?
                == Commit::Saved
            {
                return Ok(());
            }
        }
        if self.row(id).await?.spec == spec {
            Ok(())
        } else {
            Err(Error::Conflict)
        }
    }

    pub async fn assign(&self, id: WorkId, source: EventId, now: DateTime<Utc>) -> Result<u64> {
        self.add(id, source, None, now).await
    }

    pub async fn answer(
        &self,
        id: WorkId,
        question_id: AttemptId,
        source: EventId,
        now: DateTime<Utc>,
    ) -> Result<u64> {
        self.add(id, source, Some(question_id), now).await
    }

    async fn add(
        &self,
        id: WorkId,
        source: EventId,
        answer: Option<AttemptId>,
        now: DateTime<Utc>,
    ) -> Result<u64> {
        for _ in 0..MAX_CONFLICTS {
            let mut row = self.row(id).await?;
            let event = self.routing_source(&row, source).await?;
            if let Some(existing) = self.store.assignment(&self.scope, id, source).await? {
                return Ok(existing.input_seq);
            }
            let change = Self::add_source(&mut row, source, answer, Some(&event), now)?;
            let seq = row.input_seq;
            if self.store.commit(row, change, now).await? == Commit::Saved {
                return Ok(seq);
            }
        }
        Err(Error::Contended)
    }

    fn add_source(
        row: &mut WorkRow,
        source: EventId,
        answer: Option<AttemptId>,
        event: Option<&LoggedEvent>,
        now: DateTime<Utc>,
    ) -> Result<WorkChange> {
        let wake = match (&row.state, answer) {
            (WorkState::Queued { .. } | WorkState::Running { .. }, None) => false,
            (WorkState::WaitingUser { question_id, .. }, Some(key)) if *question_id == key => true,
            (WorkState::WaitingEvent { run_id }, None)
                if event
                    .map(|e| e.decode::<IssueRunSettled>())
                    .transpose()
                    .map_err(|_| Error::InvalidInput)?
                    .flatten()
                    .is_some_and(|e| e.run_id == *run_id) =>
            {
                true
            }
            _ => return Err(Error::InvalidInput),
        };
        // A running claim cannot grow. A verification answer can be read outside its batch.
        let covered = match row.state {
            WorkState::Running { active } => active.through_seq,
            _ => row.consumed_seq,
        };
        let pending = row
            .input_seq
            .checked_sub(covered)
            .ok_or(Error::InvalidRange)?;
        if row.remaining == 0 || (!wake && pending >= u64::from(row.remaining) * MAX_INPUTS) {
            return Err(Error::BudgetExhausted);
        }
        let change = if wake {
            row.state = WorkState::Queued { retry_at: now };
            WorkChange::Wake(source)
        } else {
            WorkChange::Assign(source)
        };
        row.version += 1;
        row.input_seq += 1;
        Ok(change)
    }

    async fn request(&self, row: &WorkRow, attempt: Attempt) -> Result<ExecutionRequest> {
        if attempt.after_seq != row.consumed_seq {
            return Err(Error::InvalidRange);
        }
        self.frozen_request(row, attempt).await
    }

    async fn frozen_request(&self, row: &WorkRow, attempt: Attempt) -> Result<ExecutionRequest> {
        let count = attempt
            .through_seq
            .checked_sub(attempt.after_seq)
            .ok_or(Error::InvalidRange)?;
        if !(1..=MAX_INPUTS).contains(&count) || attempt.through_seq > row.input_seq {
            return Err(Error::InvalidRange);
        }
        let inputs = self.store.inputs(&self.scope, row.id, attempt).await?;
        if inputs.len() as u64 != count
            || inputs.iter().enumerate().any(|(i, input)| {
                input.work_id != row.id || input.input_seq != attempt.after_seq + i as u64 + 1
            })
        {
            return Err(Error::InvalidRange);
        }
        // Only VerifyEffects leaves the asking attempt's range unconsumed.
        let verification = match self
            .store
            .latest_answer(&self.scope, row.id, row.version)
            .await?
        {
            Some((claim, answer)) if claim.through_seq > attempt.after_seq => {
                if claim.session_id != row.session_id
                    || claim.through_seq > attempt.through_seq
                    || answer.work_id != row.id
                    || answer.input_seq <= claim.through_seq
                    || answer.input_seq > row.input_seq
                    || (answer.input_seq <= attempt.through_seq && !inputs.contains(&answer))
                {
                    return Err(Error::InvalidRange);
                }
                Some(Verification {
                    question_id: claim.attempt_id,
                    answer,
                })
            }
            _ => None,
        };
        let spec = &row.spec;
        Ok(ExecutionRequest {
            work_id: row.id,
            session_id: row.session_id.clone(),
            attempt,
            goal: spec.goal,
            required: spec.required,
            grant: spec.grant.clone(),
            call_limit: spec.calls_per_attempt,
            verification,
            inputs,
        })
    }

    pub async fn claim(
        &self,
        id: WorkId,
        current: &Grant,
        now: DateTime<Utc>,
    ) -> Result<Option<ExecutionRequest>> {
        let row = self.row(id).await?;
        if !matches!(row.state, WorkState::Queued {retry_at} if retry_at <= now)
            || row.remaining == 0
        {
            return Ok(None);
        }
        if !authorized(&row.spec.grant, current, now) {
            return Err(Error::Denied);
        }
        self.claim_row(row, now).await
    }

    /// Only the owner scheduler's authoritative lookup may retire queued work.
    /// An untrusted or stale claim request must never cause that transition.
    pub async fn reconcile_queued(
        &self,
        id: WorkId,
        owner: &str,
        current: &CurrentGrant,
        dispatch: bool,
    ) -> Result<Option<ExecutionRequest>> {
        let mut row = self.owned(id, owner).await?;
        let now = Utc::now();
        if !matches!(row.state, WorkState::Queued {retry_at} if retry_at <= now) {
            return Ok(None);
        }
        match check_current(&row.spec.grant, id, current) {
            Ok(()) if dispatch && row.remaining > 0 => self.claim_row(row, now).await,
            Ok(()) | Err(GrantError::Unavailable) => Ok(None),
            Err(GrantError::Denied(reason)) => {
                deny(&mut row, reason, None);
                row.version += 1;
                if self.store.commit(row, WorkChange::DenyQueued, now).await? == Commit::Saved {
                    self.session_wake.notify_one();
                }
                Ok(None)
            }
        }
    }

    async fn claim_row(
        &self,
        mut row: WorkRow,
        now: DateTime<Utc>,
    ) -> Result<Option<ExecutionRequest>> {
        let active = Attempt {
            attempt_id: AttemptId::new(),
            turn_id: TurnId::new(),
            after_seq: row.consumed_seq,
            through_seq: row.input_seq.min(row.consumed_seq + MAX_INPUTS),
        };
        let request = self.request(&row, active).await?;
        row.state = WorkState::Running { active };
        row.remaining -= 1;
        row.version += 1;
        let change = WorkChange::Claim {
            active_limit: self.active_limit.get(),
        };
        Ok((self.store.commit(row, change, now).await? == Commit::Saved).then_some(request))
    }

    pub async fn redeliver(
        &self,
        id: WorkId,
        attempt: Attempt,
        current: &Grant,
        now: DateTime<Utc>,
    ) -> Result<ExecutionRequest> {
        let (request, evidence) = self.recovery_claim(id).await?;
        if request.attempt != attempt || evidence != MissingTurn::Unstarted {
            return Err(Error::StaleAttempt);
        }
        if !authorized(&request.grant, current, now) {
            return Err(Error::Denied);
        }
        Ok(request)
    }

    /// Return the original request so the runtime can fence even an undelivered Turn.
    pub async fn stop(
        &self,
        id: WorkId,
        owner: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<ExecutionRequest>> {
        for _ in 0..MAX_CONFLICTS {
            // Revoking execution authority must not prevent the owner from stopping work.
            let mut row = self.owned(id, owner).await?;
            let (state, decision) = match row.state {
                WorkState::Done { .. } | WorkState::Cancelled | WorkState::Failed { .. } => {
                    return Ok(None);
                }
                WorkState::Stopping { active } => {
                    return self.request(&row, active).await.map(Some);
                }
                WorkState::Running { active } => {
                    (WorkState::Stopping { active }, Decision::Stopping)
                }
                _ => (WorkState::Cancelled, Decision::Suppressed),
            };
            row.state = state;
            row.version += 1;
            if self
                .store
                .commit(row.clone(), WorkChange::Stop(decision), now)
                .await?
                == Commit::Saved
            {
                return match row.state {
                    WorkState::Stopping { active } => self.request(&row, active).await.map(Some),
                    _ => Ok(None),
                };
            }
        }
        Err(Error::Contended)
    }

    pub async fn confirm_exit(
        &self,
        id: WorkId,
        attempt: Attempt,
        idle: TurnIdle,
        now: DateTime<Utc>,
    ) -> Result<Settlement> {
        if idle != TurnIdle::Exited {
            return Ok(Settlement::Suppressed);
        }
        self.finish(id, attempt, None, now).await
    }

    /// The outer identity comes from the persisted Turn, never from model output.
    pub async fn settle(
        &self,
        id: WorkId,
        attempt: Attempt,
        execution: Execution,
        current: &Grant,
        now: DateTime<Utc>,
    ) -> Result<Settlement> {
        self.finish(
            id,
            attempt,
            Some((&execution, SettlementGrant::Snapshot(current))),
            now,
        )
        .await
    }

    async fn finish(
        &self,
        id: WorkId,
        attempt: Attempt,
        mut execution: Option<(&Execution, SettlementGrant<'_>)>,
        now: DateTime<Utc>,
    ) -> Result<Settlement> {
        for _ in 0..MAX_CONFLICTS {
            let mut row = self.row(id).await?;
            let decision = match (&row.state, execution) {
                (WorkState::Running { active }, Some((result, grant))) if *active == attempt => {
                    let decision = conclude(&mut row, attempt, result, grant, now)?;
                    // A conflicting write can add effect evidence. It cannot undo a denial.
                    if let Some(denial) = row.denial {
                        execution = Some((result, SettlementGrant::LatchedDenial(denial.reason)));
                    }
                    decision
                }
                (WorkState::Stopping { active }, _) if *active == attempt => {
                    if execution.is_some() {
                        return Ok(Settlement::Suppressed);
                    }
                    row.state = WorkState::Cancelled;
                    Decision::Suppressed
                }
                _ => {
                    return self
                        .store
                        .decision(&self.scope, id, attempt)
                        .await?
                        .map(Settlement::Duplicate)
                        .ok_or(Error::StaleAttempt);
                }
            };
            row.version += 1;
            let notify = match decision {
                Decision::Completed => row.spec.notify,
                Decision::WaitingUser | Decision::Failed(_) => true,
                _ => false,
            };
            let change = WorkChange::End {
                attempt,
                decision,
                notify,
            };
            if self.store.commit(row, change, now).await? == Commit::Saved {
                if notify {
                    self.session_wake.notify_one();
                }
                return Ok(Settlement::Applied(decision));
            }
        }
        Err(Error::Contended)
    }
}
