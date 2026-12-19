//! Business facts shared across domains. Only the producer owns the payload schema.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::EventId;

/// Zero denotes the start of the log. Committed positions can have gaps.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct EventPosition(pub i64);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EventScope(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventSubject {
    pub kind: String,
    pub id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventRef {
    pub id: EventId,
    pub position: EventPosition,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventFact {
    pub scope: EventScope,
    pub producer: String,
    pub dedup_key: String,
    pub kind: String,
    pub schema_version: u32,
    pub subject: EventSubject,
    pub cause: Option<EventId>,
    pub occurred_at: DateTime<Utc>,
    /// Serialize only the producer's sanitized projection and scoped references.
    pub payload: serde_json::Value,
}
