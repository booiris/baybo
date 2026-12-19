use std::io::Cursor;

use rusqlite::OptionalExtension;
use rusqlite::types::{FromSqlError, ValueRef};
use sha2::{Digest, Sha256};

/// Small JSON rows are cheaper to leave in place: a second b-tree lookup and
/// a zstd frame cost more than they save. The rows driving database growth are
/// well above this boundary (tool results and trace payloads are commonly
/// several KiB to hundreds of KiB).
const MIN_PAYLOAD_BYTES: usize = 1024;

const ZSTD_LEVEL: i32 = 3;
pub(super) const PAYLOAD_HASH_LEN: usize = 32;
pub(super) type PayloadHash = [u8; PAYLOAD_HASH_LEN];

const LEGACY_PAYLOAD_PREFIX: &str = "sha256:";
const LEGACY_PAYLOAD_TEXT_LEN: usize = LEGACY_PAYLOAD_PREFIX.len() + PAYLOAD_HASH_LEN * 2;
const LEGACY_HEX_OFFSET_1BASED: usize = LEGACY_PAYLOAD_PREFIX.len() + 1;

// Trigger suffixes keep existing names stable when a table gains another payload.
const OWNER_REFERENCES: &[(&str, &str, &str)] = &[
    ("session_messages", "content_payload_hash", ""),
    ("turns", "data_payload_hash", ""),
    ("turns", "result_payload_hash", "_result"),
    ("steps", "data_payload_hash", ""),
    ("spans", "data_payload_hash", ""),
    ("span_events", "data_payload_hash", ""),
    ("llm_tool_sets", "data_payload_hash", ""),
];

const READ_VIEWS: &[&str] = &[
    "session_messages_read",
    "turns_read",
    "steps_read",
    "spans_read",
    "span_events_read",
    "llm_tool_sets_read",
];

/// A text value prepared for an owning row plus the shared payload table.
/// `payload` is present only when zstd won the size comparison.
pub(super) struct EncodedText {
    pub(super) inline: String,
    pub(super) hash: Option<PayloadHash>,
    payload: Option<Vec<u8>>,
    original_size: usize,
}

impl EncodedText {
    pub(super) fn prepare(text: String, compressed_projection: String) -> anyhow::Result<Self> {
        Self::prepare_with(text, |_| Ok(compressed_projection))
    }

    pub(super) fn prepare_json_fields(text: String, fields: &[&str]) -> anyhow::Result<Self> {
        Self::prepare_with(text, |text| json_projection(text, fields))
    }

    fn prepare_with(
        text: String,
        compressed_projection: impl FnOnce(&str) -> anyhow::Result<String>,
    ) -> anyhow::Result<Self> {
        if text.len() < MIN_PAYLOAD_BYTES {
            return Ok(Self::inline(text));
        }

        let compressed = zstd::bulk::compress(text.as_bytes(), ZSTD_LEVEL)
            .map_err(|e| anyhow::anyhow!("compress content payload: {e}"))?;
        if compressed.len() >= text.len() {
            return Ok(Self::inline(text));
        }
        let compressed_projection = compressed_projection(&text)?;

        let hash: PayloadHash = Sha256::digest(text.as_bytes()).into();
        Ok(Self {
            inline: compressed_projection,
            hash: Some(hash),
            payload: Some(compressed),
            original_size: text.len(),
        })
    }

    fn inline(text: String) -> Self {
        Self {
            inline: text,
            hash: None,
            payload: None,
            original_size: 0,
        }
    }

    /// Insert the immutable payload before its owning row references it.
    /// Callers put both writes in one transaction.
    pub(super) fn persist(&self, conn: &rusqlite::Connection) -> anyhow::Result<()> {
        let (Some(hash), Some(payload)) = (&self.hash, &self.payload) else {
            return Ok(());
        };
        conn.execute(
            "INSERT OR IGNORE INTO content_payloads \
             (hash, original_size, data) VALUES (?1, ?2, ?3)",
            rusqlite::params![hash, self.original_size as i64, payload],
        )?;
        Ok(())
    }
}

/// Read a value projected by one of the `*_read` views. Inline rows are TEXT;
/// payload-backed rows are the compressed BLOB selected by the view.
pub(super) fn read_text(row: &rusqlite::Row<'_>, column: &str) -> rusqlite::Result<String> {
    let index = row.as_ref().column_index(column)?;
    match row.get_ref(index)? {
        ValueRef::Text(bytes) => std::str::from_utf8(bytes).map(str::to_owned).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(
                index,
                rusqlite::types::Type::Text,
                Box::new(e),
            )
        }),
        ValueRef::Blob(bytes) => {
            let decoded = zstd::stream::decode_all(Cursor::new(bytes)).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    index,
                    rusqlite::types::Type::Blob,
                    Box::new(e),
                )
            })?;
            String::from_utf8(decoded).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    index,
                    rusqlite::types::Type::Blob,
                    Box::new(e),
                )
            })
        }
        ValueRef::Null => Err(rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Null,
            Box::new(FromSqlError::InvalidType),
        )),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            index,
            other.data_type(),
            Box::new(FromSqlError::InvalidType),
        )),
    }
}

