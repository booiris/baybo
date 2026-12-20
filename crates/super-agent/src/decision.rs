use baybo_model::{IssueRunId, SessionId, TurnId, WorkId};
use baybo_store::work::{
    Attempt, Decision, Deliverable, Failure, Grant, Question, WorkRow, WorkState,
};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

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

pub(crate) fn authorized(grant: &Grant, current: &Grant, now: DateTime<Utc>) -> bool {
    grant.revision == current.revision
        && grant.expires_at.min(current.expires_at) > now
        && (!grant.private_draft || current.private_draft)
        && (grant.project_run.is_none() || grant.project_run == current.project_run)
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
    let spec = &row.data.spec;
    let report = match execution {
        Execution::InvalidReport => return failed(Failure::InvalidReport),
        Execution::UncertainEffects => return ask(Question::VerifyEffects),
        Execution::RetrySafe => {
            if row.data.retries >= spec.retry_limit {
                return failed(Failure::RetryLimit);
            }
            let delay = Duration::seconds(1 << row.data.retries.min(MAX_BACKOFF_EXPONENT));
            return WorkState::Queued {
                retry_at: now
                    .checked_add_signed(delay)
                    .unwrap_or(DateTime::<Utc>::MAX_UTC),
            };
        }
        Execution::Report(report) => report,
    };
    if report.version != REPORT_VERSION || report.grant_revision != spec.grant.revision {
        return failed(Failure::InvalidReport);
    }
    match &report.outcome {
        Outcome::Ready {
            result,
            deliverable,
        } if *result == active.turn_id && *deliverable == spec.required => {
            WorkState::Done { result: *result }
        }
        Outcome::NeedInput { question }
        | Outcome::Blocked {
            missing: Some(question),
        } => ask(*question),
        Outcome::Wait { run_id } if Some(run_id) == spec.grant.project_run.as_ref() => {
            WorkState::WaitingEvent {
                run_id: run_id.clone(),
            }
        }
        Outcome::Blocked { missing: None } => failed(Failure::Blocked),
        _ => failed(Failure::InvalidReport),
    }
}

pub(crate) fn conclude(
    row: &mut WorkRow,
    active: Attempt,
    execution: &Execution,
    current: &Grant,
    now: DateTime<Utc>,
) -> crate::Result<Decision> {
    if let Execution::Report(report) = execution
        && (report.work_id != row.id
            || report.session_id != row.data.session_id
            || report.attempt != active)
    {
        return Err(crate::SuperAgentError::StaleAttempt);
    }
    let mut next = if authorized(&row.data.spec.grant, current, now) {
        evaluate(row, active, execution, now)
    } else {
        WorkState::Failed {
            reason: Failure::Permission,
        }
    };
    match next {
        WorkState::Queued { .. } => row.data.retries += 1,
        WorkState::Failed { .. } => {}
        WorkState::WaitingUser {
            question: Question::VerifyEffects,
            ..
        } => {}
        _ => {
            row.consumed_seq = active.through_seq;
            row.data.retries = 0;
            if row.input_seq > active.through_seq {
                next = WorkState::Queued { retry_at: now };
            }
        }
    }
    if row.data.remaining == 0 && !matches!(next, WorkState::Done { .. } | WorkState::Failed { .. })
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
    row.data.state = next;
    Ok(decision)
}

#[cfg(test)]
mod tests;
