//! Split full Turn snapshots once, before the connection pool opens.
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Map, Value};

use super::{
    payload,
    time::to_us,
    turn::{encode_body, subus_ns},
};

// Freeze the old envelope here. Variant fields and output belong to the
// Turn domain and pass through without requiring a runtime dependency on it.
#[derive(Deserialize)]
struct Snapshot {
    id: String,
    session_id: String,
    parent_turn_id: Option<String>,
    origin: Option<String>,
    input: Input,
    status: Status,
    created_at: DateTime<Utc>,
    started_at: Option<DateTime<Utc>>,
    ended_at: Option<DateTime<Utc>>,
    final_result: Option<Value>,
    #[serde(default)]
    emitted_span_ids: Vec<baybo_model::SpanId>,
}

#[derive(Deserialize)]
struct Input {
    kind: String,
    #[serde(flatten)]
    fields: Map<String, Value>,
}

#[derive(Deserialize)]
struct Status {
    status: String,
    #[serde(flatten)]
    fields: Map<String, Value>,
}

fn needs_migration(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        r#"SELECT "notnull" = 0 FROM pragma_table_xinfo('turns') WHERE name = 'origin'"#,
        [],
        |row| row.get(0),
    )?)
}

pub(super) fn migrate(conn: &mut Connection) -> Result<()> {
    if !needs_migration(conn)? {
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !needs_migration(&tx)? {
        return Ok(());
    }
    split_snapshots(&tx)?;
    // This constraint also prevents old writers from inserting full snapshots.
    tx.execute("ALTER TABLE turns ALTER COLUMN origin SET NOT NULL", [])?;
    tx.commit()?;
    Ok(())
}

fn split_snapshots(conn: &Connection) -> Result<()> {
    let mut read = conn.prepare(
        "SELECT id, data FROM turns_read WHERE origin IS NULL AND id > ?1 ORDER BY id LIMIT 1",
    )?;
    let mut write = conn.prepare(
        r#"UPDATE turns SET origin = ?1, kind = ?2, data = ?3, data_payload_hash = ?4,
                  status_detail = ?5, final_result = ?6, result_payload_hash = ?7,
                  emitted_span_ids = ?8, created_at = ?9, started_at = ?10, ended_at = ?11,
                  created_subus_ns = ?12, started_subus_ns = ?13, ended_subus_ns = ?14
            WHERE id = ?15 AND session_id = ?16 AND parent_turn_id IS ?17
              AND status_kind = ?18 AND origin IS NULL"#,
    )?;
    let mut last = String::new();
    while let Some((id, json)) = read
        .query_row([&last], |row| {
            Ok((row.get::<_, String>(0)?, payload::read_text(row, "data")?))
        })
        .optional()?
    {
        let old: Snapshot = serde_json::from_str(&json)
            .map_err(|_| anyhow::anyhow!("invalid legacy Turn snapshot {id}"))?;
        ensure!(old.id == id, "inconsistent legacy Turn ID {id}");
        let input = encode_body(serde_json::to_string(&old.input.fields)?)?;
        let result = old
            .final_result
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?
            .map(encode_body)
            .transpose()?;
        input.persist(conn)?;
        if let Some(output) = &result {
            output.persist(conn)?;
        }
        let changed = write
            .execute(params![
                old.origin.as_deref().unwrap_or("user"),
                old.input.kind,
                input.inline,
                input.hash,
                (!old.status.fields.is_empty())
                    .then(|| serde_json::to_string(&old.status.fields))
                    .transpose()?,
                result.as_ref().map(|v| &v.inline),
                result.as_ref().and_then(|v| v.hash),
                (!old.emitted_span_ids.is_empty())
                    .then(|| serde_json::to_string(&old.emitted_span_ids))
                    .transpose()?,
                to_us(old.created_at),
                old.started_at.map(to_us),
                old.ended_at.map(to_us),
                subus_ns(old.created_at),
                old.started_at.map_or(0, subus_ns),
                old.ended_at.map_or(0, subus_ns),
                id,
                old.session_id,
                old.parent_turn_id,
                old.status.status,
            ])
            .with_context(|| format!("splitting Turn {id}"))?;
        ensure!(changed == 1, "inconsistent legacy Turn row {id}");
        last = id;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqlite::{SqlitePool, SqliteTurnStore, init_db};
    use baybo_model::{ContentBlock, SessionId, SpanId, TriggerKind, TurnId};
    use baybo_turn::{CancelReason, Turn, TurnInput, TurnOutput, TurnStore};

    fn turn(text: &str) -> Turn {
        let mut turn = Turn::new(
            SessionId::from("s"),
            TriggerKind::User,
            TurnInput::UserChat {
                content: vec![ContentBlock::Text(text.to_string())],
            },
            None,
        );
        turn.created_at = DateTime::from_timestamp(1_700_000_000, 123_456_789).unwrap();
        turn.emitted_span_ids.push(SpanId::new());
        turn
    }

    #[tokio::test]
    async fn opens_original_schema_and_converts_pending_and_terminal_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.db");
        let pending = turn("hello");
        let mut cancelled = turn("stop");
        cancelled.parent_turn_id = Some(pending.id);
        cancelled.origin = TriggerKind::Cron;
        let _ = cancelled.start().unwrap();
        let _ = cancelled
            .cancel(CancelReason::UserStopped, vec![SpanId::new()])
            .unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE turns (
                    id TEXT PRIMARY KEY, session_id TEXT NOT NULL, parent_turn_id TEXT,
                    kind TEXT NOT NULL, status_kind TEXT NOT NULL, created_at INTEGER NOT NULL,
                    started_at INTEGER, ended_at INTEGER, data TEXT NOT NULL, data_payload_hash BLOB
                );
                CREATE VIEW turns_read AS SELECT id, session_id, parent_turn_id, kind,
                    status_kind, created_at, started_at, ended_at, data, data_payload_hash FROM turns;",
            ).unwrap();
            for t in [&pending, &cancelled] {
                let mut snapshot = serde_json::to_value(t).unwrap();
                if t.id == pending.id {
                    snapshot.as_object_mut().unwrap().remove("origin");
                }
                conn.execute(
                    "INSERT INTO turns(id,session_id,parent_turn_id,kind,status_kind,created_at,data)
                     VALUES (?1,'s',?2,'user',?3,?4,?5)",
                    params![t.id.to_string(), t.parent_turn_id.map(|id| id.to_string()),
                        t.status.kind().as_snake_case(), to_us(t.created_at), snapshot.to_string()],
                ).unwrap();
            }
        }
        for _ in 0..2 {
            let pool = SqlitePool::open(&path).await.unwrap();
            let store = SqliteTurnStore::new(pool);
            for t in [&pending, &cancelled] {
                let row = store.get(&t.id).await.unwrap().unwrap();
                let restored = Turn::from_row(row).unwrap();
                assert_eq!(
                    serde_json::to_value(restored).unwrap(),
                    serde_json::to_value(t).unwrap()
                );
            }
        }
        let conn = Connection::open(&path).unwrap();
        assert!(!needs_migration(&conn).unwrap());
        assert!(
            conn.execute(
                "INSERT INTO turns(id,session_id,kind,status_kind,created_at,data)
             VALUES ('old','s','user_chat','pending',1,'{}')",
                []
            )
            .is_err()
        );
    }

    #[test]
    fn failed_conversion_rolls_back_payloads_and_can_retry() {
        let mut conn = Connection::open_in_memory().unwrap();
        init_db(&mut conn).unwrap();
        conn.execute("ALTER TABLE turns ALTER COLUMN origin DROP NOT NULL", [])
            .unwrap();
        let mut a = turn(&"shared input ".repeat(500));
        let _ = a.start().unwrap();
        let _ = a
            .complete(TurnOutput::Message {
                content: vec![ContentBlock::Text("shared result ".repeat(500))],
                ordinal: Some(7),
            })
            .unwrap();
        let mut b = a.clone();
        b.id = TurnId::new();
        let mut turns = [a, b];
        turns.sort_by_key(|t| t.id.to_string());
        for t in &turns {
            let body = encode_body(serde_json::to_string(t).unwrap()).unwrap();
            body.persist(&conn).unwrap();
            conn.execute(
                "INSERT INTO turns(id,session_id,kind,status_kind,created_at,data,data_payload_hash)
                 VALUES (?1,'s','user_chat','completed',1,?2,?3)",
                params![t.id.to_string(), body.inline, body.hash.unwrap()],
            ).unwrap();
        }
        let payloads = |c: &Connection| {
            c.prepare("SELECT hex(hash),ref_count FROM content_payloads ORDER BY hash")
                .unwrap()
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        let before = payloads(&conn);
        let last = turns[1].id.to_string();
        conn.execute(
            "UPDATE turns SET status_kind='pending' WHERE id=?1",
            [&last],
        )
        .unwrap();
        assert!(migrate(&mut conn).is_err());
        assert!(needs_migration(&conn).unwrap());
        assert_eq!(payloads(&conn), before);
        assert_eq!(
            conn.query_row("SELECT count(*) FROM turns WHERE origin IS NULL", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
        conn.execute(
            "UPDATE turns SET status_kind='completed' WHERE id=?1",
            [&last],
        )
        .unwrap();
        migrate(&mut conn).unwrap();
        let after = payloads(&conn);
        assert_eq!(after.len(), 2);
        assert!(after.iter().all(|(_, count)| *count == 2));
        assert!(
            after
                .iter()
                .all(|(hash, _)| before.iter().all(|(old, _)| old != hash))
        );
        for t in &turns {
            let (input, output) = conn
                .query_row(
                    "SELECT data,final_result FROM turns_read WHERE id=?1",
                    [t.id.to_string()],
                    |r| {
                        Ok((
                            payload::read_text(r, "data")?,
                            payload::read_text(r, "final_result")?,
                        ))
                    },
                )
                .unwrap();
            assert_eq!(input, t.to_row().unwrap().input);
            assert_eq!(
                serde_json::from_str::<Value>(&output).unwrap(),
                serde_json::to_value(&t.final_result).unwrap()
            );
        }
        let changes = conn.total_changes();
        migrate(&mut conn).unwrap();
        assert_eq!(conn.total_changes(), changes);
    }
}