/// Migrate pre-binary `content_payloads` (`sha256:<hex>` TEXT keys + `codec`
/// column) and all owner foreign columns to raw 32-byte SHA-256 BLOBs.
///
/// Self-disarms once `content_payloads` carries its 32-byte BLOB primary key
/// without `codec`. Refcount triggers and `*_read` views are dropped inside the
/// transaction so bulk-converting owner columns does not fire per-row refcount
/// mutations; `init_db` reinstalls both immediately afterwards.
pub(super) fn migrate_text_hashes_to_blob(conn: &mut rusqlite::Connection) -> anyhow::Result<()> {
    if !needs_blob_hash_migration(conn)? {
        return Ok(());
    }

    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if !needs_blob_hash_migration(&tx)? {
        return Ok(());
    }

    validate_legacy_hash_column(&tx, "content_payloads", "hash", false)?;
    for &(table, column, _) in OWNER_REFERENCES {
        validate_legacy_hash_column(&tx, table, column, true)?;
    }

    for view in READ_VIEWS {
        tx.execute(&format!("DROP VIEW IF EXISTS {view}"), [])?;
    }
    drop_refcount_triggers(&tx)?;

    tx.execute_batch(&format!(
        r#"DROP TABLE IF EXISTS content_payloads_blob_migration;
           CREATE TABLE content_payloads_blob_migration (
               hash          BLOB PRIMARY KEY
                             CHECK (typeof(hash) = 'blob' AND length(hash) = {PAYLOAD_HASH_LEN}),
               original_size INTEGER NOT NULL,
               data          BLOB NOT NULL,
               ref_count     INTEGER NOT NULL DEFAULT 0 CHECK (ref_count >= 0)
           );
           INSERT INTO content_payloads_blob_migration (hash, original_size, data, ref_count)
           SELECT CASE
                      WHEN typeof(hash) = 'blob' THEN hash
                      ELSE unhex(substr(hash, {LEGACY_HEX_OFFSET_1BASED}))
                  END,
                  original_size,
                  data,
                  ref_count
             FROM content_payloads
            WHERE ref_count > 0;
           DROP TABLE content_payloads;
           ALTER TABLE content_payloads_blob_migration RENAME TO content_payloads;"#
    ))?;

    for &(table, column, _) in OWNER_REFERENCES {
        tx.execute(
            &format!(
                "UPDATE {table} \
                    SET {column} = unhex(substr({column}, {LEGACY_HEX_OFFSET_1BASED})) \
                  WHERE typeof({column}) = 'text'"
            ),
            [],
        )?;
    }

    tx.commit()?;
    Ok(())
}

fn needs_blob_hash_migration(conn: &rusqlite::Connection) -> anyhow::Result<bool> {
    if super::has_column(conn, "content_payloads", "codec")? {
        return Ok(true);
    }
    conn.query_row(
        "SELECT EXISTS( \
             SELECT 1 FROM pragma_table_xinfo('content_payloads') \
              WHERE name = 'hash' AND UPPER(type) = 'TEXT' \
         )",
        [],
        |row| row.get(0),
    )
    .map_err(|e| anyhow::anyhow!("failed to inspect content_payloads.hash affinity: {e}"))
}

fn validate_legacy_hash_column(
    conn: &rusqlite::Connection,
    table: &str,
    column: &str,
    nullable: bool,
) -> anyhow::Result<()> {
    let null_guard = if nullable {
        format!("{column} IS NOT NULL AND ")
    } else {
        String::new()
    };
    let sql = format!(
        "SELECT quote({column}) \
           FROM {table} \
          WHERE {null_guard}NOT ( \
              (typeof({column}) = 'blob' AND length({column}) = {PAYLOAD_HASH_LEN}) \
              OR ( \
                  typeof({column}) = 'text' \
                  AND substr({column}, 1, {prefix_len}) = '{LEGACY_PAYLOAD_PREFIX}' \
                  AND length({column}) = {LEGACY_PAYLOAD_TEXT_LEN} \
                  AND length(unhex(substr({column}, {LEGACY_HEX_OFFSET_1BASED}))) = {PAYLOAD_HASH_LEN} \
              ) \
          ) \
          LIMIT 1",
        prefix_len = LEGACY_PAYLOAD_PREFIX.len(),
    );
    if let Some(malformed) = conn
        .query_row(&sql, [], |row| row.get::<_, String>(0))
        .optional()?
    {
        anyhow::bail!(
            "cannot migrate {table}.{column} to binary SHA-256: malformed payload hash {malformed}"
        );
    }
    Ok(())
}

