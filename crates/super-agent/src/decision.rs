use baybo_model::{AttemptId, IssueRunId, SessionId, TurnId, WorkId};
use baybo_store::work::{
    Attempt, Decision, Deliverable, Failure, Grant, Question, WorkRow, WorkState,
};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::{CurrentGrant, ExecutionDenial, GrantDenial, GrantError, GrantResult};

pub const REPORT_VERSION: u32 = 1;
const MAX_BACKOFF_EXPONENT: u8 = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerReport {
    pub version: u32,
    pub work_id: WorkId,
    pub session_id: SessionId,
    pub attempt: Attempt,
    pub grant_revision: u64,
    pub outcome: Outcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
pub enum Outcome {
    Ready {
        result: TurnId,
        deliverable: Deliverable,
    },
    NeedInput {
        question: Question,
    },
    Wait {
        run_id: IssueRunId,
    },
    Blocked {
        missing: Option<Question>,
    },
}

impl WorkerReport {
    pub(crate) fn belongs_to(&self, work: WorkId, session: &SessionId, active: Attempt) -> bool {
        self.work_id == work && &self.session_id == session && self.attempt == active
    }

    pub(crate) fn proposed_state(&self, required: Deliverable, grant: &Grant) -> Option<WorkState> {
        if self.version != REPORT_VERSION || self.grant_revision != grant.revision {
            return None;
        }
        match &self.outcome {
            Outcome::Ready {
                result,
                deliverable,
            } => (*result == self.attempt.turn_id && *deliverable == required)
                .then_some(WorkState::Done { result: *result }),
            Outcome::Wait { run_id } => {
                (Some(run_id) == grant.project_run.as_ref()).then(|| WorkState::WaitingEvent {
                    run_id: run_id.clone(),
                })
            }
            Outcome::NeedInput { question }
            | Outcome::Blocked {
                missing: Some(question),
            } => (*question != Question::VerifyEffects).then_some(WorkState::WaitingUser {
                question_id: self.attempt.attempt_id,
                question: *question,
            }),
            Outcome::Blocked { missing: None } => Some(WorkState::Failed {
                reason: Failure::Blocked,
            }),
        }
    }
}

/// Only the executor can classify an interruption as safe to retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Execution {
    Report(WorkerReport),
    InvalidReport,
    RetrySafe,
    UncertainEffects,
}

impl Execution {
    pub fn structured(value: serde_json::Value) -> Self {
        serde_json::from_value(value).map_or(Self::InvalidReport, Self::Report)
    }
}

pub fn authorized(grant: &Grant, current: &Grant, now: DateTime<Utc>) -> bool {
    check_grant(grant, Ok(current), now).is_ok()
}

pub fn check_current(grant: &Grant, id: WorkId, current: &CurrentGrant) -> GrantResult<()> {
    let live = current(id);
    check_grant(grant, live.as_ref().map_err(|e| *e), Utc::now())
}

/// Restoring a live policy cannot reopen an execution already denied durably.
pub(crate) fn check_row_grant(
    row: &WorkRow,
    current: GrantResult<&Grant>,
    now: DateTime<Utc>,
) -> GrantResult<()> {
    if let Some(denial) = row.denial {
        return Err(GrantError::Denied(denial.reason));
    }
    check_grant(&row.spec.grant, current, now)
}

pub fn check_grant(
    grant: &Grant,
    current: Result<&Grant, GrantError>,
    now: DateTime<Utc>,
) -> Result<(), GrantError> {
    if grant.expires_at <= now {
        return Err(GrantError::Denied(GrantDenial::Expired));
    }
    let current = current?;
    if current.expires_at <= now {
        return Err(GrantError::Denied(GrantDenial::Expired));
    }
    let frozen = &grant.agent;
    let live = &current.agent;
    if frozen.valid()
        && frozen.owner == live.owner
        && frozen.profile == live.profile
        && frozen.channel == live.channel
        && frozen.workspace == live.workspace
        && frozen.basis == live.basis
        && live.access.permits(frozen.access)
        && grant.revision == current.revision
        && (!grant.private_draft || current.private_draft)
        && (grant.project_run.is_none() || grant.project_run == current.project_run)
    {
        Ok(())
    } else {
        Err(GrantError::Denied(GrantDenial::Revoked))
    }
}

