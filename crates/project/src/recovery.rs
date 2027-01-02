//! Interpret Turn evidence identically on live delivery and restart.

use baybo_model::{IssueRunId, SessionId};
use baybo_store::project::RunStatus;
use baybo_turn::{CancelReason, TurnLifecycle, TurnStatus};
use chrono::{DateTime, Utc};

use crate::RunOutcome;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunRecovery {
    Resume,
    Active,
    Finished {
        briefed_at: DateTime<Utc>,
        outcome: RunOutcome,
    },
}

impl RunRecovery {
    pub async fn lookup(
        turns: &TurnLifecycle,
        session: &SessionId,
        run: &IssueRunId,
    ) -> Result<Self, baybo_turn::TurnError> {
        let Some((turn, briefed_at)) = turns.latest_issue_run(session, run).await? else {
            return Ok(Self::Resume);
        };
        match &turn.status {
            TurnStatus::Cancelled(detail)
                if matches!(
                    detail.reason,
                    CancelReason::SystemCrash | CancelReason::ParentCancelled
                ) =>
            {
                Ok(Self::Resume)
            }
            status => Ok(match RunOutcome::from_status(status) {
                Some(outcome) => Self::Finished {
                    briefed_at,
                    outcome,
                },
                None => Self::Active,
            }),
        }
    }
}

/// Maximum provider error length stored on a card.
const MAX_RUN_ERROR_CHARS: usize = 400;

fn clip(reason: &str) -> String {
    let mut clipped: String = reason.chars().take(MAX_RUN_ERROR_CHARS).collect();
    if reason.chars().nth(MAX_RUN_ERROR_CHARS).is_some() {
        clipped.push('…');
    }
    clipped
}

impl RunOutcome {
    pub fn from_status(status: &TurnStatus) -> Option<Self> {
        Some(match status {
            TurnStatus::Failed(detail) => Self::failed(clip(&detail.reason)),
            TurnStatus::Cancelled(detail) => RunOutcome {
                status: RunStatus::Cancelled,
                error: cancel_note(detail.reason).map(str::to_owned),
                stopped_by_a_human: matches!(
                    detail.reason,
                    CancelReason::OperatorCancel | CancelReason::UserStopped
                ),
            },
            TurnStatus::Completed => Self {
                status: RunStatus::Done,
                error: None,
                stopped_by_a_human: false,
            },
            TurnStatus::Pending | TurnStatus::InProgress | TurnStatus::Stuck(_) => return None,
        })
    }

    pub fn failed(error: impl Into<String>) -> RunOutcome {
        RunOutcome {
            status: RunStatus::Failed,
            error: Some(error.into()),
            stopped_by_a_human: false,
        }
    }
}

/// Explain system cancellations; user-requested stops need no note.
fn cancel_note(reason: CancelReason) -> Option<&'static str> {
    match reason {
        CancelReason::OperatorCancel | CancelReason::UserStopped => None,
        CancelReason::SystemCrash => Some("the process running this turn went down under it"),
        CancelReason::SubagentTimeout => Some("a subagent it was waiting on hit its idle timeout"),
        CancelReason::ParentCancelled => Some("the session it ran under was cancelled"),
        CancelReason::ParentDeleted => Some("the session it ran under was deleted"),
        CancelReason::WorkGrantRevoked => Some("the Work execution grant was revoked"),
        CancelReason::WorkGrantExpired => Some("the Work execution grant expired"),
        CancelReason::BudgetExhausted => {
            Some("the board spent its money ceiling while this run was working")
        }
        CancelReason::UserPreempt => {
            Some("something else was sent into its session while it was working")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use baybo_turn::{CancellationDetails, TurnReason};

    #[test]
    fn every_cancel_reason_a_person_did_not_ask_for_says_why() {
        for reason in [
            CancelReason::UserPreempt,
            CancelReason::BudgetExhausted,
            CancelReason::WorkGrantRevoked,
            CancelReason::WorkGrantExpired,
            CancelReason::SystemCrash,
            CancelReason::SubagentTimeout,
            CancelReason::ParentCancelled,
            CancelReason::ParentDeleted,
            CancelReason::OperatorCancel,
            CancelReason::UserStopped,
        ] {
            let outcome = RunOutcome::from_status(&TurnStatus::Cancelled(CancellationDetails {
                reason,
                partial_artifacts: Vec::new(),
            }))
            .unwrap();
            assert_eq!(outcome.status, RunStatus::Cancelled);
            assert_eq!(
                outcome.error.is_some(),
                !outcome.stopped_by_a_human,
                "a person who pressed stop knows why; everything else used to reach the card as a \
                 bare `cancelled`, which is the blank a lead fills in with a guess: {reason:?}"
            );
        }
    }

    #[test]
    fn a_providers_failure_text_reaches_the_card_clipped() {
        let outcome = RunOutcome::from_status(&TurnStatus::Failed(TurnReason {
            reason: "x".repeat(5_000),
        }))
        .unwrap();
        assert_eq!(outcome.status, RunStatus::Failed);
        let said = outcome
            .error
            .expect("the card is told what the provider said");
        assert_eq!(said.chars().count(), MAX_RUN_ERROR_CHARS + 1);
        assert!(said.ends_with('\u{2026}'), "and it is visibly cut");

        let short = RunOutcome::from_status(&TurnStatus::Failed(TurnReason {
            reason: "the model refused".to_owned(),
        }))
        .unwrap();
        assert_eq!(short.error.as_deref(), Some("the model refused"));
    }
}
