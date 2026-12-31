//! Domain-independent business event identities and envelopes.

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

/// A domain converts its typed ID to this key for both publication and replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventSubject {
    pub kind: &'static str,
    pub id: String,
}

impl EventSubject {
    pub fn new(kind: &'static str, id: impl ToString) -> Self {
        Self {
            kind,
            id: id.to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventRef {
    pub id: EventId,
    pub position: EventPosition,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventFact<E> {
    pub scope: EventScope,
    pub dedup_key: String,
    pub cause: Option<EventId>,
    pub occurred_at: DateTime<Utc>,
    pub event: E,
}