pub(crate) fn deny(
    row: &mut WorkRow,
    reason: GrantDenial,
    verify_effects: Option<AttemptId>,
) -> Decision {
    row.denial = Some(ExecutionDenial {
        reason,
        verify_effects,
    });
    row.state = WorkState::Failed {
        reason: Failure::Permission,
    };
    Decision::Failed(Failure::Permission)
}

pub(crate) fn has_effect_marker(row: &WorkRow, active: Attempt) -> bool {
    row.effect_turn == Some(active.turn_id)
}

fn evaluate(
    row: &WorkRow,
    active: Attempt,
    execution: &Execution,
    now: DateTime<Utc>,
) -> WorkState {
    let failed = |reason| WorkState::Failed { reason };
    let ask = |question| WorkState::WaitingUser {
        question_id: active.attempt_id,
        question,
    };
    let spec = &row.spec;
    let invalid = || {
        if has_effect_marker(row, active) {
            ask(Question::VerifyEffects)
        } else {
            failed(Failure::InvalidReport)
        }
    };
    let report = match execution {
        Execution::InvalidReport => return invalid(),
        Execution::UncertainEffects => return ask(Question::VerifyEffects),
        Execution::RetrySafe if has_effect_marker(row, active) => {
            return ask(Question::VerifyEffects);
        }
        Execution::RetrySafe => {
            if row.retries >= spec.retry_limit {
                return failed(Failure::RetryLimit);
            }
            let delay = Duration::seconds(1 << row.retries.min(MAX_BACKOFF_EXPONENT));
            return WorkState::Queued {
                retry_at: now
                    .checked_add_signed(delay)
                    .unwrap_or(DateTime::<Utc>::MAX_UTC),
            };
        }
        Execution::Report(report) => report,
    };
    report
        .proposed_state(spec.required, &spec.grant)
        .unwrap_or_else(invalid)
}

#[derive(Clone, Copy)]
pub(crate) enum SettlementGrant<'a> {
    Live(&'a CurrentGrant),
    Snapshot(&'a Grant),
    LatchedDenial(GrantDenial),
}

pub(crate) fn conclude(
    row: &mut WorkRow,
    active: Attempt,
    execution: &Execution,
    authority: SettlementGrant<'_>,
    now: DateTime<Utc>,
) -> crate::Result<Decision> {
    if let Execution::Report(report) = execution
        && !report.belongs_to(row.id, &row.session_id, active)
    {
        return Err(crate::SuperAgentError::StaleAttempt);
    }
    let mut next = evaluate(row, active, execution, now);
    let verification = match next {
        WorkState::WaitingUser {
            question_id,
            question: Question::VerifyEffects,
        } => Some(question_id),
        _ => None,
    };
    let access = match authority {
        SettlementGrant::Live(current) => check_current(&row.spec.grant, row.id, current),
        SettlementGrant::Snapshot(grant) => check_grant(&row.spec.grant, Ok(grant), now),
        SettlementGrant::LatchedDenial(reason) => Err(GrantError::Denied(reason)),
    };
    match access {
        Ok(()) => {}
        Err(GrantError::Unavailable) => return Err(GrantError::Unavailable.into()),
        Err(GrantError::Denied(reason)) => return Ok(deny(row, reason, verification)),
    }
    match next {
        WorkState::Queued { .. } => row.retries += 1,
        WorkState::Failed { .. } => {}
        WorkState::WaitingUser {
            question: Question::VerifyEffects,
            ..
        } => {}
        _ => {
            row.consumed_seq = active.through_seq;
            row.retries = 0;
            if row.input_seq > active.through_seq {
                next = WorkState::Queued { retry_at: now };
            }
        }
    }
    if row.remaining == 0
        && verification.is_none()
        && !matches!(next, WorkState::Done { .. } | WorkState::Failed { .. })
    {
        next = WorkState::Failed {
            reason: Failure::Budget,
        };
    }
    let decision = match next {
        WorkState::Done { .. } => Decision::Completed,
        WorkState::WaitingEvent { .. } => Decision::WaitingEvent,
        WorkState::WaitingUser { .. } => Decision::WaitingUser,
        WorkState::Queued { .. } => Decision::Queued,
        WorkState::Failed { reason } => Decision::Failed(reason),
        _ => unreachable!("execution cannot request cancellation or start work"),
    };
    row.state = next;
    Ok(decision)
}

#[cfg(test)]
mod tests;
