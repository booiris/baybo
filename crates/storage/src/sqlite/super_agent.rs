use std::sync::Arc;

use async_trait::async_trait;
use baybo_model::event_log::{EventFact, EventPosition, EventScope};
use baybo_model::{AttemptId, ChannelType, EventId, SessionId, WorkId};
use baybo_store::event_log::{Event, LoggedEvent};
use baybo_store::work::intake::*;
use baybo_store::work::*;
use baybo_store::{BlobStore, StorageError};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use uuid::Uuid;

use super::event_log::{EVENT, append_in_tx, event_by_id};
use super::row::RowDecoder;
use super::time::to_us;
use super::{SqliteBlobStore, SqlitePool};

mod columns;
mod intake;
use columns::WORK;

pub struct SqliteWorkStore {
    pool: SqlitePool,
    blobs: Arc<SqliteBlobStore>,
}

impl SqliteWorkStore {
    pub fn new(pool: SqlitePool, blobs: Arc<SqliteBlobStore>) -> Self {
        Self { pool, blobs }
    }
}

fn assignment_key(id: WorkId, source: EventId) -> String {
    format!("input:{id}:{source}")
}

fn checked_assignment(event: &LoggedEvent, id: WorkId) -> anyhow::Result<WorkInputAssigned> {
    let assignment: WorkInputAssigned = decode(event)?;
    anyhow::ensure!(
        assignment.work_id == id
            && assignment.input_seq > 0
            && event.cause == Some(assignment.source_event_id)
            && event.dedup_key == assignment_key(id, assignment.source_event_id),
        "inconsistent work assignment"
    );
    Ok(assignment)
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

fn denial_key(id: WorkId, version: u64) -> String {
    format!("denied:{id}:{version}")
}

fn restore_denials<'a>(
    conn: &Connection,
    rows: impl IntoIterator<Item = &'a mut WorkRow>,
) -> anyhow::Result<()> {
    for row in rows {
        if matches!(
            row.state,
            WorkState::Failed {
                reason: Failure::Permission
            }
        ) {
            let event = lookup(conn, &row.scope, denial_key(row.id, row.version))?
                .ok_or_else(|| anyhow::anyhow!("missing work denial"))?;
            let fact: WorkExecutionDenied = decode(&event)?;
            anyhow::ensure!(
                fact.work_id == row.id && fact.version == row.version,
                "mismatched work denial"
            );
            row.denial = Some(fact.denial);
        }
    }
    Ok(())
}

fn lookup(
    conn: &Connection,
    scope: &EventScope,
    key: String,
) -> anyhow::Result<Option<LoggedEvent>> {
    lookup_for(conn, scope, WorkInputAssigned::PRODUCER, key)
}

fn lookup_for(
    conn: &Connection,
    scope: &EventScope,
    producer: &str,
    key: String,
) -> anyhow::Result<Option<LoggedEvent>> {
    let mut stmt =
        conn.prepare("SELECT * FROM event_log WHERE scope=?1 AND producer=?2 AND dedup_key=?3")?;
    EVENT.optional(stmt.query(params![scope.0, producer, key])?)
}

fn decode<E: Event>(event: &LoggedEvent) -> anyhow::Result<E> {
    event
        .decode()?
        .ok_or_else(|| anyhow::anyhow!("unexpected work event kind"))
}

