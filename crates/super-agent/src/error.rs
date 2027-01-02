use baybo_store::StorageError;
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum GrantError {
    #[error("work policy temporarily unavailable")]
    Unavailable,
    #[error("work execution denied ({0:?})")]
    Denied(crate::GrantDenial),
}

#[derive(Debug, Error)]
pub enum SuperAgentError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Grant(#[from] GrantError),
    #[error(transparent)]
    Turn(#[from] baybo_turn::TurnError),
    #[error("input exceeds the remaining execution budget")]
    BudgetExhausted,
    #[error("invalid work specification")]
    InvalidSpec,
    #[error("work or source unavailable in this scope")]
    NotFound,
    #[error("work identity or version conflicts with the current commitment")]
    Conflict,
    #[error("input does not match the current question or wake condition")]
    InvalidInput,
    #[error("incomplete or inconsistent work input range")]
    InvalidRange,
    #[error("work grant does not permit execution")]
    Denied,
    #[error("attempt does not match the current claim")]
    StaleAttempt,
    #[error("work changed repeatedly, retry the operation")]
    Contended,
    #[error("input key already used for another request")]
    InputConflict,
    #[error("receipt already has a different decision")]
    DecisionConflict,
    #[error("owner intake capacity exhausted")]
    Full,
    #[error("invalid owner request")]
    InvalidRequest,
}
