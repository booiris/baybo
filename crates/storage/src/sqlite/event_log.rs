use std::sync::Arc;

use async_trait::async_trait;
use baybo_model::EventId;
use baybo_model::event_log::{EventFact, EventPosition, EventRef, EventScope, EventSubject};
use baybo_store::StorageError;
use baybo_store::event_log::{
    EventReplay, EventSubscription, LoggedEvent, MAX_EVENT_PAGE, PendingEvents,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use super::SqlitePool;
use super::row::RowDecoder;
use super::time::{from_us, to_us};
use crate::Store;

const EVENT: RowDecoder<LoggedEvent> = RowDecoder {
    table: "event_log",
    key: "seq",
    decode: |row| {
        Ok(LoggedEvent {
            reference: EventRef {
                id: row.get::<_, String>("event_id")?.parse()?,
                position: EventPosition(row.get("seq")?),
            },
            fact: EventFact {
                scope: EventScope(row.get("scope")?),
                producer: row.get("producer")?,
                dedup_key: row.get("dedup_key")?,
                kind: row.get("kind")?,
                schema_version: row.get("schema_version")?,
                subject: EventSubject {
                    kind: row.get("subject_kind")?,
                    id: row.get("subject_id")?,
                },
                cause: row
                    .get::<_, Option<String>>("cause_id")?
                    .map(|s| s.parse())
                    .transpose()?,
                occurred_at: from_us(row.get("occurred_at")?)
                    .ok_or_else(|| anyhow::anyhow!("invalid occurrence time"))?,
                payload: serde_json::from_str(&row.get::<_, String>("payload")?)?,
            },
        })
    },
};

/// Call after winning the domain write. Propagate errors out of the transaction.
/// The proposed ID is not part of the fact. Always use the returned ID for causes.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "first production caller lands with Project settlement"
    )
)]
pub(super) fn append_in_tx(
    tx: &Transaction<'_>,
    proposed_id: EventId,
    fact: &EventFact,
) -> anyhow::Result<EventRef> {
    let occurred_at = to_us(fact.occurred_at);
    let payload = serde_json::to_string(&fact.payload)?;
    // SQLite accepts deeper JSON than our reader. An unreadable envelope
    // would block every subscription in the scope, including unrelated ones.
    if serde_json::from_str::<serde_json::Value>(&payload)? != fact.payload {
        return Err(StorageError::Storage("lossy event payload encoding".into()).into());
    }
    let inserted = tx
        .query_row(
            r#"INSERT INTO event_log
               (event_id, scope, producer, dedup_key, kind, schema_version,
                subject_kind, subject_id, cause_id, occurred_at, payload)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
               ON CONFLICT(scope, producer, dedup_key) DO NOTHING RETURNING seq"#,
            params![
                proposed_id.to_string(),
                fact.scope.0,
                fact.producer,
                fact.dedup_key,
                fact.kind,
                fact.schema_version,
                fact.subject.kind,
                fact.subject.id,
                fact.cause.map(|id| id.to_string()),
                occurred_at,
                payload,
            ],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(seq) = inserted {
        return Ok(EventRef {
            id: proposed_id,
            position: EventPosition(seq),
        });
    }

    let mut stmt = tx
        .prepare("SELECT * FROM event_log WHERE scope = ?1 AND producer = ?2 AND dedup_key = ?3")?;
    let original =
        EVENT.required(stmt.query(params![fact.scope.0, fact.producer, fact.dedup_key])?)?;
    let mut normalized = fact.clone();
    normalized.occurred_at =
        from_us(occurred_at).ok_or_else(|| anyhow::anyhow!("invalid occurrence time"))?;
    if original.fact != normalized {
        return Err(StorageError::Conflict(format!(
            "different fact for event at position {}",
            original.reference.position.0
        ))
        .into());
    }
    Ok(original.reference)
}

struct History {
    pool: SqlitePool,
    scope: EventScope,
}

#[derive(Clone)]
struct SubscriptionKey {
    scope: EventScope,
    consumer: String,
    version: u32,
}

struct Subscription {
    pool: SqlitePool,
    key: SubscriptionKey,
}

impl Store {
    /// Bind the scope at assembly time, after checking the caller's access.
    pub fn event_replay(&self, scope: EventScope) -> Arc<dyn EventReplay> {
        Arc::new(History {
            pool: self.event_pool.clone(),
            scope,
        })
    }

    pub fn event_subscription(
        &self,
        scope: EventScope,
        consumer: String,
        version: u32,
    ) -> Arc<dyn EventSubscription> {
        Arc::new(Subscription {
            pool: self.event_pool.clone(),
            key: SubscriptionKey {
                scope,
                consumer,
                version,
            },
        })
    }
}

fn page(
    conn: &Connection,
    scope: &EventScope,
    after: EventPosition,
    through: EventPosition,
    subject: Option<&EventSubject>,
    limit: usize,
) -> anyhow::Result<Vec<LoggedEvent>> {
    if !(1..=MAX_EVENT_PAGE).contains(&limit) {
        return Err(StorageError::Storage(format!(
            "event page limit must be 1..={MAX_EVENT_PAGE}"
        ))
        .into());
    }
    let limit = i64::try_from(limit)?;
    let filter = if subject.is_some() {
        "AND subject_kind = ?5 AND subject_id = ?6"
    } else {
        ""
    };
    let mut stmt = conn.prepare(&format!(
        r#"SELECT * FROM event_log
           WHERE scope = ?1 AND seq > ?2 AND seq <= ?3 {filter}
           ORDER BY seq LIMIT ?4"#
    ))?;
    let rows = match subject {
        Some(s) => stmt.query(params![scope.0, after.0, through.0, limit, s.kind, s.id])?,
        None => stmt.query(params![scope.0, after.0, through.0, limit])?,
    };
    EVENT.complete(rows)
}

#[async_trait]
impl EventReplay for History {
    async fn head(&self) -> Result<EventPosition, StorageError> {
        let scope = self.scope.clone();
        self.pool
            .interact("event_log.head", move |conn| {
                Ok(EventPosition(conn.query_row(
                    "SELECT COALESCE(MAX(seq), 0) FROM event_log WHERE scope = ?1",
                    [scope.0],
                    |row| row.get(0),
                )?))
            })
            .await
    }

    async fn read(
        &self,
        after: EventPosition,
        through: EventPosition,
        subject: Option<&EventSubject>,
        limit: usize,
    ) -> Result<Vec<LoggedEvent>, StorageError> {
        let scope = self.scope.clone();
        let subject = subject.cloned();
        self.pool
            .interact("event_log.read", move |conn| {
                page(conn, &scope, after, through, subject.as_ref(), limit)
            })
            .await
    }
}

impl SubscriptionKey {
    fn checkpoint(&self, conn: &Connection) -> anyhow::Result<EventPosition> {
        if self.version == 0 || self.consumer.trim().is_empty() || self.scope.0.trim().is_empty() {
            return Err(StorageError::Storage("invalid event subscription".into()).into());
        }
        let position = conn
            .query_row(
                r#"SELECT position FROM event_checkpoints
                   WHERE scope = ?1 AND consumer = ?2 AND subscription_version = ?3"#,
                params![self.scope.0, self.consumer, self.version],
                |row| row.get(0),
            )
            .optional()?;
        Ok(EventPosition(position.unwrap_or_default()))
    }
}

#[async_trait]
impl EventSubscription for Subscription {
    async fn pending(&self, limit: usize) -> Result<PendingEvents, StorageError> {
        let key = self.key.clone();
        self.pool
            .interact("event_log.pending", move |conn| {
                let tx = conn.transaction()?;
                let checkpoint = key.checkpoint(&tx)?;
                let events = page(
                    &tx,
                    &key.scope,
                    checkpoint,
                    EventPosition(i64::MAX),
                    None,
                    limit,
                )?;
                tx.commit()?;
                Ok(PendingEvents { checkpoint, events })
            })
            .await
    }

    async fn acknowledge(
        &self,
        expected: EventPosition,
        next: EventPosition,
    ) -> Result<bool, StorageError> {
        let key = self.key.clone();
        self.pool
            .interact_write("event_log.acknowledge", move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                if key.checkpoint(&tx)? != expected {
                    return Ok(false);
                }
                let changed = tx.execute(
                    r#"INSERT INTO event_checkpoints (scope, consumer, subscription_version, position)
                       SELECT ?1, ?2, ?3, ?4
                       WHERE ?4 = (SELECT MIN(seq) FROM event_log WHERE scope = ?1 AND seq > ?5)
                       ON CONFLICT(scope, consumer, subscription_version)
                       DO UPDATE SET position = excluded.position"#,
                    params![key.scope.0, key.consumer, key.version, next.0, expected.0],
                )?;
                tx.commit()?;
                Ok(changed == 1)
            })
            .await
    }
}

#[cfg(test)]
mod tests;