fn load_claim(
    conn: &Connection,
    scope: &EventScope,
    id: WorkId,
    attempt: AttemptId,
) -> anyhow::Result<AttemptClaimed> {
    let event = lookup(conn, scope, claim_key(id, attempt))?
        .ok_or_else(|| anyhow::anyhow!("missing claim for Work attempt"))?;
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

    async fn page(
        &self,
        scope: &EventScope,
        owner: &str,
        super_agent_session_id: &SessionId,
        after: Option<WorkId>,
        limit: u32,
    ) -> Result<Vec<WorkRow>, StorageError> {
        let (scope, owner, super_agent_session_id) = (
            scope.clone(),
            owner.to_owned(),
            super_agent_session_id.clone(),
        );
        self.pool
            .interact("work.page", move |conn| {
                let mut stmt = conn.prepare(
                    r#"SELECT * FROM work_items
                       WHERE scope=?1 AND grant_owner=?2 AND super_agent_session_id=?3
                         AND grant_channel=?4 AND work_id>?5
                       ORDER BY work_id LIMIT ?6"#,
                )?;
                let mut rows = WORK.complete(stmt.query(params![
                    scope.0,
                    owner,
                    super_agent_session_id.as_str(),
                    ChannelType::OWNER,
                    after.map(|id| id.to_string()).unwrap_or_default(),
                    limit,
                ])?)?;
                restore_denials(conn, &mut rows)?;
                Ok(rows)
            })
            .await
    }

    async fn route_window(
        &self,
        scope: &EventScope,
        owner: &str,
        session: &SessionId,
        echo: EchoedInput,
        limit: u32,
    ) -> Result<RouteWindow, StorageError> {
        let (scope, owner, session) = (scope.clone(), owner.to_owned(), session.clone());
        self.pool.interact("work.route_window", move |conn| {
            let tx = conn.transaction()?;
            let gap = tx.query_row(
                r#"SELECT EXISTS(SELECT 1 FROM event_log e
                   WHERE e.scope=?1 AND e.producer=?2 AND e.kind=?3 AND e.seq<?4
                   AND NOT EXISTS (SELECT 1 FROM event_log d
                       JOIN session_messages m ON m.session_id=?6 AND m.source_event_id=e.event_id
                       WHERE d.scope=e.scope AND d.cause_id=e.event_id
                         AND d.producer=?2 AND d.kind=?5 AND m.ordinal<?7))"#,
                params![scope.0, SuperAgentInputAccepted::PRODUCER, SuperAgentInputAccepted::KIND,
                    echo.source.position.0, SuperAgentInputDecided::KIND, session.as_str(), echo.ordinal],
                |row| row.get(0),
            )?;
            let mut stmt = tx.prepare(
                r#"SELECT w.* FROM work_items w
                   JOIN event_log e ON e.scope=w.scope AND e.event_id=w.goal_event_id
                   JOIN session_messages m ON m.session_id=w.super_agent_session_id AND m.source_event_id=e.event_id
                   WHERE w.scope=?1 AND w.grant_owner=?2 AND w.super_agent_session_id=?3
                     AND w.grant_channel=?4 AND e.producer=?5 AND e.kind=?6
                     AND e.seq<?7 AND m.ordinal<?8
                   ORDER BY w.state IN ('Done','Cancelled','Failed'), e.seq DESC, w.work_id LIMIT ?9"#)?;
            let mut rows = WORK.complete(stmt.query(params![scope.0, owner, session.as_str(), ChannelType::OWNER,
                SuperAgentInputAccepted::PRODUCER, SuperAgentInputAccepted::KIND, echo.source.position.0,
                echo.ordinal, limit])?)?;
            restore_denials(&tx, &mut rows)?;
            Ok(RouteWindow {
                incomplete: gap,
                work: rows,
                stop_prompt: intake::visible_stop_prompt(&tx, &scope, &session, echo.source.id, echo.ordinal)?,
            })
        }).await
    }

    async fn input_snapshot(
        &self,
        scope: &EventScope,
        input: &SuperAgentInputAccepted,
    ) -> Result<InputSnapshot, StorageError> {
        let (scope, input) = (scope.clone(), input.clone());
        self.pool
            .interact("work.input_snapshot", move |conn| {
                let tx = conn.transaction()?;
                intake::snapshot(&tx, &scope, &input)
            })
            .await
    }

    async fn pending_inputs(
        &self,
        scope: &EventScope,
        owner: &str,
        session: &SessionId,
        after: EventPosition,
        limit: u32,
    ) -> Result<Vec<EchoedInput>, StorageError> {
        let (scope, owner, session) = (scope.clone(), owner.to_owned(), session.clone());
        self.pool
            .interact("work.pending_inputs", move |conn| {
                let tx = conn.transaction()?;
                intake::pending(&tx, &scope, &owner, &session, after, limit)
            })
            .await
    }

    async fn material_usage(&self, scope: &EventScope) -> Result<MaterialUsage, StorageError> {
        let scope = scope.clone();
        self.pool
            .interact("work.material_usage", move |conn| {
                intake::usage(conn, &scope)
            })
            .await
    }

    async fn accept(
        &self,
        scope: &EventScope,
        input: &SuperAgentInputAccepted,
        text: String,
        limits: IntakeLimits,
    ) -> Result<InputCommit, StorageError> {
        let (scope, input) = (scope.clone(), input.clone());
        let staged = input.clone();
        let staging_scope = scope.clone();
        let size = text.len() as u64;
        let digest = content_digest(&text);
        let outcome = self
            .pool
            .interact_write("work.reserve_input", move |conn| {
                anyhow::ensure!(digest == staged.content_digest, "inconsistent input digest");
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let outcome = intake::reserve(&tx, &staging_scope, &staged, size, limits)?;
                tx.commit()?;
                Ok(outcome)
            })
            .await?;
        if !matches!(outcome, InputCommit::Saved) {
            return Ok(outcome);
        }
        self.blobs.write_reserved(text, intake::MIME).await?;
        self.pool
            .interact_write("work.accept", move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let outcome = intake::accept(&tx, &scope, input.clone())?;
                tx.commit()?;
                Ok(outcome)
            })
            .await
    }

    async fn read_input(
        &self,
        scope: &EventScope,
        input: &SuperAgentInputAccepted,
    ) -> Result<Option<String>, StorageError> {
        let owner = intake::uploader(scope, input);
        let Some(id) = self
            .pool
            .interact("work.material", move |conn| intake::material(conn, &owner))
            .await?
        else {
            return Ok(None);
        };
        match self.blobs.get(&id).await {
            Ok(bytes) => Ok(String::from_utf8(bytes)
                .ok()
                .filter(|s| !s.trim().is_empty() && content_digest(s) == input.content_digest)),
            Err(StorageError::NotFound(_)) => Ok(None),
            Err(err) => Err(err),
        }
    }

    async fn decide_input(
        &self,
        scope: &EventScope,
        input: &SuperAgentInputAccepted,
        decision: &SuperAgentInputDecided,
        changes: Vec<(WorkRow, WorkChange)>,
        open_limit: u32,
        now: DateTime<Utc>,
    ) -> Result<Commit, StorageError> {
        let (scope, input, decision) = (scope.clone(), input.clone(), decision.clone());
        let writes: Vec<_> = changes
            .into_iter()
            .map(|(row, change)| Write::new(row, change, now))
            .collect();
        self.pool
            .interact_write("work.decide_input", move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let outcome =
                    intake::decide(&tx, &scope, &input, &decision, &writes, open_limit, now)?;
                if outcome == Commit::Saved {
                    tx.commit()?;
                }
                Ok(outcome)
            })
            .await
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
                   ORDER BY work_id"#,
                )?;
                let rows = stmt.query(params![
                    scope.0,
                    after.map(|id| id.to_string()).unwrap_or_default(),
                    to_us(now)
                ])?;
                RowDecoder {
                    table: WORK.table,
                    key: WORK.key,
                    decode: |row| {
                        let raw = row.get_ref(WORK.key)?.as_str()?;
                        let id: WorkId = raw.parse()?;
                        // The next exclusive cursor must sort exactly like the stored key.
                        anyhow::ensure!(id.to_string() == raw, "noncanonical Work ID");
                        Ok(id)
                    },
                }
                .list_limited(rows, limit as usize)
            })
            .await
    }

    async fn load(&self, scope: &EventScope, id: WorkId) -> Result<Option<WorkRow>, StorageError> {
        let scope = scope.clone();
        self.pool
            .interact("work.load", move |conn| {
                let mut stmt =
                    conn.prepare("SELECT * FROM work_items WHERE scope=?1 AND work_id=?2")?;
                let mut item = WORK.optional(stmt.query(params![scope.0, id.to_string()])?)?;
                restore_denials(conn, item.as_mut_slice())?;
                Ok(item)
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
                    .map(|event| checked_assignment(event, id))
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
                if !claim.matches_attempt(id, attempt) {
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
        let write = Write::new(row, change, now);
        self.pool
            .interact_write("work.commit", move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let outcome = write.apply(&tx)?;
                if outcome == Commit::Saved {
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
    denial_id: Option<EventId>,
    conclusion: EventId,
    notification: EventId,
}

impl Write {
    fn new(row: WorkRow, change: WorkChange, now: DateTime<Utc>) -> Self {
        Self {
            denial_id: row.denial.map(|_| EventId::new()),
            row,
            change,
            now,
            primary: EventId::new(),
            conclusion: EventId::new(),
            notification: EventId::new(),
        }
    }

    fn apply(&self, tx: &Transaction<'_>) -> anyhow::Result<Commit> {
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
                              retry_at=?5, wait_run_id=NULL, question_id=NULL, question=NULL,
                              effect_turn=NULL,
                              grant_access=CASE WHEN question='VerifyEffects' AND ?6
                                                AND grant_access='Inherit' THEN 'ReadOnly'
                                                ELSE grant_access END
                       WHERE scope=?1 AND work_id=?2 AND version=?3-1 AND input_seq=?4-1
                         AND state IN ('WaitingUser','WaitingEvent')"#,
                    params![
                        scope,
                        id,
                        version,
                        i64::try_from(row.input_seq)?,
                        to_us(retry_at),
                        row.spec.grant.agent.access == WorkAccess::ReadOnly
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
            WorkChange::DenyQueued => tx.execute(
                r#"UPDATE work_items SET version=?3, state='Failed', retry_at=NULL,
                          failure_reason='Permission'
                   WHERE scope=?1 AND work_id=?2 AND version=?3-1 AND state='Queued'"#,
                params![scope, id, version],
            )?,
            WorkChange::Stop(Decision::Stopping) => tx.execute(
                r#"UPDATE work_items SET version=?3, state='Stopping'
                   WHERE scope=?1 AND work_id=?2 AND version=?3-1 AND state='Running'"#,
                params![scope, id, version],
            )?,
            WorkChange::Stop(_) => tx.execute(
                r#"UPDATE work_items SET version=?3, state='Cancelled', retry_at=NULL,
                          effect_turn=CASE WHEN question='VerifyEffects' THEN effect_turn END,
                          wait_run_id=NULL, question_id=NULL, question=NULL
                   WHERE scope=?1 AND work_id=?2 AND version=?3-1
                     AND state IN ('Queued','WaitingUser','WaitingEvent')"#,
                params![scope, id, version],
            )?,
            WorkChange::End { attempt, .. } => columns::end_attempt(tx, row, attempt)?,
        };
        Ok(if changed == 1 {
            self.publish(tx)?;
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
            WorkChange::DenyQueued => {
                let cause = self.denial(tx, None)?;
                let changed = self.append(
                    tx,
                    self.conclusion,
                    format!("reject:{work_id}:{version}"),
                    Some(cause),
                    WorkStateChanged {
                        work_id,
                        version,
                        decision: Decision::Failed(Failure::Permission),
                    },
                )?;
                self.notify(tx, changed)?;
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
                let cause = if row.denial.is_some() {
                    self.denial(tx, Some(ended))?
                } else {
                    ended
                };
                let key = decision_key(work_id, attempt);
                let cause = if decision == Decision::Completed {
                    self.append(
                        tx,
                        self.conclusion,
                        key,
                        Some(cause),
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
                        Some(cause),
                        WorkStateChanged {
                            work_id,
                            version,
                            decision,
                        },
                    )?
                };
                if notify {
                    self.notify(tx, cause)?;
                }
            }
        }
        Ok(())
    }

    fn denial(&self, tx: &Transaction<'_>, cause: Option<EventId>) -> anyhow::Result<EventId> {
        let row = &self.row;
        let (id, denial) = self
            .denial_id
            .zip(row.denial)
            .ok_or_else(|| anyhow::anyhow!("missing work denial"))?;
        self.append(
            tx,
            id,
            denial_key(row.id, row.version),
            cause,
            WorkExecutionDenied {
                work_id: row.id,
                version: row.version,
                denial,
            },
        )
    }

    fn notify(&self, tx: &Transaction<'_>, cause: EventId) -> anyhow::Result<EventId> {
        let row = &self.row;
        self.append(
            tx,
            self.notification,
            notification_key(row.id, row.version),
            Some(cause),
            NotificationRequested {
                work_id: row.id,
                result_version: row.version,
                super_agent_session_id: row.spec.super_agent_session_id.clone(),
            },
        )
    }
}

#[cfg(test)]
mod tests;
