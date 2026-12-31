use baybo_model::WorkId;
use baybo_store::work::WorkRow;
use baybo_turn::{Turn, TurnInput, TurnOutput, TurnStatus};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::decision::authorized;
use crate::{
    Attempt, Decision, Error, Execution, ExecutionRequest, Grant, Outcome, REPORT_VERSION, Result,
    Settlement, SuperAgentManager, Verification, WorkState, WorkerReport,
};

/// Untrusted proposal. The runtime supplies all identifiers from the admitted claim.
#[derive(Deserialize)]
#[serde(tag = "outcome", deny_unknown_fields)]
enum Proposal {
    Ready { body: String },
    NeedInput { question: crate::Question },
    Wait {},
    Blocked { missing: Option<crate::Question> },
}

/// The Turn stores both fields. Only the report goes to the decision engine.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerOutput {
    pub report: WorkerReport,
    pub body: Option<String>,
}

impl WorkerOutput {
    fn for_request(request: &ExecutionRequest, outcome: Outcome, body: Option<String>) -> Self {
        Self {
            report: WorkerReport {
                version: REPORT_VERSION,
                work_id: request.work_id,
                session_id: request.session_id.clone(),
                attempt: request.attempt,
                grant_revision: request.grant.revision,
                outcome,
            },
            body,
        }
    }

    pub fn from_proposal(request: &ExecutionRequest, text: &str) -> Option<Self> {
        let (outcome, body) = match serde_json::from_str::<Proposal>(text).ok()? {
            Proposal::Ready { body } => (
                Outcome::Ready {
                    result: request.attempt.turn_id,
                    deliverable: request.required,
                },
                Some(body),
            ),
            Proposal::NeedInput { question } => (Outcome::NeedInput { question }, None),
            Proposal::Wait {} => (
                Outcome::Wait {
                    run_id: request.grant.project_run.clone()?,
                },
                None,
            ),
            Proposal::Blocked { missing } => (Outcome::Blocked { missing }, None),
        };
        let output = Self::for_request(request, outcome, body);
        output.valid_for(request).then_some(output)
    }

    pub fn blocked(request: &ExecutionRequest) -> Self {
        Self::for_request(request, Outcome::Blocked { missing: None }, None)
    }

    /// Only the trusted reader can produce this outcome. It is outside the
    /// model report schema so a model cannot classify its own effects.
    pub fn unresolved_verification(verification: &Verification) -> serde_json::Value {
        serde_json::json!({
            "version": REPORT_VERSION,
            "unresolved_verification": verification.question_id,
        })
    }

    pub fn valid_for(&self, request: &ExecutionRequest) -> bool {
        self.report
            .belongs_to(request.work_id, &request.session_id, request.attempt)
            && self.report.valid_proposal(request.required, &request.grant)
            && match self.report.outcome {
                Outcome::Ready { .. } => self.body.as_ref().is_some_and(|s| !s.trim().is_empty()),
                _ => self.body.is_none(),
            }
    }

    fn from_turn(turn: &Turn, request: &ExecutionRequest) -> Option<Self> {
        let TurnOutput::Structured { value } = turn.final_result.as_ref()? else {
            return None;
        };
        let output = Self::deserialize(value).ok()?;
        output.valid_for(request).then_some(output)
    }
}

impl SuperAgentManager {
    pub(super) async fn running(&self, id: WorkId) -> Result<(WorkRow, Attempt)> {
        let row = self.row(id).await?;
        let WorkState::Running { active } = row.state else {
            return Err(Error::StaleAttempt);
        };
        Ok((row, active))
    }

    /// Recover a frozen identity even if authorization has expired. This alone
    /// never permits reading materials or invoking the model.
    pub async fn running_request(&self, id: WorkId) -> Result<ExecutionRequest> {
        let (row, active) = self.running(id).await?;
        self.request(&row, active).await
    }

    /// Recheck an already admitted request against current state. Only admission
    /// and recovery need to reconstruct its immutable input range from the log.
    pub async fn check_running(&self, request: &ExecutionRequest) -> Result<()> {
        let (row, active) = self.running(request.work_id).await?;
        if active != request.attempt
            || row.session_id != request.session_id
            || row.spec.grant != request.grant
            || row.spec.goal != request.goal
            || row.spec.required != request.required
            || row.spec.calls_per_attempt != request.call_limit
        {
            return Err(Error::StaleAttempt);
        }
        Ok(())
    }

    /// Fence the attempt before crossing an effectful adapter boundary.
    pub async fn begin_effect(&self, request: &ExecutionRequest) -> Result<()> {
        if !self
            .store
            .begin_effect(&self.scope, request.work_id, request.attempt.turn_id)
            .await?
        {
            return Err(Error::StaleAttempt);
        }
        Ok(())
    }

    /// A failed Turn alone says nothing about an external write.
    pub async fn settle_turn(
        &self,
        request: &ExecutionRequest,
        turn: &Turn,
        current: &Grant,
        now: DateTime<Utc>,
    ) -> Result<Settlement> {
        let id = request.work_id;
        let attempt = request.attempt;
        if turn.id != attempt.turn_id
            || !turn.matches_spec(&request.turn_spec())
            || !turn.is_terminal()
        {
            return Err(Error::StaleAttempt);
        }
        let row = self.row(id).await?;
        if matches!(row.state, WorkState::Running { active } if active == attempt)
            && self.request(&row, attempt).await? != *request
        {
            return Err(Error::StaleAttempt);
        }
        let execution = match turn.status {
            TurnStatus::Completed
                if request.verification.as_ref().is_some_and(|verification| {
                    matches!(&turn.final_result, Some(TurnOutput::Structured {value})
                    if *value == WorkerOutput::unresolved_verification(verification))
                }) =>
            {
                Execution::UncertainEffects
            }
            TurnStatus::Completed => WorkerOutput::from_turn(turn, request)
                .map_or(Execution::InvalidReport, |o| Execution::Report(o.report)),
            TurnStatus::Failed(_) | TurnStatus::Cancelled(_) => Execution::RetrySafe,
            _ => return Err(Error::StaleAttempt),
        };
        self.settle(id, attempt, execution, current, now).await
    }

    /// Resolve only the current winning result, never an obsolete draft.
    pub async fn completed_body(
        &self,
        id: WorkId,
        turn: &Turn,
        current: &Grant,
        now: DateTime<Utc>,
    ) -> Result<String> {
        let row = self.row(id).await?;
        if !authorized(&row.spec.grant, current, now) {
            return Err(Error::Denied);
        }
        let TurnInput::SuperAgentRun(request) = &turn.input else {
            return Err(Error::StaleAttempt);
        };
        if row.state != (WorkState::Done { result: turn.id })
            || !matches!(turn.status, TurnStatus::Completed)
            || request.attempt.turn_id != turn.id
            || request.attempt.through_seq != row.consumed_seq
            || self
                .store
                .decision(&self.scope, id, request.attempt)
                .await?
                != Some(Decision::Completed)
            || !turn.matches_spec(
                &self
                    .frozen_request(&row, request.attempt)
                    .await?
                    .turn_spec(),
            )
        {
            return Err(Error::StaleAttempt);
        }
        WorkerOutput::from_turn(turn, request)
            .and_then(|o| o.body)
            .ok_or(Error::InvalidInput)
    }
}