fn drop_refcount_triggers(conn: &rusqlite::Connection) -> anyhow::Result<()> {
    for &(table, _, suffix) in OWNER_REFERENCES {
        conn.execute_batch(&format!(
            "DROP TRIGGER IF EXISTS payload_ref_{table}{suffix}_insert; \
             DROP TRIGGER IF EXISTS payload_ref_{table}{suffix}_update; \
             DROP TRIGGER IF EXISTS payload_ref_{table}{suffix}_delete;"
        ))?;
    }
    Ok(())
}

/// Install the one source of truth for payload ownership. Owner writes and the
/// count update run in the same SQLite transaction; a mutable span/turn can
/// therefore release its previous body without scanning every owner table.
pub(super) fn install_refcount_triggers(conn: &rusqlite::Connection) -> anyhow::Result<()> {
    for &(table, column, suffix) in OWNER_REFERENCES {
        conn.execute_batch(&format!(
            "CREATE TRIGGER IF NOT EXISTS payload_ref_{table}{suffix}_insert \
                 AFTER INSERT ON {table} \
                 WHEN NEW.{column} IS NOT NULL \
             BEGIN \
                 UPDATE content_payloads SET ref_count = ref_count + 1 \
                  WHERE hash = NEW.{column}; \
             END; \
             CREATE TRIGGER IF NOT EXISTS payload_ref_{table}{suffix}_update \
                 AFTER UPDATE OF {column} ON {table} \
                 WHEN OLD.{column} IS NOT NEW.{column} \
             BEGIN \
                 UPDATE content_payloads SET ref_count = ref_count - 1 \
                  WHERE hash = OLD.{column} AND ref_count > 0; \
                 UPDATE content_payloads SET ref_count = ref_count + 1 \
                  WHERE hash = NEW.{column}; \
                 DELETE FROM content_payloads \
                  WHERE hash = OLD.{column} AND ref_count = 0; \
             END; \
             CREATE TRIGGER IF NOT EXISTS payload_ref_{table}{suffix}_delete \
                 AFTER DELETE ON {table} \
                 WHEN OLD.{column} IS NOT NULL \
             BEGIN \
                 UPDATE content_payloads SET ref_count = ref_count - 1 \
                  WHERE hash = OLD.{column} AND ref_count > 0; \
                 DELETE FROM content_payloads \
                  WHERE hash = OLD.{column} AND ref_count = 0; \
             END;"
        ))?;
    }
    Ok(())
}

/// Remove a candidate inserted by an idempotent owner write that lost its race.
pub(super) fn delete_unreferenced(
    conn: &rusqlite::Connection,
    hash: &PayloadHash,
) -> anyhow::Result<usize> {
    Ok(conn.execute(
        "DELETE FROM content_payloads AS payload \
         WHERE payload.hash = ?1 AND payload.ref_count = 0",
        rusqlite::params![hash],
    )?)
}

/// Keep only the fields SQLite-generated columns need while the canonical JSON
/// body lives in `content_payloads`.
fn json_projection(data: &str, fields: &[&str]) -> anyhow::Result<String> {
    let value: serde_json::Value = serde_json::from_str(data)
        .map_err(|e| anyhow::anyhow!("parse payload projection source: {e}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("payload projection source is not a JSON object"))?;
    let mut projected = serde_json::Map::new();
    for field in fields {
        if let Some(value) = object.get(*field) {
            projected.insert((*field).to_string(), value.clone());
        }
    }
    serde_json::to_string(&projected)
        .map_err(|e| anyhow::anyhow!("serialize payload projection: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_text_stays_inline() {
        let text = "hello".to_string();
        let encoded = EncodedText::prepare(text.clone(), "{}".into()).expect("prepare");
        assert_eq!(encoded.inline, text);
        assert!(encoded.hash.is_none());
    }

    #[test]
    fn compressible_text_gets_a_stable_hash() {
        let text = "tool output\n".repeat(2_000);
        let first = EncodedText::prepare(text.clone(), "[]".into()).expect("prepare");
        let second = EncodedText::prepare(text, "[]".into()).expect("prepare");
        assert_eq!(first.inline, "[]");
        assert_eq!(first.hash, second.hash);
        assert_eq!(first.hash.as_ref().map(|h| h.len()), Some(PAYLOAD_HASH_LEN));
    }

    #[test]
    fn projection_keeps_only_index_fields() {
        let projected = json_projection(
            r#"{"step_id":"s","started_at":"now","large":"discard"}"#,
            &["step_id", "started_at", "ended_at"],
        )
        .expect("projection");
        let value: serde_json::Value = serde_json::from_str(&projected).expect("json");
        assert_eq!(value["step_id"], "s");
        assert_eq!(value["started_at"], "now");
        assert!(value.get("large").is_none());
    }
}
