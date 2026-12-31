use baybo_model::event_log::EventPosition;
use thiserror::Error;

/// A required event could not be interpreted by this consumer.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum EventDecodeError {
    #[error("unsupported schema version {version} at event position {}", position.0)]
    UnsupportedVersion {
        position: EventPosition,
        version: u32,
    },

    #[error("invalid payload at event position {}", position.0)]
    InvalidPayload { position: EventPosition },
}

/// Error returned by every `*Store` trait. Concrete adapters (e.g. the
/// sqlite impls in `baybo-storage`) map their backend failures onto these
/// variants; callers that need a domain-specific error convert at the
/// boundary (e.g. `impl From<StorageError> for SessionError`).
#[derive(Debug, Error)]
pub enum StorageError {
    #[error("storage error: {0}")]
    Storage(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("corrupt {table} row {key}: {reason}")]
    Corrupt {
        table: &'static str,
        key: String,
        reason: String,
    },

    /// A uniqueness/idempotency constraint rejected a write — e.g. two
    /// schedulers racing on the same cron execution slot. Callers that
    /// expect benign races (the cron tick) match on this to skip.
    #[error("conflict: {0}")]
    Conflict(String),

    /// Streaming put exceeded the caller-supplied byte cap. Surfaces as
    /// HTTP 413 at the gateway boundary; internal callers can also use
    /// it to short-circuit oversized writes without buffering the rest.
    #[error("payload too large: {actual} bytes exceeds limit of {limit}")]
    TooLarge { limit: u64, actual: u64 },

    /// Generic wrapper for unexpected lower-layer errors (e.g. sqlite
    /// driver failures that don't map cleanly onto a richer variant).
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}
