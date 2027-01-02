//! Scoped business event reads. Only a live subscription can acknowledge.

use async_trait::async_trait;
use baybo_model::EventId;
use baybo_model::event_log::{EventPosition, EventRef, EventScope, EventSubject};
use chrono::{DateTime, Utc};
use serde::{Serialize, de::DeserializeOwned};

use crate::StorageError;
use crate::error::EventDecodeError;

pub const MAX_EVENT_PAGE: usize = 256;

/// One durable payload schema. The producer owns the stable names and
/// supplies the same subject key used by scoped history queries.
pub trait Event: Serialize + DeserializeOwned {
    const PRODUCER: &'static str;
    const KIND: &'static str;
    const VERSION: u32;

    fn subject(&self) -> EventSubject;
}

macro_rules! domain_events {
    ($producer:literal, $subject:ident($id:ident) {
        $(
            $name:ident(version = $version:literal) {
                $($field:ident: $ty:ty,)*
            }
        )+
    }) => {
        $(
            #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            pub struct $name {
                $(pub $field: $ty,)*
            }

            const _: () = assert!($version > 0);

            impl $crate::event_log::Event for $name {
                const PRODUCER: &'static str = $producer;
                const KIND: &'static str = stringify!($name);
                const VERSION: u32 = $version;

                fn subject(&self) -> baybo_model::event_log::EventSubject {
                    $subject(&self.$id)
                }
            }
        )+
    };
}

pub(crate) use domain_events;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoggedEvent {
    pub reference: EventRef,
    pub scope: EventScope,
    pub dedup_key: String,
    pub cause: Option<EventId>,
    pub occurred_at: DateTime<Utc>,
    pub body: StoredEvent,
}

/// Keep the original columns until a reader selects a kind. Future events
/// may use subjects and payloads that this binary cannot represent.
#[derive(Clone, PartialEq, Eq)]
pub struct StoredEvent {
    producer: String,
    kind: String,
    schema_version: u32,
    subject_kind: String,
    subject_id: String,
    payload: String,
}

impl std::fmt::Debug for StoredEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredEvent")
            .field("producer", &self.producer)
            .field("kind", &self.kind)
            .field("schema_version", &self.schema_version)
            .finish_non_exhaustive()
    }
}

impl StoredEvent {
    pub fn from_columns(
        producer: String,
        kind: String,
        schema_version: u32,
        subject_kind: String,
        subject_id: String,
        payload: String,
    ) -> Self {
        Self {
            producer,
            kind,
            schema_version,
            subject_kind,
            subject_id,
            payload,
        }
    }
}

impl LoggedEvent {
    /// Unrelated rows are skippable even if their payload is unreadable.
    pub fn decode<E: Event>(&self) -> Result<Option<E>, EventDecodeError> {
        let body = &self.body;
        if body.producer != E::PRODUCER || body.kind != E::KIND {
            return Ok(None);
        }
        let position = self.reference.position;
        if body.schema_version != E::VERSION {
            return Err(EventDecodeError::UnsupportedVersion {
                position,
                version: body.schema_version,
            });
        }
        let invalid = || EventDecodeError::InvalidPayload { position };
        let event = serde_json::from_str::<E>(&body.payload).map_err(|_| invalid())?;
        let subject = event.subject();
        if body.subject_kind != subject.kind || body.subject_id != subject.id {
            return Err(invalid());
        }
        Ok(Some(event))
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
    async fn pending(&self, limit: usize) -> Result<PendingEvents, StorageError> {
        self.pending_after(EventPosition::default(), limit).await
    }

    /// Look ahead past an unacknowledged gap. The checkpoint stays contiguous.
    async fn pending_after(
        &self,
        after: EventPosition,
        limit: usize,
    ) -> Result<PendingEvents, StorageError>;

    /// Advance by exactly one scoped event after handling or deliberately
    /// filtering it. On false, discard the page and reload the checkpoint.
    async fn acknowledge(
        &self,
        expected: EventPosition,
        next: EventPosition,
    ) -> Result<bool, StorageError>;
}
