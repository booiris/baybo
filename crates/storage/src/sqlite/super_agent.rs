use async_trait::async_trait;
use baybo_model::event_log::{EventFact, EventScope};
use baybo_model::{AttemptId, EventId, WorkId};
use baybo_store::StorageError;
use baybo_store::event_log::{Event, LoggedEvent};
use baybo_store::work::*;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, Transaction, TransactionBehavior, params};

use super::SqlitePool;
use super::event_log::{EVENT, append_in_tx};
use super::row::RowDecoder;
use super::time::to_us;

const WORK: RowDecoder<WorkRow> = RowDecoder {
    table: "work_items",
    key: "work_id",
    decode: |row| {
        Ok(WorkRow {
            scope: EventScope(row.get("scope")?),
            id: row.get::<_, String>("work_id")?.parse()?,
            version: row.get::<_, i64>("version")?.try_into()?,
            input_seq: row.get::<_, i64>("input_seq")?.try_into()?,
            consumed_seq: row.get::<_, i64>("consumed_seq")?.try_into()?,
            data: serde_json::from_str(row.get_ref("data")?.as_str()?)?,
        })
    },
};

pub struct SqliteWorkStore {
    pool: SqlitePool,
}

impl SqliteWorkStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

fn assignment_key(id: WorkId, source: EventId) -> String {
    format!("input:{id}:{source}")
}

fn claim_key(id: WorkId, attempt: AttemptId) -> String {
    format!("claim:{id}:{attempt}")
}

fn decision_key(id: WorkId, attempt: Attempt) -> String {
    format!("decision:{id}:{}:{}", attempt.attempt_id, attempt.after_seq)
}

fn lookup(
    conn: &Connection,
    scope: &EventScope,
    key: String,
) -> anyhow::Result<Option<LoggedEvent>> {
    let mut stmt =
        conn.prepare("SELECT * FROM event_log WHERE scope=?1 AND producer=?2 AND dedup_key=?3")?;
    EVENT.optional(stmt.query(params![scope.0, WorkInputAssigned::PRODUCER, key])?)
}

fn decode<E: Event>(event: &LoggedEvent) -> anyhow::Result<E> {
    event
        .decode()?
        .ok_or_else(|| anyhow::anyhow!("unexpected work event kind"))
}

#[async_trait]
impl WorkStore for SqliteWorkStore {
    async fn candidates(
        &self,
        scope: &EventScope,
        now: DateTime<Utc>,
        after: Option<WorkId>,
        limit: u32,
    ) -> Result<Vec<WorkId>, StorageError> {
        let scope = scope.clone();
        self.pool
            .interact("work.candidates", move |conn| {
                let mut stmt = conn.prepare(
                    r#"SELECT work_id FROM work_items
                   WHERE scope=?1 AND work_id>?2
                   AND (active_id IS NOT NULL OR (state='Queued' AND retry_at<=?3))
                   ORDER BY work_id LIMIT ?4"#,
                )?;
                let rows = stmt.query(params![
                    scope.0,
                    after.map(|id| id.to_string()).unwrap_or_default(),
                    to_us(now),
                    limit
                ])?;
                RowDecoder {
                    table: WORK.table,
                    key: WORK.key,
                    decode: |row| Ok(row.get::<_, String>("work_id")?.parse()?),
                }
                .complete(rows)
            })
            .await
    }

    async fn load(&self, scope: &EventScope, id: WorkId) -> Result<Option<WorkRow>, StorageError> {
        let scope = scope.clone();
        self.pool
            .interact("work.load", move |conn| {
                let mut stmt =
                    conn.prepare("SELECT * FROM work_items WHERE scope=?1 AND work_id=?2")?;
                WORK.optional(stmt.query(params![scope.0, id.to_string()])?)
            })
            .await
    }

    async fn source(
        &self,
        scope: &EventScope,
        id: EventId,
    ) -> Result<Option<LoggedEvent>, StorageError> {
        let scope = scope.clone();
        self.pool
            .interact("work.source", move |conn| {
                let mut stmt =
                    conn.prepare("SELECT * FROM event_log WHERE scope=?1 AND event_id=?2")?;
                EVENT.optional(stmt.query(params![scope.0, id.to_string()])?)
            })
            .await
    }

