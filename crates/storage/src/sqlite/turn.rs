use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use rusqlite::types::Value;

use super::payload::EncodedText;
use super::{SqlitePool, row::RowDecoder};
use baybo_model::{SessionId, TurnId};
use baybo_store::turn::{Result, TurnHeader, TurnUpdate, TurnUpgrade};
use baybo_store::{SessionTurnBounds, SessionTurnStats, StorageError, TurnRow, TurnStore};

pub struct SqliteTurnStore {
    pool: SqlitePool,
}

impl SqliteTurnStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

const HEADER_COLS: &str = "id, session_id, parent_turn_id, origin, kind, status_kind,
     created_at, started_at, ended_at, created_subus_ns, started_subus_ns, ended_subus_ns";

fn encode_body(body: String) -> Result<EncodedText> {
    EncodedText::prepare(body, "{}".into()).map_err(StorageError::Internal)
}

// Keep exact instants (including recovery's trace timestamps) without
// putting per-turn timestamps in the content-addressed payload.
const NS_PER_US: u32 = 1_000;

fn subus_ns(at: DateTime<Utc>) -> u32 {
    at.timestamp_subsec_nanos() % NS_PER_US
}

fn turn_time(us: i64, ns: u32) -> anyhow::Result<DateTime<Utc>> {
    anyhow::ensure!(ns < NS_PER_US, "invalid turn timestamp remainder");
    super::time::from_us(us)
        .and_then(|at| at.checked_add_signed(TimeDelta::nanoseconds(ns.into())))
        .ok_or_else(|| anyhow::anyhow!("turn timestamp out of range"))
}

/// Shared by recovery, activity and interruption queries. The enum parity
/// test prevents a new state silently dropping out of recovery.
const NON_TERMINAL_STATUS_SQL: &str = "'pending', 'in_progress', 'stuck'";

fn parse_turn_id(s: String) -> anyhow::Result<TurnId> {
    s.parse::<TurnId>()
        .map_err(|e| anyhow::anyhow!("parse turn id: {e}"))
}

const HEADER: RowDecoder<TurnHeader> = RowDecoder {
    table: "turns",
    key: "id",
    decode: |row| {
        let id: String = row.get("id")?;
        let session_id: String = row.get("session_id")?;
        let parent_turn_id: Option<String> = row.get("parent_turn_id")?;
        let created_at: i64 = row.get("created_at")?;
        let started_at: Option<i64> = row.get("started_at")?;
        let ended_at: Option<i64> = row.get("ended_at")?;
        Ok(TurnHeader {
            origin: row.get("origin")?,
            id: parse_turn_id(id)?,
            session_id: SessionId::from(session_id),
            parent_turn_id: parent_turn_id.map(parse_turn_id).transpose()?,
            kind: row.get("kind")?,
            status_kind: row.get("status_kind")?,
            created_at: turn_time(created_at, row.get("created_subus_ns")?)?,
            started_at: started_at
                .map(|us| turn_time(us, row.get("started_subus_ns")?))
                .transpose()?,
            ended_at: ended_at
                .map(|us| turn_time(us, row.get("ended_subus_ns")?))
                .transpose()?,
        })
    },
};

const TURN: RowDecoder<TurnRow> = RowDecoder {
    table: "turns",
    key: "id",
    decode: |row| {
        let final_result = if row.get_ref("final_result")?.data_type()
            == rusqlite::types::Type::Null
            && row.get_ref("result_payload_hash")?.data_type() == rusqlite::types::Type::Null
        {
            None
        } else {
            Some(super::payload::read_text(row, "final_result")?)
        };
        Ok(TurnRow {
            header: (HEADER.decode)(row)?,
            input: super::payload::read_text(row, "data")?,
            status_detail: row.get("status_detail")?,
            final_result,
            emitted_span_ids: row.get("emitted_span_ids")?,
        })
    },
};

