//! Scoped business event reads. Only a live subscription can acknowledge.

use async_trait::async_trait;
use baybo_model::event_log::{EventFact, EventPosition, EventRef, EventSubject};
use serde::de::DeserializeOwned;

use crate::StorageError;
use crate::error::EventDecodeError;

pub const MAX_EVENT_PAGE: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoggedEvent {
    pub reference: EventRef,
    pub fact: EventFact,
}

impl LoggedEvent {
    /// `None` is a deliberate skip. A matching producer and kind with an unsupported version
    /// or unreadable payload stops the reader before acknowledgement.
    pub fn decode<T: DeserializeOwned>(
        &self,
        producer: &str,
        kind: &str,
        schema_version: u32,
    ) -> Result<Option<T>, EventDecodeError> {
        if self.fact.producer != producer || self.fact.kind != kind {
            return Ok(None);
        }
        let position = self.reference.position;
        if self.fact.schema_version != schema_version {
            return Err(EventDecodeError::UnsupportedVersion {
                position,
                version: self.fact.schema_version,
            });
        }
        T::deserialize(&self.fact.payload)
            .map(Some)
            .map_err(|_| EventDecodeError::InvalidPayload { position })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingEvents {
    pub checkpoint: EventPosition,
    pub events: Vec<LoggedEvent>,
}

/// History in one authorized scope. Capture the head once for a finite replay.
#[async_trait]
pub trait EventReplay: Send + Sync {
    async fn head(&self) -> Result<EventPosition, StorageError>;

    /// Ascending (after, through], filtered before limiting. Limits must be
    /// in `1..=MAX_EVENT_PAGE`. An empty page ends the scan.
    async fn read(
        &self,
        after: EventPosition,
        through: EventPosition,
        subject: Option<&EventSubject>,
        limit: usize,
    ) -> Result<Vec<LoggedEvent>, StorageError>;
}

/// Bound to one consumer, authorized scope and subscription version.
#[async_trait]
pub trait EventSubscription: Send + Sync {
    /// Includes unmatched kinds so a reader can explicitly skip and acknowledge them.
    async fn pending(&self, limit: usize) -> Result<PendingEvents, StorageError>;

    /// Advance by exactly one scoped event after handling or deliberately
    /// filtering it. On false, discard the page and reload the checkpoint.
    async fn acknowledge(
        &self,
        expected: EventPosition,
        next: EventPosition,
    ) -> Result<bool, StorageError>;
}