    async fn assignment(
        &self,
        scope: &EventScope,
        id: WorkId,
        source: EventId,
    ) -> Result<Option<WorkInputAssigned>, StorageError> {
        let scope = scope.clone();
        self.pool
            .interact("work.assignment", move |conn| {
                lookup(conn, &scope, assignment_key(id, source))?
                    .as_ref()
                    .map(decode)
                    .transpose()
            })
            .await
    }

    async fn inputs(
        &self,
        scope: &EventScope,
        id: WorkId,
        attempt: Attempt,
    ) -> Result<Vec<WorkInputAssigned>, StorageError> {
        let scope = scope.clone();
        self.pool
            .interact("work.inputs", move |conn| {
                let subject = work_subject(&id);
                let mut stmt = conn.prepare(
                    r#"SELECT * FROM event_log WHERE scope=?1 AND subject_kind=?2 AND subject_id=?3
                   AND producer=?4 AND kind=?5 AND json_extract(payload,'$.input_seq') <= ?6
                   ORDER BY seq DESC LIMIT ?7"#,
                )?;
                let through = i64::try_from(attempt.through_seq)?;
                let count = through - i64::try_from(attempt.after_seq)?;
                anyhow::ensure!(count > 0, "invalid input range");
                let rows = EVENT.complete(stmt.query(params![
                    scope.0,
                    subject.kind,
                    subject.id,
                    WorkInputAssigned::PRODUCER,
                    WorkInputAssigned::KIND,
                    through,
                    count
                ])?)?;
                rows.iter().rev().map(decode).collect()
            })
            .await
    }

    async fn decision(
        &self,
        scope: &EventScope,
        id: WorkId,
        attempt: Attempt,
    ) -> Result<Option<Decision>, StorageError> {
        let scope = scope.clone();
        self.pool
            .interact("work.decision", move |conn| {
                let Some(saved) = lookup(conn, &scope, decision_key(id, attempt))? else {
                    return Ok(None);
                };
                let Some(claim) = lookup(conn, &scope, claim_key(id, attempt.attempt_id))? else {
                    anyhow::bail!("missing claim for settled attempt");
                };
                let claim: AttemptClaimed = decode(&claim)?;
                if claim.work_id != id
                    || claim.attempt_id != attempt.attempt_id
                    || claim.turn_id != attempt.turn_id
                    || claim.through_seq != attempt.through_seq
                {
                    return Ok(None);
                }
                if saved.decode::<WorkCompleted>()?.is_some() {
                    Ok(Some(Decision::Completed))
                } else {
                    Ok(Some(decode::<WorkStateChanged>(&saved)?.decision))
                }
            })
            .await
    }

    async fn commit(
        &self,
        row: WorkRow,
        change: WorkChange,
        now: DateTime<Utc>,
    ) -> Result<Commit, StorageError> {
        let write = Write {
            row,
            change,
            now,
            primary: EventId::new(),
            conclusion: EventId::new(),
            notification: EventId::new(),
        };
        self.pool
            .interact_write("work.commit", move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let outcome = write.save(&tx)?;
                if outcome == Commit::Saved {
                    write.publish(&tx)?;
                    tx.commit()?;
                }
                Ok(outcome)
            })
            .await
    }
}

struct Write {
    row: WorkRow,
    change: WorkChange,
    now: DateTime<Utc>,
    primary: EventId,
    conclusion: EventId,
    notification: EventId,
}

