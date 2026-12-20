//! Scoped business event reads. Only a live subscription can acknowledge.

use async_trait::async_trait;
use baybo_model::EventId;
use baybo_model::event_log::{
    BusinessEvent, EventKind, EventPosition, EventRef, EventScope, EventSubject,
};
use chrono::{DateTime, Utc};

use crate::StorageError;
use crate::error::EventDecodeError;

pub const MAX_EVENT_PAGE: usize = 256;
const WORK: &str = "work";

/// Stable column values shared by producers and readers.
pub struct EventSchema {
    pub producer: &'static str,
    pub kind: &'static str,
    pub version: u32,
}

pub fn event_schema(kind: EventKind) -> EventSchema {
    let (producer, kind) = match kind {
        EventKind::IssueRunSettled => ("project", "IssueRunSettled"),
        EventKind::WorkInputAssigned => (WORK, "WorkInputAssigned"),
        EventKind::AttemptClaimed => (WORK, "AttemptClaimed"),
        EventKind::AttemptEnded => (WORK, "AttemptEnded"),
        EventKind::WorkCompleted => (WORK, "WorkCompleted"),
        EventKind::NotificationRequested => (WORK, "NotificationRequested"),
        EventKind::CronExecutionRecorded => ("cron", "CronExecutionRecorded"),
    };
    EventSchema {
        producer,
        kind,
        version: 1,
    }
}

pub fn subject_key(subject: &EventSubject) -> (&'static str, String) {
    match subject {
        EventSubject::IssueRun(id) => ("issue_run", id.to_string()),
        EventSubject::Work(id) => (WORK, id.to_string()),
        EventSubject::CronJob(id) => ("cron_job", id.clone()),
    }
}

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
    pub fn decode(&self, kind: EventKind) -> Result<Option<BusinessEvent>, EventDecodeError> {
        let schema = event_schema(kind);
        let body = &self.body;
        if body.producer != schema.producer || body.kind != schema.kind {
            return Ok(None);
        }
        let position = self.reference.position;
        if body.schema_version != schema.version {
            return Err(EventDecodeError::UnsupportedVersion {
                position,
                version: body.schema_version,
            });
        }
        let invalid = || EventDecodeError::InvalidPayload { position };
        let event: BusinessEvent = serde_json::from_str(&body.payload).map_err(|_| invalid())?;
        let (subject_kind, subject_id) = subject_key(&event.subject());
        if event.kind() != kind
            || body.subject_kind != subject_kind
            || body.subject_id != subject_id
        {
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
    async fn pending(&self, limit: usize) -> Result<PendingEvents, StorageError>;

    /// Advance by exactly one scoped event after handling or deliberately
    /// filtering it. On false, discard the page and reload the checkpoint.
    async fn acknowledge(
        &self,
        expected: EventPosition,
        next: EventPosition,
    ) -> Result<bool, StorageError>;
}
