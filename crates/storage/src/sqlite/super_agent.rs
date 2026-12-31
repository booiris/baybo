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

mod columns;
use columns::WORK;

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

fn notification_key(id: WorkId, version: u64) -> String {
    format!("notify:{id}:{version}")
}

fn suppression_key(source: EventId) -> String {
    format!("suppress:{source}")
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

fn event_by_id(
    conn: &Connection,
    scope: &EventScope,
    id: EventId,
) -> anyhow::Result<Option<LoggedEvent>> {
    let mut stmt = conn.prepare("SELECT * FROM event_log WHERE scope=?1 AND event_id=?2")?;
    EVENT.optional(stmt.query(params![scope.0, id.to_string()])?)
}

fn load_claim(
    conn: &Connection,
    scope: &EventScope,
    id: WorkId,
    attempt: AttemptId,
) -> anyhow::Result<AttemptClaimed> {
    let event = lookup(conn, scope, claim_key(id, attempt))?
        .ok_or_else(|| anyhow::anyhow!("missing claim for settled attempt"))?;
    decode(&event)
}

pub(super) fn notification_pending(
    conn: &Connection,
    scope: &EventScope,
    source: EventId,
    request: &NotificationRequested,
) -> anyhow::Result<bool> {
    let key = notification_key(request.work_id, request.result_version);
    let original =
        lookup(conn, scope, key)?.ok_or_else(|| anyhow::anyhow!("unknown notification request"))?;
    anyhow::ensure!(
        original.reference.id == source && decode::<NotificationRequested>(&original)? == *request,
        "notification identity mismatch"
    );
    let Some(event) = lookup(conn, scope, suppression_key(source))? else {
        return Ok(true);
    };
    let suppressed: NotificationSuppressed = decode(&event)?;
    anyhow::ensure!(
        event.cause == Some(source)
            && suppressed.work_id == request.work_id
            && suppressed.result_version == request.result_version,
        "notification suppression mismatch"
    );
    Ok(false)
}

#[async_trait]
impl WorkStore for SqliteWorkStore {
    async fn notification_pending(
        &self,
        scope: &EventScope,
        source: EventId,
        request: &NotificationRequested,
    ) -> Result<bool, StorageError> {
        let scope = scope.clone();
        let request = request.clone();
        self.pool
            .interact("work.notification_pending", move |conn| {
                notification_pending(conn, &scope, source, &request)
            })
            .await
    }

    async fn suppress_notification(
        &self,
        scope: &EventScope,
        source: EventId,
        request: &NotificationRequested,
        reason: SuppressionReason,
        now: DateTime<Utc>,
    ) -> Result<(), StorageError> {
        let scope = scope.clone();
        let request = request.clone();
        self.pool.interact_write("work.suppress_notification", move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if notification_pending(&tx, &scope, source, &request)? {
                // Another consumer may already have written the row but lost its ACK.
                let delivered: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM session_messages WHERE session_id=?1 AND source_event_id=?2)",
                    params![request.super_agent_session_id.as_str(), source.to_string()], |row| row.get(0))?;
                if !delivered {
                    append_in_tx(&tx, EventId::new(), &EventFact {
                        scope: scope.clone(), dedup_key: suppression_key(source), cause: Some(source), occurred_at: now,
                        event: NotificationSuppressed {
                            work_id: request.work_id, result_version: request.result_version, reason,
                        },
                    })?;
                }
            }
            tx.commit()?;
            Ok(())
        }).await
    }

    async fn begin_effect(
        &self,
        scope: &EventScope,
        id: WorkId,
        turn: baybo_model::TurnId,
    ) -> Result<bool, StorageError> {
        let scope = scope.clone();
        self.pool
            .interact_write("work.begin_effect", move |conn| {
                Ok(conn.execute(
                    "UPDATE work_items SET effect_turn=?3
                   WHERE scope=?1 AND work_id=?2 AND grant_access='Inherit'
                     AND state='Running' AND turn_id=?3",
                    params![scope.0, id.to_string(), turn.to_string()],
                )? == 1)
            })
            .await
    }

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
                   AND (attempt_id IS NOT NULL OR (state='Queued' AND retry_at<=?3))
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

    async fn load_claim(
        &self,
        scope: &EventScope,
        id: WorkId,
        attempt: AttemptId,
    ) -> Result<AttemptClaimed, StorageError> {
        let scope = scope.clone();
        self.pool
            .interact("work.load_claim", move |conn| {
                load_claim(conn, &scope, id, attempt)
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
            .interact("work.source", move |conn| event_by_id(conn, &scope, id))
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

    async fn latest_answer(
        &self,
        scope: &EventScope,
        id: WorkId,
        version: u64,
    ) -> Result<Option<(AttemptClaimed, WorkInputAssigned)>, StorageError> {
        let scope = scope.clone();
        self.pool
            .interact("work.latest_answer", move |conn| {
                let subject = work_subject(&id);
                let mut questions = conn.prepare(
                    r#"SELECT * FROM event_log WHERE scope=?1 AND subject_kind=?2 AND subject_id=?3
                   AND producer=?4 AND kind=?5 AND payload -> 'decision' = ?6
                   AND json_extract(payload,'$.version') < ?7 ORDER BY seq DESC LIMIT 1"#,
                )?;
                let Some(question) = EVENT.optional(questions.query(params![
                    scope.0,
                    subject.kind,
                    subject.id,
                    WorkStateChanged::PRODUCER,
                    WorkStateChanged::KIND,
                    serde_json::to_string(&Decision::WaitingUser)?,
                    i64::try_from(version)?
                ])?)?
                else {
                    return Ok(None);
                };
                decode::<WorkStateChanged>(&question)?;
                let cause = question
                    .cause
                    .ok_or_else(|| anyhow::anyhow!("missing question cause"))?;
                let end = event_by_id(conn, &scope, cause)?
                    .ok_or_else(|| anyhow::anyhow!("missing end for user question"))?;
                let ended: AttemptEnded = decode(&end)?;
                let claim = load_claim(conn, &scope, id, ended.attempt_id)?;
                anyhow::ensure!(
                    ended.work_id == id
                        && claim.work_id == id
                        && claim.attempt_id == ended.attempt_id
                        && claim.turn_id == ended.turn_id,
                    "inconsistent claim for user question"
                );

                // WaitingUser admits only the matching answer as its next assignment.
                let mut answers = conn.prepare(
                    r#"SELECT * FROM event_log WHERE scope=?1 AND subject_kind=?2 AND subject_id=?3
                   AND producer=?4 AND kind=?5 AND seq>?6 ORDER BY seq LIMIT 1"#,
                )?;
                let answer = EVENT.required(answers.query(params![
                    scope.0,
                    subject.kind,
                    subject.id,
                    WorkInputAssigned::PRODUCER,
                    WorkInputAssigned::KIND,
                    question.reference.position.0
                ])?)?;
                Ok(Some((claim, decode(&answer)?)))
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
                let claim = load_claim(conn, &scope, id, attempt.attempt_id)?;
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
        let id = row.id.to_string();
        let scope = &row.scope.0;
        let version = i64::try_from(row.version)?;
        let changed = match self.change {
            WorkChange::Create(_) => columns::insert(tx, row)?,
            WorkChange::Assign(_) => tx.execute(
                r#"UPDATE work_items SET version=?3, input_seq=?4
                   WHERE scope=?1 AND work_id=?2 AND version=?3-1 AND input_seq=?4-1
                     AND state IN ('Running','Queued')"#,
                params![scope, id, version, i64::try_from(row.input_seq)?],
            )?,
            WorkChange::Wake(_) => {
                let WorkState::Queued { retry_at } = row.state else {
                    anyhow::bail!("wake requires queued work");
                };
                tx.execute(
                    r#"UPDATE work_items SET version=?3, input_seq=?4, state='Queued',
                              retry_at=?5, wait_run_id=NULL, question_id=NULL, question=NULL
                       WHERE scope=?1 AND work_id=?2 AND version=?3-1 AND input_seq=?4-1
                         AND state IN ('WaitingUser','WaitingEvent')"#,
                    params![
                        scope,
                        id,
                        version,
                        i64::try_from(row.input_seq)?,
                        to_us(retry_at)
                    ],
                )?
            }
            WorkChange::Claim { active_limit } => {
                let count: u32 = tx.query_row(
                    "SELECT count(*) FROM work_items WHERE scope=?1 AND attempt_id IS NOT NULL",
                    [scope],
                    |r| r.get(0),
                )?;
                if count >= active_limit {
                    return Ok(Commit::AtCapacity);
                }
                let active = self.claimed()?;
                tx.execute(
                    r#"UPDATE work_items SET version=?3, state='Running', retry_at=NULL,
                              attempt_id=?4, turn_id=?5, through_seq=?6, remaining=?9
                       WHERE scope=?1 AND work_id=?2 AND version=?3-1 AND state='Queued'
                         AND retry_at<=?7 AND consumed_seq=?8 AND remaining=?9+1"#,
                    params![
                        scope,
                        id,
                        version,
                        active.attempt_id.to_string(),
                        active.turn_id.to_string(),
                        i64::try_from(active.through_seq)?,
                        to_us(self.now),
                        i64::try_from(active.after_seq)?,
                        row.remaining,
                    ],
                )?
            }
            WorkChange::Stop(Decision::Stopping) => tx.execute(
                r#"UPDATE work_items SET version=?3, state='Stopping'
                   WHERE scope=?1 AND work_id=?2 AND version=?3-1 AND state='Running'"#,
                params![scope, id, version],
            )?,
            WorkChange::Stop(_) => tx.execute(
                r#"UPDATE work_items SET version=?3, state='Cancelled', retry_at=NULL,
                          wait_run_id=NULL, question_id=NULL, question=NULL
                   WHERE scope=?1 AND work_id=?2 AND version=?3-1
                     AND state IN ('Queued','WaitingUser','WaitingEvent')"#,
                params![scope, id, version],
            )?,
            WorkChange::End { attempt, .. } => columns::end_attempt(tx, row, attempt)?,
        };
        Ok(if changed == 1 {
            Commit::Saved
        } else {
            Commit::Stale
        })
    }

    fn claimed(&self) -> anyhow::Result<Attempt> {
        let WorkState::Running { active } = self.row.state else {
            anyhow::bail!("missing active claim");
        };
        Ok(active)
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
            WorkChange::Create(source_event_id)
            | WorkChange::Assign(source_event_id)
            | WorkChange::Wake(source_event_id) => {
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
                let active = self.claimed()?;
                self.append(
                    tx,
                    self.primary,
                    claim_key(work_id, active.attempt_id),
                    None,
                    AttemptClaimed {
                        work_id,
                        attempt_id: active.attempt_id,
                        turn_id: active.turn_id,
                        session_id: row.session_id.clone(),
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
                        notification_key(work_id, version),
                        Some(cause),
                        NotificationRequested {
                            work_id,
                            result_version: version,
                            super_agent_session_id: row.spec.super_agent_session_id.clone(),
                        },
                    )?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