impl Write {
    fn save(&self, tx: &Transaction<'_>) -> anyhow::Result<Commit> {
        let row = &self.row;
        let data = serde_json::to_string(&row.data)?;
        let id = row.id.to_string();
        let claim = matches!(self.change, WorkChange::Claim { .. });
        if let WorkChange::Claim { active_limit } = self.change {
            let count: u32 = tx.query_row(
                "SELECT count(*) FROM work_items WHERE scope=?1 AND active_id IS NOT NULL",
                [&row.scope.0],
                |r| r.get(0),
            )?;
            if count >= active_limit {
                return Ok(Commit::AtCapacity);
            }
        }
        let changed = if row.version == 1 && matches!(self.change, WorkChange::Assign(_)) {
            tx.execute(
                r#"INSERT INTO work_items(scope,work_id,version,input_seq,consumed_seq,data)
                   VALUES (?1,?2,1,1,0,?3) ON CONFLICT(scope,work_id) DO NOTHING"#,
                params![row.scope.0, id, data],
            )?
        } else {
            let ending = match self.change {
                WorkChange::End { attempt, .. } => Some(attempt.attempt_id.to_string()),
                _ => None,
            };
            tx.execute(
                r#"UPDATE work_items SET version=?3, input_seq=?4, consumed_seq=?5, data=?6
                   WHERE scope=?1 AND work_id=?2 AND version=?3-1
                   AND (NOT ?7 OR (state='Queued' AND retry_at<=?8 AND active_id IS NULL))
                   AND (?9 IS NULL OR active_id=?9)"#,
                params![
                    row.scope.0,
                    id,
                    i64::try_from(row.version)?,
                    i64::try_from(row.input_seq)?,
                    i64::try_from(row.consumed_seq)?,
                    data,
                    claim,
                    to_us(self.now),
                    ending
                ],
            )?
        };
        Ok(if changed == 1 {
            Commit::Saved
        } else {
            Commit::Stale
        })
    }

    fn append<E: Event + PartialEq>(
        &self,
        tx: &Transaction<'_>,
        id: EventId,
        dedup_key: String,
        cause: Option<EventId>,
        event: E,
    ) -> anyhow::Result<EventId> {
        let fact = EventFact {
            scope: self.row.scope.clone(),
            dedup_key,
            cause,
            occurred_at: self.now,
            event,
        };
        Ok(append_in_tx(tx, id, &fact)?.id)
    }

    fn publish(&self, tx: &Transaction<'_>) -> anyhow::Result<()> {
        let row = &self.row;
        let work_id = row.id;
        let version = row.version;
        match self.change {
            WorkChange::Assign(source_event_id) => {
                self.append(
                    tx,
                    self.primary,
                    assignment_key(work_id, source_event_id),
                    Some(source_event_id),
                    WorkInputAssigned {
                        work_id,
                        input_seq: row.input_seq,
                        source_event_id,
                    },
                )?;
            }
            WorkChange::Claim { .. } => {
                let WorkState::Running { active } = row.data.state else {
                    anyhow::bail!("missing active claim");
                };
                self.append(
                    tx,
                    self.primary,
                    claim_key(work_id, active.attempt_id),
                    None,
                    AttemptClaimed {
                        work_id,
                        attempt_id: active.attempt_id,
                        turn_id: active.turn_id,
                        session_id: row.data.session_id.clone(),
                        through_seq: active.through_seq,
                    },
                )?;
            }
            WorkChange::Stop(decision) => {
                self.append(
                    tx,
                    self.primary,
                    format!("stop:{work_id}"),
                    None,
                    WorkStateChanged {
                        work_id,
                        version,
                        decision,
                    },
                )?;
            }
            WorkChange::End {
                attempt,
                decision,
                notify,
            } => {
                let attempt_id = attempt.attempt_id;
                let ended = self.append(
                    tx,
                    self.primary,
                    format!("end:{work_id}:{attempt_id}"),
                    None,
                    AttemptEnded {
                        work_id,
                        attempt_id,
                        turn_id: attempt.turn_id,
                    },
                )?;
                let key = decision_key(work_id, attempt);
                let cause = if decision == Decision::Completed {
                    self.append(
                        tx,
                        self.conclusion,
                        key,
                        Some(ended),
                        WorkCompleted {
                            work_id,
                            result_version: version,
                        },
                    )?
                } else {
                    self.append(
                        tx,
                        self.conclusion,
                        key,
                        Some(ended),
                        WorkStateChanged {
                            work_id,
                            version,
                            decision,
                        },
                    )?
                };
                if notify {
                    self.append(
                        tx,
                        self.notification,
                        format!("notify:{work_id}:{version}"),
                        Some(cause),
                        NotificationRequested {
                            work_id,
                            result_version: version,
                            home_session_id: row.data.spec.home.clone(),
                        },
                    )?;
                }
            }
        }
        Ok(())
    }
}