#[async_trait]
impl TurnStore for SqliteTurnStore {
    async fn create(&self, turn: &TurnRow) -> Result<()> {
        let h = turn.header.clone();
        let id = h.id.to_string();
        let input = encode_body(turn.input.clone())?;
        let output = turn.final_result.clone().map(encode_body).transpose()?;
        let status_detail = turn.status_detail.clone();
        let emitted = turn.emitted_span_ids.clone();
        self.pool
            .interact_write("turns.create", move |conn| {
                let tx = conn.transaction()?;
                input.persist(&tx)?;
                if let Some(body) = &output {
                    body.persist(&tx)?;
                }
                tx.execute(
                    r#"INSERT INTO turns
                       (id, session_id, parent_turn_id, origin, kind, status_kind,
                        created_at, started_at, ended_at,
                        created_subus_ns, started_subus_ns, ended_subus_ns,
                        data, data_payload_hash, status_detail,
                        final_result, result_payload_hash, emitted_span_ids)
                       VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                               ?13, ?14, ?15, ?16, ?17, ?18)"#,
                    rusqlite::params![
                        id,
                        h.session_id.as_str(),
                        h.parent_turn_id.map(|p| p.to_string()),
                        h.origin,
                        h.kind,
                        h.status_kind,
                        super::time::to_us(h.created_at),
                        h.started_at.map(super::time::to_us),
                        h.ended_at.map(super::time::to_us),
                        subus_ns(h.created_at),
                        h.started_at.map_or(0, subus_ns),
                        h.ended_at.map_or(0, subus_ns),
                        input.inline,
                        input.hash,
                        status_detail,
                        output.as_ref().map(|o| &o.inline),
                        output.as_ref().and_then(|o| o.hash),
                        emitted,
                    ],
                )
                .map_err(|e| super::unique_conflict(e, &id))?;
                tx.commit()?;
                Ok(())
            })
            .await
    }

    async fn get(&self, turn_id: &TurnId) -> Result<Option<TurnRow>> {
        let id = turn_id.to_string();
        self.pool
            .interact("turns.get", move |conn| {
                TURN.optional(
                    conn.prepare("SELECT * FROM turns_read WHERE id = ?1")?
                        .query(rusqlite::params![id])?,
                )
            })
            .await
    }

    async fn header(&self, turn_id: &TurnId) -> Result<Option<TurnHeader>> {
        let id = turn_id.to_string();
        self.pool
            .interact("turns.header", move |conn| {
                HEADER.optional(
                    conn.prepare(&format!("SELECT {HEADER_COLS} FROM turns WHERE id=?1"))?
                        .query([id])?,
                )
            })
            .await
    }

    async fn active_headers(&self, session_id: &SessionId) -> Result<Vec<TurnHeader>> {
        let session = session_id.as_str().to_owned();
        self.pool
            .interact("turns.active_headers", move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {HEADER_COLS} FROM turns WHERE session_id = ?1 \
                     AND status_kind IN ({NON_TERMINAL_STATUS_SQL}) ORDER BY created_at"
                ))?;
                HEADER.complete(stmt.query([session])?)
            })
            .await
    }

    async fn active_child_ids(&self, parent: &TurnId) -> Result<Vec<TurnId>> {
        let parent = parent.to_string();
        self.pool
            .interact("turns.active_child_ids", move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT id FROM turns WHERE parent_turn_id = ?1 \
                     AND status_kind IN ({NON_TERMINAL_STATUS_SQL}) ORDER BY created_at"
                ))?;
                stmt.query([parent])?
                    .and_then(|row| parse_turn_id(row.get(0)?))
                    .collect()
            })
            .await
    }

    async fn transition(&self, update: TurnUpdate, upgrade: Option<TurnUpgrade>) -> Result<bool> {
        let id = update.id.to_string();
        let output = update.final_result.map(encode_body).transpose()?;
        let upgrade = upgrade
            .map(|mut old| encode_body(std::mem::take(&mut old.input)).map(|input| (old, input)))
            .transpose()?;
        self.pool
            .interact_write("turns.transition", move |conn| {
                let tx = conn.transaction()?;
                if let Some(body) = &output {
                    body.persist(&tx)?;
                }
                let changed = tx.execute(
                    r#"UPDATE turns SET status_kind = ?1, status_detail = ?2,
                                        started_at = ?3, ended_at = ?4,
                                        started_subus_ns = ?5, ended_subus_ns = ?6,
                                        final_result = ?7, result_payload_hash = ?8
                       WHERE id = ?9 AND status_kind = ?10 AND (origin IS NULL) = ?11"#,
                    rusqlite::params![
                        update.status_kind,
                        update.status_detail,
                        update.started_at.map(super::time::to_us),
                        update.ended_at.map(super::time::to_us),
                        update.started_at.map_or(0, subus_ns),
                        update.ended_at.map_or(0, subus_ns),
                        output.as_ref().map(|o| &o.inline),
                        output.as_ref().and_then(|o| o.hash),
                        id,
                        update.expected_status,
                        upgrade.is_some(),
                    ],
                )?;
                if changed == 0 {
                    if !tx
                        .prepare("SELECT 1 FROM turns WHERE id = ?1")?
                        .exists([&id])?
                    {
                        return Err(StorageError::NotFound(id.clone()).into());
                    }
                    return Ok(false);
                }
                if let Some((old, input)) = &upgrade {
                    input.persist(&tx)?;
                    tx.execute(
                        r#"UPDATE turns SET origin = ?1, kind = ?2, created_subus_ns = ?3,
                                            emitted_span_ids = ?4, data = ?5, data_payload_hash = ?6
                           WHERE id = ?7"#,
                        rusqlite::params![
                            old.origin,
                            old.kind,
                            subus_ns(old.created_at),
                            old.emitted_span_ids,
                            input.inline,
                            input.hash,
                            id,
                        ],
                    )?;
                }
                tx.commit()?;
                Ok(true)
            })
            .await
    }

    async fn list_by_session(&self, session_id: &SessionId) -> Result<Vec<TurnRow>> {
        self.collect(
            "turns.list_by_session",
            RowDecoder::list,
            "SELECT * FROM turns_read WHERE session_id = ?1 ORDER BY created_at".to_string(),
            vec![Value::from(session_id.as_str().to_string())],
        )
        .await
    }

    async fn list_active_by_session(&self, session_id: &SessionId) -> Result<Vec<TurnRow>> {
        self.collect(
            "turns.list_active_by_session",
            RowDecoder::complete,
            format!(
                "SELECT * FROM turns_read \
                 WHERE session_id = ?1 AND status_kind IN ({NON_TERMINAL_STATUS_SQL}) \
                 ORDER BY created_at"
            ),
            vec![Value::from(session_id.as_str().to_string())],
        )
        .await
    }

    async fn sessions_with_live_turns(&self) -> Result<Vec<SessionId>> {
        self.pool
            .interact("turns.sessions_with_live_turns", move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT DISTINCT session_id FROM turns \
                     WHERE status_kind IN ({NON_TERMINAL_STATUS_SQL})"
                ))?;
                let rows = stmt
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await
            .map(|rows| rows.into_iter().map(SessionId::from).collect())
    }

    async fn list_by_status_kind(&self, status_kind: &str) -> Result<Vec<TurnRow>> {
        self.collect(
            "turns.list_by_status_kind",
            RowDecoder::list,
            "SELECT * FROM turns_read WHERE status_kind = ?1 ORDER BY created_at".to_string(),
            vec![Value::from(status_kind.to_string())],
        )
        .await
    }

    async fn list_recoverable(&self) -> Result<Vec<TurnRow>> {
        self.collect(
            "turns.list_recoverable",
            RowDecoder::complete,
            format!(
                "SELECT * FROM turns_read \
                 WHERE status_kind IN ({NON_TERMINAL_STATUS_SQL}) ORDER BY created_at"
            ),
            vec![],
        )
        .await
    }

    async fn list_children(&self, parent_turn_id: &TurnId) -> Result<Vec<TurnRow>> {
        self.collect(
            "turns.list_children",
            RowDecoder::list,
            "SELECT * FROM turns_read WHERE parent_turn_id = ?1 ORDER BY created_at".to_string(),
            vec![Value::from(parent_turn_id.to_string())],
        )
        .await
    }

    async fn list_all(&self) -> Result<Vec<TurnRow>> {
        self.collect(
            "turns.list_all",
            RowDecoder::list,
            "SELECT * FROM turns_read".into(),
            vec![],
        )
        .await
    }

    async fn list_page(
        &self,
        status_kind: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<TurnRow>, usize)> {
        let status_kind = status_kind.map(str::to_string);
        let limit = limit as i64;
        let offset = offset as i64;
        self.pool
            .interact("turns.list_page", move |conn| {
                let (filter, params): (&str, Vec<Value>) = match &status_kind {
                    Some(k) => ("WHERE status_kind = ?1", vec![Value::from(k.clone())]),
                    None => ("", vec![]),
                };
                let total: i64 = conn.query_row(
                    &format!("SELECT COUNT(*) FROM turns {filter}"),
                    rusqlite::params_from_iter(params.iter()),
                    |row| row.get(0),
                )?;
                let mut page_params = params;
                page_params.push(Value::from(limit));
                page_params.push(Value::from(offset));
                let (limit_ref, offset_ref) = if status_kind.is_some() {
                    ("?2", "?3")
                } else {
                    ("?1", "?2")
                };
                let mut stmt = conn.prepare(&format!(
                    "SELECT * FROM turns_read {filter} \
                     ORDER BY created_at DESC, id DESC LIMIT {limit_ref} OFFSET {offset_ref}"
                ))?;
                let rows = TURN.complete(stmt.query(rusqlite::params_from_iter(page_params))?)?;
                Ok((rows, total as usize))
            })
            .await
    }

    async fn session_turn_bounds(
        &self,
        session_ids: &[SessionId],
    ) -> Result<Vec<SessionTurnBounds>> {
        if session_ids.is_empty() {
            return Ok(Vec::new());
        }
        let keys: Vec<String> = session_ids.iter().map(|s| s.as_str().to_string()).collect();
        let raw: Vec<(String, i64, Option<i64>, i64, String)> = self
            .pool
            .interact("turns.session_turn_bounds", move |conn| {
                let placeholders = super::in_placeholders(keys.len());
                // `MIN(COALESCE(started_at, created_at))` because a queued turn
                // has no start yet but has already begun costing the user wall
                // clock. `MAX(ended_at)` is only meaningful once nothing is
                // open, which `open_turns` decides — SQLite's MAX skips NULLs,
                // so without that guard a still-running child would report the
                // end of its previous turn as its own.
                let mut stmt = conn.prepare(&format!(
                    "SELECT session_id, \
                            MIN(COALESCE(started_at, created_at)) AS first_at, \
                            MAX(ended_at) AS last_at, \
                            SUM(ended_at IS NULL) AS live_count, \
                            (SELECT t2.status_kind FROM turns t2 \
                              WHERE t2.session_id = turns.session_id \
                              ORDER BY t2.created_at DESC, t2.id DESC LIMIT 1) AS latest_status \
                     FROM turns WHERE session_id IN ({placeholders}) \
                     GROUP BY session_id"
                ))?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(keys.iter()), |row| {
                        Ok((
                            row.get::<_, String>("session_id")?,
                            row.get::<_, i64>("first_at")?,
                            row.get::<_, Option<i64>>("last_at")?,
                            row.get::<_, i64>("live_count")?,
                            row.get::<_, String>("latest_status")?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await?;

        Ok(raw
            .into_iter()
            .filter_map(
                |(session_id, first_us, last_end_us, open_turns, latest_status_kind)| {
                    let live = open_turns > 0;
                    Some(SessionTurnBounds {
                        session_id: SessionId::from(session_id),
                        // An out-of-range stamp drops the row rather than
                        // failing the whole listing: this feeds a display
                        // surface, and one corrupt child must not blank the
                        // parent's list.
                        first_started_at: super::time::from_us(first_us)?,
                        last_ended_at: if live {
                            None
                        } else {
                            last_end_us.and_then(super::time::from_us)
                        },
                        live,
                        latest_status_kind,
                    })
                },
            )
            .collect())
    }

    async fn count_by_status_kind(&self, status_kind: &str) -> Result<usize> {
        let status_kind = status_kind.to_string();
        self.pool
            .interact("turns.count_by_status_kind", move |conn| {
                let n: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM turns WHERE status_kind = ?1",
                    rusqlite::params![status_kind],
                    |row| row.get(0),
                )?;
                Ok(n as usize)
            })
            .await
    }

    async fn session_turn_stats(&self) -> Result<Vec<SessionTurnStats>> {
        self.pool
            .interact("turns.session_turn_stats", move |conn| {
                // The correlated subquery resolves the newest turn's
                // status_kind per group via idx_turns_session
                // (session_id, created_at) — an index seek per session,
                // no data-blob reads.
                let mut stmt = conn.prepare(
                    "SELECT session_id, COUNT(*) AS turn_count, \
                            (SELECT j2.status_kind FROM turns j2 \
                              WHERE j2.session_id = turns.session_id \
                              ORDER BY j2.created_at DESC, j2.id DESC LIMIT 1) AS latest_status \
                     FROM turns GROUP BY session_id",
                )?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>("session_id")?,
                            row.get::<_, i64>("turn_count")?,
                            row.get::<_, String>("latest_status")?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows
                    .into_iter()
                    .map(
                        |(session_id, turn_count, latest_status_kind)| SessionTurnStats {
                            session_id: SessionId::from(session_id),
                            turn_count: turn_count as usize,
                            latest_status_kind,
                        },
                    )
                    .collect())
            })
            .await
    }
}

impl SqliteTurnStore {
    async fn collect(
        &self,
        op: &'static str,
        read: fn(&RowDecoder<TurnRow>, rusqlite::Rows<'_>) -> anyhow::Result<Vec<TurnRow>>,
        sql: String,
        params: Vec<Value>,
    ) -> Result<Vec<TurnRow>> {
        self.pool
            .interact(op, move |conn| {
                let mut stmt = conn.prepare(&sql)?;
                read(&TURN, stmt.query(rusqlite::params_from_iter(params))?)
            })
            .await
    }
}

#[cfg(test)]
#[allow(unused_must_use)] // tests build state machines via direct calls; the TurnTransition audit record isn't the assertion target
mod tests {

    /// The SQL const and the enum are one fact in two places; the queries
    /// that filter on it decide what gets recovered at boot and what the
    /// dream pass leaves alone, so a drift here is silent and expensive.
    #[test]
    fn non_terminal_status_sql_matches_the_enum() {
        use baybo_turn::TurnStatusKind::*;
        let expected: Vec<String> = [Pending, InProgress, Stuck, Cancelled, Failed, Completed]
            .into_iter()
            .filter(|k| k.needs_recovery())
            .map(|k| format!("'{}'", k.as_snake_case()))
            .collect();
        assert_eq!(NON_TERMINAL_STATUS_SQL, expected.join(", "));
    }
    use super::*;
    use baybo_model::{ContentBlock, TriggerKind};
    use baybo_turn::{Turn, TurnInput, TurnStatus};

    fn update(turn: &Turn, expected: &str) -> TurnUpdate {
        let row = turn.to_row().unwrap();
        TurnUpdate {
            id: turn.id,
            expected_status: expected.to_string(),
            status_kind: row.header.status_kind,
            status_detail: row.status_detail,
            started_at: turn.started_at,
            ended_at: turn.ended_at,
            final_result: row.final_result,
        }
    }

    fn test_turn() -> Turn {
        Turn::new(
            SessionId::from("sess-1"),
            TriggerKind::User,
            TurnInput::UserChat {
                content: vec![ContentBlock::Text("hi".into())],
            },
            None,
        )
    }

    async fn create(store: &SqliteTurnStore, turn: &Turn) {
        store.create(&turn.to_row().unwrap()).await.unwrap();
    }

    /// The subagent list surface polls this while its sheet is open, for up to
    /// a hundred children at once — hence one grouped query rather than a
    /// per-child read. The load-bearing rule is that an OPEN turn erases the
    /// session's end: a `MAX(ended_at)` that skipped NULLs would report the
    /// previous turn's end as the current one's, and a running child's clock
    /// would appear to have stopped.
    #[tokio::test]
    async fn session_turn_bounds_groups_liveness_and_wall_clock() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteTurnStore::new(pool);

        // A settled child: one completed turn.
        let mut done = test_turn();
        done.session_id = SessionId::from("child-done");
        done.start().unwrap();
        done.complete(baybo_turn::TurnOutput::Message {
            content: vec![ContentBlock::Text("ok".into())],
            ordinal: None,
        })
        .unwrap();
        create(&store, &done).await;

        // A running child: one completed turn AND one still open.
        let mut first = test_turn();
        first.session_id = SessionId::from("child-live");
        first.start().unwrap();
        first
            .complete(baybo_turn::TurnOutput::Message {
                content: vec![ContentBlock::Text("ok".into())],
                ordinal: None,
            })
            .unwrap();
        create(&store, &first).await;
        let mut open = test_turn();
        open.session_id = SessionId::from("child-live");
        open.start().unwrap();
        create(&store, &open).await;

        // A child whose actor never opened a turn is simply absent.
        let bounds = store
            .session_turn_bounds(&[
                SessionId::from("child-done"),
                SessionId::from("child-live"),
                SessionId::from("child-unstarted"),
            ])
            .await
            .unwrap();
        assert_eq!(bounds.len(), 2, "no rows ⇒ no entry: {bounds:?}");

        let by_id: std::collections::HashMap<String, &SessionTurnBounds> = bounds
            .iter()
            .map(|b| (b.session_id.as_str().to_string(), b))
            .collect();

        let settled = by_id["child-done"];
        assert!(!settled.live);
        assert!(
            settled.last_ended_at.is_some(),
            "a settled child has an end"
        );
        assert_eq!(settled.latest_status_kind, "completed");

        let running = by_id["child-live"];
        assert!(running.live, "one open turn keeps the session live");
        assert!(
            running.last_ended_at.is_none(),
            "an open turn erases the session's end: {running:?}"
        );
        // Compared at STORAGE precision: the column is microseconds, while
        // `Utc::now()` carries nanoseconds on Linux (and not on macOS), so a
        // bare equality against the in-memory value passes on a Mac and fails
        // in CI. Round-tripping the expectation states what is actually being
        // asserted — that MIN picked the earliest turn — instead of asserting
        // the clock's resolution.
        let earliest =
            crate::sqlite::time::from_us(crate::sqlite::time::to_us(first.started_at.unwrap()))
                .expect("in range");
        assert_eq!(
            running.first_started_at, earliest,
            "the clock runs from the EARLIEST turn, not the open one: {running:?}"
        );

        // Unknown ids and an empty request are both empty answers, not errors.
        assert!(store.session_turn_bounds(&[]).await.unwrap().is_empty());
        assert!(
            store
                .session_turn_bounds(&[SessionId::from("nobody")])
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn concurrent_delivery_and_terminal_race_publish_only_committed_edges() {
        use baybo_turn::{CancelReason, TurnLifecycle, TurnOutput, TurnPhase, TurnSpec, TurnStart};
        use tokio_util::sync::CancellationToken;

        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let lifecycle = TurnLifecycle::new(std::sync::Arc::new(SqliteTurnStore::new(pool)));
        let mut events = lifecycle.subscribe_lifecycle_events();
        let turn = test_turn();
        let id = turn.id;
        let spec = TurnSpec {
            session_id: turn.session_id,
            origin: turn.origin,
            input: turn.input,
            parent_turn_id: turn.parent_turn_id,
        };
        let first = CancellationToken::new();
        let second = CancellationToken::new();
        let (a, b) = tokio::join!(
            lifecycle.begin_turn(id, spec.clone(), &first),
            lifecycle.begin_turn(id, spec.clone(), &second)
        );
        let _guard = match (a.unwrap(), b.unwrap()) {
            (TurnStart::Started(guard), TurnStart::Active(_))
            | (TurnStart::Active(_), TurnStart::Started(guard)) => guard,
            _ => panic!("expected exactly one insert winner"),
        };
        assert_eq!(events.try_recv().unwrap().phase, TurnPhase::Started);
        let started = lifecycle.get(&id).await.unwrap().unwrap().started_at;
        let output = TurnOutput::Message {
            content: vec![ContentBlock::Text("answer".repeat(2000))],
            ordinal: Some(17),
        };
        let (complete, fail, cancel) = tokio::join!(
            lifecycle.complete(&id, output),
            lifecycle.fail(&id, "failed"),
            lifecycle.cancel(&id, CancelReason::UserStopped, vec![]),
        );
        cancel.unwrap();
        let winner = lifecycle.get(&id).await.unwrap().unwrap();
        assert_eq!(winner.started_at, started);
        assert!(winner.ended_at.is_some());
        let phase = events.try_recv().unwrap().phase;
        assert_eq!(phase.terminal_status(), Some(winner.status.kind()));
        assert_eq!(
            complete.is_ok(),
            matches!(winner.status, TurnStatus::Completed)
        );
        assert_eq!(
            fail.is_ok(),
            matches!(winner.status, TurnStatus::Failed { .. })
        );
        if complete.is_ok() {
            assert_eq!(
                phase,
                TurnPhase::Completed {
                    reply_ordinal: Some(17)
                }
            );
            assert!(matches!(
                winner.final_result,
                Some(TurnOutput::Message {
                    ordinal: Some(17),
                    ..
                })
            ));
        } else {
            assert!(winner.final_result.is_none());
        }
        assert!(
            !lifecycle
                .cancel_at(&id, CancelReason::SystemCrash, vec![], winner.created_at)
                .await
                .unwrap()
        );
        assert!(
            matches!(lifecycle.begin_turn(id, spec, &first).await.unwrap(), TurnStart::Terminal(stored) if stored.ended_at == winner.ended_at)
        );
        assert!(events.is_empty());
    }

    async fn load(store: &SqliteTurnStore, id: &TurnId) -> Option<Turn> {
        store
            .get(id)
            .await
            .unwrap()
            .map(|r| Turn::from_row(r).unwrap())
    }

    #[tokio::test]
    async fn create_and_get() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteTurnStore::new(pool);
        let j = test_turn();
        create(&store, &j).await;
        assert_eq!(load(&store, &j.id).await.unwrap().id, j.id);
    }

    #[tokio::test]
    async fn legacy_turn_upgrades_only_on_successful_save() {
        let tmpdir = tempfile::tempdir().unwrap();
        let path = tmpdir.path().join("legacy.db");
        let mut turn = test_turn();
        turn.created_at = DateTime::from_timestamp(1_700_000_000, 123_456_789).unwrap();
        let snapshot = serde_json::to_string(&turn).unwrap();
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                r#"CREATE TABLE turns (
                    id TEXT PRIMARY KEY, session_id TEXT NOT NULL, parent_turn_id TEXT,
                    kind TEXT NOT NULL, status_kind TEXT NOT NULL, created_at INTEGER NOT NULL,
                    started_at INTEGER, ended_at INTEGER, data TEXT NOT NULL, data_payload_hash BLOB
                );
                CREATE VIEW turns_read AS
                SELECT id, session_id, parent_turn_id, kind, status_kind, created_at,
                       started_at, ended_at, data, data_payload_hash FROM turns;"#,
            )
            .unwrap();
            conn.execute(
                "INSERT INTO turns (id, session_id, kind, status_kind, created_at, data) \
                 VALUES (?1, ?2, 'user', 'pending', ?3, ?4)",
                rusqlite::params![
                    turn.id.to_string(),
                    turn.session_id.as_str(),
                    turn.created_at.timestamp_micros(),
                    snapshot
                ],
            )
            .unwrap();
        }
        let store = SqliteTurnStore::new(SqlitePool::open(&path).await.unwrap());
        let lc = baybo_turn::TurnLifecycle::new(std::sync::Arc::new(SqliteTurnStore::new(
            store.pool.clone(),
        )));
        assert_eq!(
            lc.active_turn_started_at(&turn.session_id).await.unwrap(),
            Some(turn.created_at)
        );
        let mut started = turn.clone();
        started.start().unwrap();
        assert!(
            !store
                .transition(update(&started, "pending"), None)
                .await
                .unwrap()
        );
        let fields = turn.to_row().unwrap();
        let upgrade = TurnUpgrade {
            origin: fields.header.origin.unwrap(),
            kind: fields.header.kind,
            input: fields.input,
            created_at: turn.created_at,
            emitted_span_ids: fields.emitted_span_ids,
        };
        assert!(
            !store
                .transition(update(&started, "stuck"), Some(upgrade))
                .await
                .unwrap()
        );
        assert_eq!(store.get(&turn.id).await.unwrap().unwrap().input, snapshot);
        lc.start(&turn.id).await.unwrap();
        let started_at = lc.active_turn_started_at(&turn.session_id).await.unwrap();
        drop(lc);
        drop(store);
        let store = SqliteTurnStore::new(SqlitePool::open(&path).await.unwrap());
        let saved = store.get(&turn.id).await.unwrap().unwrap();
        assert_eq!(saved.input, turn.to_row().unwrap().input);
        assert_eq!(saved.header.origin.as_deref(), Some("user"));
        let back = Turn::from_row(saved).unwrap();
        assert_eq!(back.created_at, turn.created_at);
        assert_eq!(back.started_at, started_at);
        assert_eq!(back.input, turn.input);
    }

    #[tokio::test]
    async fn lifecycle_and_activity_leave_compressed_inputs_untouched() {
        use baybo_turn::{CancelReason, TurnIdle, TurnLifecycle, TurnOutput};
        let dir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(dir.path().join("turns.db")).await.unwrap();
        let store = std::sync::Arc::new(SqliteTurnStore::new(pool.clone()));
        let lc = TurnLifecycle::new(store.clone());
        let mut parent = test_turn();
        parent.input = TurnInput::UserChat {
            content: vec![ContentBlock::Text("compress me ".repeat(2000))],
        };
        let mut child = parent.clone();
        child.id = TurnId::new();
        child.session_id = SessionId::from("child");
        child.parent_turn_id = Some(parent.id);
        create(&store, &parent).await;
        create(&store, &child).await;

        // A full read now fails, and any UPDATE mentioning input columns aborts.
        pool.interact_write("test.block_turn_input", |conn| {
            assert_eq!(
                conn.execute("UPDATE content_payloads SET data = x'00'", [])?,
                1
            );
            conn.execute_batch(
                r#"CREATE TRIGGER forbid_input_update
                   BEFORE UPDATE OF data, data_payload_hash, kind, origin, emitted_span_ids ON turns
                   BEGIN SELECT RAISE(ABORT, 'unexpected input update'); END;"#,
            )?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(lc.get(&parent.id).await.is_err());
        assert_eq!(
            lc.active_turn_started_at(&parent.session_id).await.unwrap(),
            Some(parent.created_at)
        );
        assert_eq!(
            lc.active_chat_turn_ids(&parent.session_id).await.unwrap(),
            [parent.id]
        );
        assert_eq!(lc.active_child_ids(&parent.id).await.unwrap(), [child.id]);
        lc.start(&parent.id).await.unwrap();
        let started = lc.active_turn_started_at(&parent.session_id).await.unwrap();
        lc.stuck(&parent.id, "timeout").await.unwrap();
        lc.recover(&parent.id, "resumed").await.unwrap();
        assert_eq!(
            lc.active_turn_started_at(&parent.session_id).await.unwrap(),
            started
        );
        lc.cancel(&child.id, CancelReason::UserStopped, vec![])
            .await
            .unwrap();
        assert!(lc.active_child_ids(&parent.id).await.unwrap().is_empty());
        lc.complete(
            &parent.id,
            TurnOutput::Structured {
                value: serde_json::json!(true),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            lc.wait_until_idle(&parent.id, std::time::Duration::from_secs(1))
                .await
                .unwrap(),
            TurnIdle::Exited
        );
        assert!(
            lc.active_chat_turn_ids(&parent.session_id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn compact_snapshot_preserves_its_input_and_span_index_on_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(dir.path().join("turns.db")).await.unwrap();
        let store = std::sync::Arc::new(SqliteTurnStore::new(pool));
        let lc = baybo_turn::TurnLifecycle::new(store.clone());
        let mut turn = test_turn();
        turn.start().unwrap();
        turn.stuck("waiting").unwrap();
        let span = baybo_model::SpanId::new();
        let mut old = turn.to_row().unwrap();
        old.header.origin = None;
        old.status_detail = None;
        old.input = serde_json::json!({
            "origin": "cron",
            "input": {"content": [{"Text": "hi"}]},
            "status": {"reason": "waiting"},
            "emitted_span_ids": [span],
        })
        .to_string();
        store.create(&old).await.unwrap();
        let before = lc.get(&turn.id).await.unwrap().unwrap();
        assert_eq!(before.status, turn.status);
        lc.recover(&turn.id, "resume").await.unwrap();
        let row = store.get(&turn.id).await.unwrap().unwrap();
        assert_eq!(row.header.origin.as_deref(), Some("cron"));
        assert!(row.status_detail.is_none());
        let after = Turn::from_row(row).unwrap();
        assert_eq!(after.started_at, before.started_at);
        assert_eq!(after.status, TurnStatus::InProgress);
        assert_eq!(after.input, turn.input);
        assert_eq!(after.emitted_span_ids, [span]);
    }

    #[tokio::test]
    async fn distinct_turns_share_identical_compressed_payloads() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteTurnStore::new(pool.clone());
        let mut first = test_turn();
        first.input = TurnInput::UserChat {
            content: vec![ContentBlock::Text("same content ".repeat(2000))],
        };
        let mut second = first.clone();
        second.id = TurnId::new();
        second.session_id = SessionId::from("another");
        second.created_at += TimeDelta::nanoseconds(1234);
        second.start().unwrap();
        create(&store, &first).await;
        create(&store, &second).await;
        let refs: Vec<i64> = pool
            .interact("test.shared_turn_payload", |conn| {
                Ok(conn
                    .prepare("SELECT ref_count FROM content_payloads")?
                    .query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?)
            })
            .await
            .unwrap();
        assert_eq!(refs, [2]);
        let mut loaded = load(&store, &second.id).await.unwrap();
        assert_eq!(loaded.status, TurnStatus::InProgress);
        assert_eq!(loaded.created_at, second.created_at);
        loaded.fail("failed").unwrap();
        assert!(
            store
                .transition(update(&loaded, "in_progress"), None)
                .await
                .unwrap()
        );
        let saved = load(&store, &second.id).await.unwrap();
        assert_eq!(saved.ended_at, loaded.ended_at);
        assert_eq!(saved.status, loaded.status);
        let original = load(&store, &first.id).await.unwrap();
        assert_eq!(original.status, TurnStatus::Pending);
        assert_eq!(original.input, first.input);
    }

    #[tokio::test]
    async fn large_turn_data_is_compressed_on_create_and_save() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteTurnStore::new(pool.clone());
        let mut turn = test_turn();
        turn.input = TurnInput::UserChat {
            content: vec![ContentBlock::Text("first body ".repeat(2_000))],
        };
        let mut legacy = turn.to_row().unwrap();
        legacy.input = serde_json::to_string(&turn).unwrap();
        legacy.header.origin = None;
        store.create(&legacy).await.unwrap();
        let lc =
            baybo_turn::TurnLifecycle::new(std::sync::Arc::new(SqliteTurnStore::new(pool.clone())));
        lc.start(&turn.id).await.unwrap();
        let mut upgraded = lc.get(&turn.id).await.unwrap().unwrap();
        assert_eq!(upgraded.input, turn.input);
        upgraded
            .complete(baybo_turn::TurnOutput::Message {
                content: vec![ContentBlock::Text("reply ".repeat(2000))],
                ordinal: Some(9),
            })
            .unwrap();
        assert!(
            !store
                .transition(update(&upgraded, "pending"), None)
                .await
                .unwrap()
        );
        assert!(matches!(
            store.create(&upgraded.to_row().unwrap()).await,
            Err(StorageError::Conflict(_))
        ));
        let loaded = store.get(&turn.id).await.unwrap().unwrap();
        assert_eq!(loaded.input, turn.to_row().unwrap().input);
        assert!(loaded.final_result.is_none());
        let (backed, payloads, references): (bool, i64, i64) = pool
            .interact("test.read_turn_payload", {
                let id = turn.id.to_string();
                move |conn| {
                    Ok(conn.query_row(
                        "SELECT data_payload_hash IS NOT NULL, \
                                (SELECT COUNT(*) FROM content_payloads), \
                                (SELECT COALESCE(SUM(ref_count), 0) FROM content_payloads) \
                           FROM turns WHERE id = ?1",
                        [id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )?)
                }
            })
            .await
            .unwrap();
        assert!(backed);
        assert_eq!((payloads, references), (1, 1));
        lc.complete(&turn.id, upgraded.final_result.unwrap())
            .await
            .unwrap();
        let back = lc.get(&turn.id).await.unwrap().unwrap();
        assert_eq!(back.input, turn.input);
        assert!(matches!(
            back.final_result,
            Some(baybo_turn::TurnOutput::Message {
                ordinal: Some(9),
                ..
            })
        ));
        let counts: (i64, i64, i64) = pool
            .interact("test.split_turn", |conn| {
                Ok(conn.query_row(
                    "SELECT length(data_payload_hash),length(result_payload_hash),
                 (SELECT SUM(ref_count) FROM content_payloads) FROM turns",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?)
            })
            .await
            .unwrap();
        assert_eq!(counts, (32, 32, 2));
    }

    #[tokio::test]
    async fn save_updates_status() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteTurnStore::new(pool);
        let mut j = test_turn();
        create(&store, &j).await;
        j.start().unwrap();
        assert!(store.transition(update(&j, "pending"), None).await.unwrap());
        let loaded = load(&store, &j.id).await.unwrap();
        assert!(matches!(loaded.status, TurnStatus::InProgress));
        assert!(loaded.started_at.is_some());
    }

    #[tokio::test]
    async fn save_nonexistent_returns_not_found() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteTurnStore::new(pool);
        let j = test_turn();
        let err = store
            .transition(update(&j, "pending"), None)
            .await
            .unwrap_err();
        assert!(matches!(err, StorageError::NotFound(_)));
    }

    #[tokio::test]
    async fn list_by_session_filters() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteTurnStore::new(pool);
        create(&store, &test_turn()).await;
        create(&store, &test_turn()).await;
        let turns = store
            .list_by_session(&SessionId::from("sess-1"))
            .await
            .unwrap();
        assert_eq!(turns.len(), 2);
    }

    #[tokio::test]
    async fn list_recoverable_includes_pending_in_progress_stuck() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteTurnStore::new(pool);
        create(&store, &test_turn()).await;

        let mut in_progress = test_turn();
        in_progress.start().unwrap();
        create(&store, &in_progress).await;

        let mut stuck = test_turn();
        stuck.start().unwrap();
        stuck.stuck("hung").unwrap();
        create(&store, &stuck).await;

        let mut completed = test_turn();
        completed.start().unwrap();
        completed
            .complete(baybo_turn::TurnOutput::Message {
                content: vec![ContentBlock::Text("ok".into())],
                ordinal: None,
            })
            .unwrap();
        create(&store, &completed).await;

        let recoverable = store.list_recoverable().await.unwrap();
        assert_eq!(recoverable.len(), 3);
        for r in &recoverable {
            assert_ne!(r.header.status_kind, "completed");
        }
    }

    #[tokio::test]
    async fn list_active_by_session_scopes_and_filters_status() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteTurnStore::new(pool);
        let sess_a = SessionId::from("sess-a");
        let sess_b = SessionId::from("sess-b");
        let mk = |s: &SessionId| {
            Turn::new(
                s.clone(),
                TriggerKind::User,
                TurnInput::UserChat {
                    content: vec![ContentBlock::Text("hi".into())],
                },
                None,
            )
        };

        // sess-a: pending + in_progress (both active) + completed (terminal).
        create(&store, &mk(&sess_a)).await;
        let mut a_running = mk(&sess_a);
        a_running.start().unwrap();
        create(&store, &a_running).await;
        let mut a_done = mk(&sess_a);
        a_done.start().unwrap();
        a_done
            .complete(baybo_turn::TurnOutput::Message {
                content: vec![ContentBlock::Text("ok".into())],
                ordinal: None,
            })
            .unwrap();
        create(&store, &a_done).await;
        // sess-b's in-flight turn must NOT leak into sess-a's results.
        let mut b_running = mk(&sess_b);
        b_running.start().unwrap();
        create(&store, &b_running).await;

        let active = store.list_active_by_session(&sess_a).await.unwrap();
        assert_eq!(active.len(), 2, "only sess-a's non-terminal turns");
        for j in &active {
            assert_eq!(j.header.session_id, sess_a);
            assert_ne!(j.header.status_kind, "completed");
        }
    }

    #[tokio::test]
    async fn session_turn_stats_groups_and_picks_latest_status() {
        use std::collections::HashMap;

        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteTurnStore::new(pool);
        let sess_a = SessionId::from("sess-a");
        let sess_b = SessionId::from("sess-b");
        let base = chrono::Utc::now();
        let mk = |s: &SessionId| {
            Turn::new(
                s.clone(),
                TriggerKind::User,
                TurnInput::UserChat {
                    content: vec![ContentBlock::Text("hi".into())],
                },
                None,
            )
        };

        // sess-a: completed turn (older) + pending turn (newest) — the
        // stats must report the newest turn's status, not any other.
        let mut a_done = mk(&sess_a);
        a_done.created_at = base;
        a_done.start().unwrap();
        a_done
            .complete(baybo_turn::TurnOutput::Message {
                content: vec![ContentBlock::Text("ok".into())],
                ordinal: None,
            })
            .unwrap();
        create(&store, &a_done).await;
        let mut a_pending = mk(&sess_a);
        a_pending.created_at = base + chrono::Duration::seconds(1);
        create(&store, &a_pending).await;

        let mut b_running = mk(&sess_b);
        b_running.created_at = base;
        b_running.start().unwrap();
        create(&store, &b_running).await;

        let stats: HashMap<_, _> = store
            .session_turn_stats()
            .await
            .unwrap()
            .into_iter()
            .map(|s| (s.session_id.clone(), s))
            .collect();
        assert_eq!(stats.len(), 2);
        assert_eq!(stats[&sess_a].turn_count, 2);
        assert_eq!(stats[&sess_a].latest_status_kind, "pending");
        assert_eq!(stats[&sess_b].turn_count, 1);
        assert_eq!(stats[&sess_b].latest_status_kind, "in_progress");
    }
}
