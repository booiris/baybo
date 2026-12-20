use baybo_store::StorageError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SuperAgentError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("invalid work specification")]
    InvalidSpec,
    #[error("work or source unavailable in this scope")]
    NotFound,
    #[error("work identity already used for another commitment")]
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
}
