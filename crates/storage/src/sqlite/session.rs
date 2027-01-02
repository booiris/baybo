mod data;
pub(super) mod super_agent_session;

use super_agent_session::{
    deny_super_agent_session, super_agent_session_links, validate_and_record_delivery,
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::OptionalExtension;

use super::{SqlitePool, row::RowDecoder};
use baybo_model::{
    AgentFramework, AgentProfileId, ChannelType, ChatMessage, ControlEvent, ControlEventKind,
    FolderId, LineageKind, LlmEntryName, Session, SessionId, TriggerKind,
};
use baybo_store::StorageError;
use baybo_store::session::{
    ActiveMessageRow, DreamCandidate, NewTokenAnchor, Result, SessionMessageAppendOutcome,
    SessionStore, StoredMessage, SuperAgentSessionAppend, SuperAgentSessionMessageLink,
    TokenAnchor,
};

pub struct SqliteSessionStore {
    pool: SqlitePool,
}

enum SessionWrite {
    Create,
    Save,
}

impl SqliteSessionStore {
    async fn write_session(&self, session: &Session, write: SessionWrite) -> Result<()> {
        let (trigger_kind, data) = data::encode(session)
            .map_err(|e| StorageError::Storage(format!("serialize session: {e}")))?;
        let id = session.id.as_str().to_owned();
        let root_id = session.root_session_id.as_str().to_owned();
        let channel = session.channel.as_str().to_owned();
        let parent = session.lineage.clone();
        let lineage_kind = lineage_kind_str(session);
        let created = session.created_at;
        let active = session.last_active;
        let (hidden, pinned, archived) = (session.hidden, session.pinned, session.archived);
        let agent_id = session
            .state
            .agent_id
            .as_ref()
            .map(|id| id.as_str().to_owned());
        let framework = session.state.agent_framework.map(|f| f.as_str());

        let snapshot = matches!(write, SessionWrite::Save);
        let fixed = session.trigger.has_fixed_binding();
        let bound = (snapshot && fixed).then(|| session.clone());
        self.pool
            .interact_write("sessions.save", move |conn| {
                let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                if let Some(incoming) = &bound {
                    let stored = SESSION.optional(tx.prepare(&format!(
                        "SELECT {SESSION_COLUMNS} FROM sessions WHERE id=?1"
                    ))?.query([&id])?)?;
                    if let Some(existing) = stored {
                        if existing.same_binding(incoming) {
                            let latest = existing.last_active.max(active);
                            tx.execute(
                                "UPDATE sessions SET data=?2, last_active=?3, last_active_subus_ns=?4 WHERE id=?1",
                                rusqlite::params![id, data, super::time::to_us(latest), super::time::subus_ns(latest)],
                            )?;
                        }
                        tx.commit()?;
                        return Ok(());
                    }
                }
                tx.execute(
                    r#"INSERT INTO sessions
                       (id, root_session_id, channel, trigger_kind,
                        parent_session_id, parent_turn_id, parent_span_id, lineage_kind,
                        created_at, created_subus_ns, last_active, last_active_subus_ns,
                        hidden, pinned, archived, agent_id, agent_framework, data)
                       VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                               ?13, ?14, ?15, ?16, ?17, ?18)
                       ON CONFLICT(id) DO UPDATE SET
                         root_session_id = excluded.root_session_id,
                         channel = excluded.channel,
                         trigger_kind = excluded.trigger_kind,
                         parent_session_id = excluded.parent_session_id,
                         parent_turn_id = excluded.parent_turn_id,
                         parent_span_id = excluded.parent_span_id,
                         lineage_kind = excluded.lineage_kind,
                         created_at = excluded.created_at,
                         created_subus_ns = excluded.created_subus_ns,
                         last_active = excluded.last_active,
                         last_active_subus_ns = excluded.last_active_subus_ns,
                         data = excluded.data
                       WHERE ?19 AND sessions.trigger_kind NOT IN (?20, ?21)"#,
                    rusqlite::params![
                        id,
                        root_id,
                        channel,
                        trigger_kind,
                        parent.as_ref().map(|l| l.parent_session_id.as_str()),
                        parent.as_ref().map(|l| l.parent_turn_id.to_string()),
                        parent
                            .as_ref()
                            .and_then(|l| l.parent_span_id)
                            .map(|id| id.to_string()),
                        lineage_kind,
                        super::time::to_us(created),
                        super::time::subus_ns(created),
                        super::time::to_us(active),
                        super::time::subus_ns(active),
                        hidden,
                        pinned,
                        archived,
                        agent_id,
                        framework,
                        data,
                        snapshot && !fixed,
                        TriggerKind::SuperAgentWork.as_str(),
                        TriggerKind::SuperAgentSession.as_str(),
                    ],
                )?;
                tx.commit()?;
                Ok(())
            })
            .await
    }

    async fn append_once(
        &self,
        session_id: &SessionId,
        source_event_id: &str,
        message: &ChatMessage,
        delivery: Option<SuperAgentSessionAppend>,
    ) -> Result<SessionMessageAppendOutcome> {
        if delivery.is_none() && message.requires_source_event() {
            return Err(StorageError::Storage(
                "missing source event evidence".into(),
            ));
        }
        if source_event_id.is_empty() {
            return Err(StorageError::Storage(
                "source_event_id must not be empty".to_string(),
            ));
        }

        let role = message.role.as_str().to_string();
        let content = serde_json::to_string(&message.content)
            .map_err(|e| StorageError::Storage(format!("serialize message content: {e}")))?;
        let content = super::payload::EncodedText::prepare(content, "[]".to_string())
            .map_err(StorageError::Internal)?;
        let now_us = super::time::to_us(chrono::Utc::now());
        let session_id = session_id.as_str().to_string();
        let source_event_id = source_event_id.to_string();
        let source = message.source().as_str().to_string();
        let platform_msg_id = message.platform_msg_id().to_string();
        let indexed = message.clone();
        self.pool
            .interact_write("sessions.append_session_message_idempotent", move |conn| {
                let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                if delivery.is_none() {
                    deny_super_agent_session(&tx, &session_id)?;
                }
                content.persist(&tx)?;
                let inserted: Option<i64> = tx
                    .query_row(
                        "INSERT INTO session_messages \
                         (session_id, ordinal, role, content, created_at, source, \
                          platform_msg_id, source_event_id, content_payload_hash) \
                         SELECT ?1, COALESCE(MAX(ordinal), -1) + 1, ?2, ?3, ?4, ?5, ?6, ?7, ?8 \
                         FROM session_messages WHERE session_id = ?1 \
                         ON CONFLICT DO NOTHING \
                         RETURNING ordinal",
                        rusqlite::params![
                            session_id,
                            role,
                            content.inline,
                            now_us,
                            source,
                            platform_msg_id,
                            source_event_id,
                            content.hash,
                        ],
                        |row| row.get(0),
                    )
                    .optional()?;

                if let Some(evidence) = &delivery {
                    validate_and_record_delivery(&tx, &session_id, evidence, &indexed, inserted)?;
                }
                if let Some(ordinal) = inserted {
                    if delivery.is_some() {
                        tx.execute("UPDATE sessions SET last_active=?2, last_active_subus_ns=0 WHERE id=?1", (&session_id, now_us))?;
                    } else {
                        super::search::index_row(&tx, &session_id, ordinal, &indexed)?;
                    }
                    tx.commit()?;
                    return Ok(SessionMessageAppendOutcome::Inserted { ordinal });
                }

                // `Existing` means the row — and therefore its index entry — was
                // written by the first delivery of this source event. Indexing
                // here would duplicate it.
                let ordinal: i64 = tx
                    .query_row(
                        "SELECT ordinal FROM session_messages \
                         WHERE session_id = ?1 AND source_event_id = ?2",
                        rusqlite::params![session_id, source_event_id],
                        |row| row.get(0),
                    )
                    .optional()?
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "idempotent session_message insert returned no row and no existing key"
                        )
                    })?;
                if let Some(hash) = content.hash.as_ref() {
                    super::payload::delete_unreferenced(&tx, hash)?;
                }
                tx.commit()?;
                Ok(SessionMessageAppendOutcome::Existing { ordinal })
            })
            .await
    }

    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

const LINEAGE_KIND_SUBAGENT: &str = "subagent";

fn lineage_kind(tag: &str) -> Option<LineageKind> {
    match tag {
        LINEAGE_KIND_SUBAGENT => Some(LineageKind::Subagent),
        _ => None,
    }
}

pub(super) const SESSION_COLUMNS: &str = "id, root_session_id, channel, trigger_kind,
    parent_session_id, parent_turn_id, parent_span_id, lineage_kind,
    created_at, created_subus_ns, last_active, last_active_subus_ns,
    hidden, last_llm, pinned, folder_id, archived, title, last_model, last_effort,
    agent_id, agent_framework, data";

/// The last `limit` active rows of each listed session, ascending.
///
/// The window is cut on `ordinal` BEFORE any content is touched, and that is
/// the whole point of the shape. `session_messages_read` projects
/// `content_payloads.data`, so a `ROW_NUMBER() OVER (PARTITION BY session_id)`
/// over the *view* drags every listed session's entire transcript — payload
/// blobs and all — through a sorter just to keep `limit` rows of it. Probing
/// each session's floor ordinal through the `(session_id, ordinal)` primary key
/// first, and joining the view only to the survivors, returns a byte-identical
/// result set for a fraction of the reads: over a real 543-session /
/// 321k-message store the whole call goes 170ms -> 35ms warm (the SQL alone
/// 136ms -> 19ms), with 64.7MB of payload never read.
///
/// `{{ids}}` takes a `VALUES` row list; the trailing `?` is the floor OFFSET.
const ACTIVE_TAILS_SQL: &str = r#"
WITH ids(id) AS (VALUES {{ids}}),
     cut AS (
         SELECT id AS session_id,
                (SELECT m.ordinal FROM session_messages m
                  WHERE m.session_id = ids.id AND m.compaction_inserted = 0
                  ORDER BY m.ordinal DESC LIMIT 1 OFFSET ?) AS floor
           FROM ids
     )
SELECT v.session_id, v.ordinal, v.created_at, v.role, v.content, v.source, v.platform_msg_id
  FROM cut JOIN session_messages_read v ON v.session_id = cut.session_id
 WHERE v.compaction_inserted = 0
   AND v.ordinal >= COALESCE(cut.floor, -1)
 ORDER BY v.session_id, v.ordinal
"#;

// SQLite needs the partial index predicate even when the bound key is nonempty.
const PLATFORM_MSG_ORDINAL_SQL: &str = r#"
    SELECT ordinal FROM session_messages
     WHERE session_id = ?1 AND platform_msg_id = ?2
       AND platform_msg_id <> ''
     ORDER BY ordinal DESC LIMIT 1
"#;

fn lineage_kind_str(s: &Session) -> Option<&'static str> {
    s.lineage.as_ref().map(|l| match l.kind {
        LineageKind::Subagent => LINEAGE_KIND_SUBAGENT,
    })
}

/// Rebuild a typed [`ChatMessage`] from a persisted `session_messages` row,
/// honoring the stored `source` provenance. The sole rehydration seam for the
/// sealed `source` field: every read path funnels its `(role, content, source)`
/// triple here so the `(role, source) -> intent constructor` mapping lives in
/// one place. `User`/`Cron` sources are always `Role::User` (their constructor
/// sets the role), so for those the stored role is redundant and the source
/// wins; an `Agent` source dispatches on the role.
pub(super) fn rehydrate_message(
    role: &str,
    content: Vec<baybo_model::ContentBlock>,
    source: &str,
    platform_msg_id: String,
) -> Result<ChatMessage> {
    use baybo_model::{MessageSource, Role};
    let role = role.parse::<Role>().map_err(StorageError::Storage)?;
    let source = source
        .parse::<MessageSource>()
        .map_err(StorageError::Storage)?;
    Ok(match source {
        MessageSource::User => ChatMessage::user(content),
        MessageSource::UserInterjection => ChatMessage::user_interjection(content),
        MessageSource::SuperAgentInput => ChatMessage::super_agent_input(content),
        MessageSource::SuperAgentReply => ChatMessage::super_agent_reply(content),
        MessageSource::WorkNotification => ChatMessage::work_notification(content),
        MessageSource::Cron => ChatMessage::cron_fire(content),
        MessageSource::IssueBrief => ChatMessage::issue_brief(content),
        MessageSource::CronNotification => ChatMessage::cron_notification(content),
        MessageSource::RecalledMemory => ChatMessage::recalled_memory(content),
        MessageSource::SystemPromptUpdate => ChatMessage::system_prompt_update(content),
        MessageSource::SkillListing => ChatMessage::skill_listing(content),
        MessageSource::DeferredToolListing => ChatMessage::deferred_tool_listing(content),
        MessageSource::SubagentSeed => ChatMessage::subagent_seed(content),
        MessageSource::SkillsUpdate => ChatMessage::skills_update(content),
        MessageSource::Agent => match role {
            Role::User => ChatMessage::agent_context(content),
            Role::Assistant => ChatMessage::assistant(content),
            Role::System => ChatMessage::system(content),
            Role::Tool => ChatMessage::tool(content),
        },
    }
    .with_platform_msg_id(platform_msg_id))
}

static HUMAN_SOURCES_SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    baybo_model::MessageSource::HUMAN_AUTHORED
        .map(|source| format!("'{}'", source.as_str()))
        .join(", ")
});

pub(super) fn decode_message_row(row: &rusqlite::Row<'_>) -> anyhow::Result<ChatMessage> {
    let content = super::payload::read_text(row, "content")?;
    let blocks = serde_json::from_str(&content)?;
    Ok(rehydrate_message(
        &row.get::<_, String>("role")?,
        blocks,
        &row.get::<_, String>("source")?,
        row.get("platform_msg_id")?,
    )?)
}

fn message_time(row: &rusqlite::Row<'_>) -> anyhow::Result<DateTime<Utc>> {
    super::time::from_us(row.get("created_at")?)
        .ok_or_else(|| anyhow::anyhow!("session_messages.created_at out of range"))
}

const fn message_rows<T>(decode: fn(&rusqlite::Row<'_>) -> anyhow::Result<T>) -> RowDecoder<T> {
    RowDecoder {
        table: "session_messages",
        key: "session_id",
        decode,
    }
}

type TimedMessage = (i64, DateTime<Utc>, ChatMessage);
const TIMED_MESSAGE: RowDecoder<TimedMessage> = message_rows(|row| {
    Ok((
        row.get("ordinal")?,
        message_time(row)?,
        decode_message_row(row)?,
    ))
});

const ACTIVE_MESSAGE: RowDecoder<ActiveMessageRow> = message_rows(|row| {
    Ok(ActiveMessageRow {
        ordinal: row.get("ordinal")?,
        message: decode_message_row(row)?,
    })
});

const LAST_USER_MESSAGE: RowDecoder<(SessionId, DateTime<Utc>, ChatMessage)> =
    message_rows(|row| {
        Ok((
            SessionId::from(row.get::<_, String>("session_id")?),
            message_time(row)?,
            decode_message_row(row)?,
        ))
    });

const SESSION_TAIL: RowDecoder<(SessionId, i64, DateTime<Utc>, ChatMessage)> =
    message_rows(|row| {
        Ok((
            SessionId::from(row.get::<_, String>("session_id")?),
            row.get("ordinal")?,
            message_time(row)?,
            decode_message_row(row)?,
        ))
    });

const UNREAD_MESSAGE: RowDecoder<(SessionId, ChatMessage)> = message_rows(|row| {
    Ok((
        SessionId::from(row.get::<_, String>("session_id")?),
        decode_message_row(row)?,
    ))
});

const STORED_MESSAGE: RowDecoder<StoredMessage> = message_rows(|row| {
    Ok(StoredMessage {
        ordinal: row.get("ordinal")?,
        superseded_by: row.get("superseded_by")?,
        compaction_inserted: row.get("compaction_inserted")?,
        created_at: message_time(row)?,
        message: decode_message_row(row)?,
    })
});

/// What a read does with a binding column it cannot parse.
///
/// The two answers are both right, for different readers. A corrupt binding
/// means this session's persona, skill overlay and memory partition are
/// unknown — running it as the built-in would put its writes in the wrong
/// partition, silently, so [`Self::Fail`] is what hydration takes. But a
/// session row is user-facing core data that must stay listable, and a chat
/// list that 500s because one row is damaged has turned a display problem into
/// an outage; [`Self::Degrade`] keeps the row visible with a `warn!`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OnCorruptBinding {
    Fail,
    Degrade,
}

const SESSION: RowDecoder<Session> = RowDecoder {
    table: "sessions",
    key: "id",
    decode: |row| data::decode(row, OnCorruptBinding::Fail),
};

const LISTED_SESSION: RowDecoder<Session> = RowDecoder {
    decode: |row| data::decode(row, OnCorruptBinding::Degrade),
    ..SESSION
};

/// The parse failure both decoders raise under [`OnCorruptBinding::Fail`].
fn corrupt_binding(column: &str, raw: &str) -> serde_json::Error {
    serde::de::Error::custom(format!(
        "sessions.{column} holds {raw:?}, which is not a valid binding; refusing to run this \
         session as the built-in, which would write into the wrong memory partition"
    ))
}

/// Decode the flat `agent_id` column. A value that fails the id grammar is
/// dropped to `None` (built-in behaviour) with a `warn!` rather than failing
/// the read: the column is a soft reference, and a session row is user data
/// that must stay openable.
fn decode_agent_id(
    raw: &Option<String>,
    session_id: &SessionId,
    on_corrupt: OnCorruptBinding,
) -> serde_json::Result<Option<AgentProfileId>> {
    let Some(raw) = raw.as_ref() else {
        return Ok(None);
    };
    match AgentProfileId::parse(raw.as_str()) {
        Ok(id) => Ok(Some(id)),
        Err(e) if on_corrupt == OnCorruptBinding::Degrade => {
            tracing::warn!(session_id = %session_id, "ignoring unusable sessions.agent_id: {e}");
            Ok(None)
        }
        Err(_) => Err(corrupt_binding("agent_id", raw)),
    }
}

/// Decode the flat `agent_framework` snapshot, degrading an unknown tag to
/// `None` (baybo) with a `warn!` for the same reason as [`decode_agent_id`].
fn decode_agent_framework(
    raw: &Option<String>,
    session_id: &SessionId,
    on_corrupt: OnCorruptBinding,
) -> serde_json::Result<Option<AgentFramework>> {
    let Some(raw) = raw.as_ref() else {
        return Ok(None);
    };
    match AgentFramework::parse(raw) {
        Some(framework) => Ok(Some(framework)),
        None if on_corrupt == OnCorruptBinding::Degrade => {
            tracing::warn!(
                session_id = %session_id,
                framework = %raw,
                "ignoring unknown sessions.agent_framework"
            );
            Ok(None)
        }
        None => Err(corrupt_binding("agent_framework", raw)),
    }
}

#[async_trait]
impl SessionStore for SqliteSessionStore {
    async fn get(&self, session_id: &SessionId) -> Result<Option<Session>> {
        let sid = session_id.as_str().to_string();
        let sql = format!("SELECT {SESSION_COLUMNS} FROM sessions WHERE id = ?1");
        self.pool
            .interact("sessions.get", move |conn| {
                SESSION.optional(conn.prepare(&sql)?.query([sid])?)
            })
            .await
    }

    async fn insert_if_absent(&self, session: &Session) -> Result<()> {
        self.write_session(session, SessionWrite::Create).await
    }

    async fn save(&self, session: &Session) -> Result<()> {
        self.write_session(session, SessionWrite::Save).await
    }

    async fn set_hidden(&self, session_id: &SessionId, hidden: bool) -> Result<bool> {
        let sid = session_id.as_str().to_string();
        let flag: i64 = if hidden { 1 } else { 0 };
        let affected = self
            .pool
            .interact_write("sessions.set_hidden", move |conn| {
                Ok(conn.execute(
                    "UPDATE sessions SET hidden = ?2 WHERE id = ?1",
                    rusqlite::params![sid, flag],
                )?)
            })
            .await?;
        Ok(affected > 0)
    }

    async fn set_last_llm(
        &self,
        session_id: &SessionId,
        llm: Option<&LlmEntryName>,
    ) -> Result<bool> {
        let sid = session_id.as_str().to_string();
        let value: Option<String> = llm.map(|n| n.as_str().to_string());
        let affected = self
            .pool
            .interact_write("sessions.set_last_llm", move |conn| {
                Ok(conn.execute(
                    "UPDATE sessions SET last_llm = ?2 WHERE id = ?1",
                    rusqlite::params![sid, value],
                )?)
            })
            .await?;
        Ok(affected > 0)
    }

    async fn set_last_model(&self, session_id: &SessionId, model: Option<&str>) -> Result<bool> {
        let sid = session_id.as_str().to_string();
        let value: Option<String> = model.map(str::to_string);
        let affected = self
            .pool
            .interact_write("sessions.set_last_model", move |conn| {
                Ok(conn.execute(
                    "UPDATE sessions SET last_model = ?2 WHERE id = ?1",
                    rusqlite::params![sid, value],
                )?)
            })
            .await?;
        Ok(affected > 0)
    }

    async fn set_last_effort(&self, session_id: &SessionId, effort: Option<&str>) -> Result<bool> {
        let sid = session_id.as_str().to_string();
        let value: Option<String> = effort.map(str::to_string);
        let affected = self
            .pool
            .interact_write("sessions.set_last_effort", move |conn| {
                Ok(conn.execute(
                    "UPDATE sessions SET last_effort = ?2 WHERE id = ?1",
                    rusqlite::params![sid, value],
                )?)
            })
            .await?;
        Ok(affected > 0)
    }

    async fn set_pinned(&self, session_id: &SessionId, pinned: bool) -> Result<bool> {
        let sid = session_id.as_str().to_string();
        let flag: i64 = if pinned { 1 } else { 0 };
        let affected = self
            .pool
            .interact_write("sessions.set_pinned", move |conn| {
                Ok(conn.execute(
                    "UPDATE sessions SET pinned = ?2 WHERE id = ?1",
                    rusqlite::params![sid, flag],
                )?)
            })
            .await?;
        Ok(affected > 0)
    }

    async fn set_archived(&self, session_id: &SessionId, archived: bool) -> Result<bool> {
        let sid = session_id.as_str().to_string();
        let flag: i64 = if archived { 1 } else { 0 };
        let affected = self
            .pool
            .interact_write("sessions.set_archived", move |conn| {
                Ok(conn.execute(
                    "UPDATE sessions SET archived = ?2 WHERE id = ?1",
                    rusqlite::params![sid, flag],
                )?)
            })
            .await?;
        Ok(affected > 0)
    }

    async fn set_folder(
        &self,
        session_id: &SessionId,
        folder_id: Option<&FolderId>,
    ) -> Result<bool> {
        let sid = session_id.as_str().to_string();
        let value: Option<String> = folder_id.map(|f| f.as_str().to_string());
        let affected = self
            .pool
            .interact_write("sessions.set_folder", move |conn| {
                Ok(conn.execute(
                    "UPDATE sessions SET folder_id = ?2 WHERE id = ?1",
                    rusqlite::params![sid, value],
                )?)
            })
            .await?;
        Ok(affected > 0)
    }

    async fn set_read_cursor(&self, session_id: &SessionId, ordinal: i64) -> Result<bool> {
        let sid = session_id.as_str().to_string();
        // Targeted, max-wins UPDATE on the flat column only — the `CASE`
        // guards against a reordered/stale marker regressing the cursor (a
        // background tab PUTting an older read position must not undo a newer
        // one).
        let affected = self
            .pool
            .interact_write("sessions.set_read_cursor", move |conn| {
                Ok(conn.execute(
                    "UPDATE sessions \
                     SET read_cursor = CASE \
                         WHEN read_cursor IS NULL OR ?2 > read_cursor THEN ?2 \
                         ELSE read_cursor END \
                     WHERE id = ?1",
                    rusqlite::params![sid, ordinal],
                )?)
            })
            .await?;
        Ok(affected > 0)
    }

    async fn set_title(&self, session_id: &SessionId, title: Option<&str>) -> Result<bool> {
        let sid = session_id.as_str().to_string();
        let value: Option<String> = title.map(|t| t.to_string());
        let affected = self
            .pool
            .interact_write("sessions.set_title", move |conn| {
                let tx = conn.transaction()?;
                let affected = tx.execute(
                    "UPDATE sessions SET title = ?2 WHERE id = ?1",
                    rusqlite::params![sid, value],
                )?;
                if affected > 0 {
                    super::search::index_title(&tx, &sid, value.as_deref())?;
                }
                tx.commit()?;
                Ok(affected)
            })
            .await?;
        Ok(affected > 0)
    }

    async fn set_title_if_absent(&self, session_id: &SessionId, title: &str) -> Result<bool> {
        let sid = session_id.as_str().to_string();
        let value = title.to_string();
        let affected = self
            .pool
            .interact_write("sessions.set_title_if_absent", move |conn| {
                let tx = conn.transaction()?;
                let affected = tx.execute(
                    "UPDATE sessions SET title = ?2 WHERE id = ?1 AND title IS NULL",
                    rusqlite::params![sid, value],
                )?;
                if affected > 0 {
                    super::search::index_title(&tx, &sid, Some(&value))?;
                }
                tx.commit()?;
                Ok(affected)
            })
            .await?;
        Ok(affected > 0)
    }

    async fn list_expired(&self, before: DateTime<Utc>) -> Result<Vec<SessionId>> {
        let before_us = super::time::to_us(before);
        let ids = self
            .pool
            .interact("sessions.list_expired", move |conn| {
                let mut stmt = conn.prepare("SELECT id FROM sessions WHERE last_active < ?1")?;
                let ids = stmt
                    .query_map(rusqlite::params![before_us], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(ids)
            })
            .await?;
        Ok(ids.into_iter().map(SessionId::from).collect())
    }

    async fn list_all(&self) -> Result<Vec<Session>> {
        self.pool
            .interact("sessions.list_all", move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {SESSION_COLUMNS} FROM sessions ORDER BY last_active DESC"
                ))?;
                LISTED_SESSION.list(stmt.query([])?)
            })
            .await
    }

    async fn list_by_channel(&self, channel: &baybo_model::ChannelType) -> Result<Vec<Session>> {
        // The flat `channel` column written on every save makes this an
        // `idx_sessions_channel_active` range scan — non-matching rows never
        // ship their `data` blob out of sqlite or pay the serde decode.
        let channel = channel.as_str().to_string();
        self.pool
            .interact("sessions.list_by_channel", move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {SESSION_COLUMNS} FROM sessions \
                     WHERE channel = ?1 \
                     ORDER BY last_active DESC"
                ))?;
                LISTED_SESSION.list(stmt.query(rusqlite::params![channel])?)
            })
            .await
    }

    async fn list_awaiting_cron_reports(&self) -> Result<Vec<Session>> {
        // The SQL only narrows the scan; the model's predicate below is the
        // rule, so the two cannot disagree about what "awaiting" means. Only
        // a cron fire's session is ever owed a report, and with no index
        // behind this the kind check is what keeps every other session's
        // blob from being parsed at each gateway start.
        let rows = self
            .pool
            .interact("sessions.list_awaiting_cron_reports", move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {SESSION_COLUMNS} FROM sessions \
                     WHERE trigger_kind = ?1 \
                       AND CASE WHEN json_valid(data) THEN json_array_length(data, '$.state.cron_report_awaited') > 0 ELSE 1 END"
                ))?;
                LISTED_SESSION.list(stmt.query(rusqlite::params![TriggerKind::Cron.as_str()])?)
            })
            .await?;

        Ok(rows
            .into_iter()
            .filter(|s| s.state.background_notifications.awaits_cron_reports())
            .collect())
    }

    async fn list_lineage_children(
        &self,
        parent_session_id: &SessionId,
    ) -> Result<Vec<(SessionId, LineageKind)>> {
        let parent = parent_session_id.as_str().to_string();
        self.pool
            .interact("sessions.list_lineage_children", move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, lineage_kind FROM sessions \
                     WHERE parent_session_id = ?1 AND lineage_kind IS NOT NULL",
                )?;
                let rows = stmt
                    .query_map(rusqlite::params![parent], |row| {
                        Ok((
                            row.get::<_, String>("id")?,
                            row.get::<_, String>("lineage_kind")?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;

                let mut children = Vec::new();
                for (id, kind_tag) in rows {
                    if let Some(kind) = lineage_kind(&kind_tag) {
                        children.push((SessionId::from(id), kind));
                    }
                }
                Ok(children)
            })
            .await
    }

    async fn list_lineage_children_page(
        &self,
        parent_session_id: &SessionId,
        before: Option<(DateTime<Utc>, SessionId)>,
        limit: usize,
    ) -> Result<Vec<Session>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let parent = parent_session_id.as_str().to_string();
        let before_us = before.as_ref().map(|(at, _)| super::time::to_us(*at));
        let before_id = before.as_ref().map(|(_, id)| id.as_str().to_string());
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        self.pool
            .interact("sessions.list_lineage_children_page", move |conn| {
                // `idx_sessions_parent` is a partial index on exactly this
                // predicate, so the scan is the parent's children and nothing
                // else. The keyset compares (created_at, id) as a PAIR: one
                // turn's fan-out mints siblings inside the same microsecond,
                // and a timestamp-only cursor would either skip or repeat them.
                let mut stmt = conn.prepare(&format!(
                    "SELECT {SESSION_COLUMNS} FROM sessions \
                      WHERE parent_session_id = ?1 AND lineage_kind IS NOT NULL \
                        AND (?2 IS NULL \
                             OR created_at < ?2 \
                             OR (created_at = ?2 AND id < ?3)) \
                      ORDER BY created_at DESC, id DESC \
                      LIMIT ?4"
                ))?;
                LISTED_SESSION.complete(
                    stmt.query(rusqlite::params![parent, before_us, before_id, limit_i64])?,
                )
            })
            .await
    }

    async fn append_session_message(
        &self,
        session_id: &SessionId,
        message: &ChatMessage,
    ) -> Result<i64> {
        let sid = session_id.as_str().to_string();
        let role = message.role.as_str().to_string();
        let content = serde_json::to_string(&message.content)
            .map_err(|e| StorageError::Storage(format!("serialize message content: {e}")))?;
        let content = super::payload::EncodedText::prepare(content, "[]".to_string())
            .map_err(StorageError::Internal)?;
        let now_us = super::time::to_us(chrono::Utc::now());
        let source = message.source().as_str().to_string();
        let platform_msg_id = message.platform_msg_id().to_string();
        let indexed = message.clone();
        // `INSERT … SELECT COALESCE(MAX(ordinal),-1)+1 … RETURNING` keeps
        // ordinals contiguous without an explicit sequence and hands
        // back the assigned value in one round trip. The actor model
        // serialises writes per session, so there's no concurrent-
        // append race to defend against here.
        self.pool
            .interact_write("sessions.append_session_message", move |conn| {
                // The FTS mirror must be atomic with the row: a crash between
                // the two leaves the message permanently unsearchable, and
                // nothing downstream can detect the gap.
                let tx =
                    conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                if indexed.requires_source_event() {
                    return Err(
                        StorageError::Storage("missing source event evidence".into()).into(),
                    );
                }
                if indexed.from_user() {
                    deny_super_agent_session(&tx, &sid)?;
                }
                content.persist(&tx)?;
                let ordinal: i64 = tx
                    .query_row(
                        "INSERT INTO session_messages \
                     (session_id, ordinal, role, content, created_at, source, platform_msg_id, \
                      content_payload_hash) \
                     SELECT ?1, COALESCE(MAX(ordinal), -1) + 1, ?2, ?3, ?4, ?5, ?6, ?7 \
                     FROM session_messages WHERE session_id = ?1 \
                     RETURNING ordinal",
                        rusqlite::params![
                            sid,
                            role,
                            content.inline,
                            now_us,
                            source,
                            platform_msg_id,
                            content.hash,
                        ],
                        |row| row.get(0),
                    )
                    .optional()?
                    .ok_or_else(|| {
                        anyhow::anyhow!("INSERT … RETURNING returned no rows for session_messages")
                    })?;
                super::search::index_row(&tx, &sid, ordinal, &indexed)?;
                tx.commit()?;
                Ok(ordinal)
            })
            .await
    }

    async fn append_session_message_idempotent(
        &self,
        session_id: &SessionId,
        source_event_id: &str,
        message: &ChatMessage,
    ) -> Result<SessionMessageAppendOutcome> {
        self.append_once(session_id, source_event_id, message, None)
            .await
    }

    async fn append_super_agent_session_message(
        &self,
        session_id: &SessionId,
        evidence: &SuperAgentSessionAppend,
        message: &ChatMessage,
    ) -> Result<SessionMessageAppendOutcome> {
        self.append_once(
            session_id,
            &evidence.source.to_string(),
            message,
            Some(evidence.clone()),
        )
        .await
    }

    async fn super_agent_session_message_links(
        &self,
        session_id: &SessionId,
        first: i64,
        last: i64,
    ) -> Result<Vec<SuperAgentSessionMessageLink>> {
        let id = session_id.clone();
        self.pool
            .interact("sessions.super_agent_session_message_links", move |conn| {
                super_agent_session_links(conn, &id, first, last)
            })
            .await
    }

    async fn find_message_ordinal_by_source_event_id(
        &self,
        session_id: &SessionId,
        source_event_id: &str,
    ) -> Result<Option<i64>> {
        let sid = session_id.as_str().to_string();
        let source_event_id = source_event_id.to_string();
        self.pool
            .interact(
                "sessions.find_message_ordinal_by_source_event_id",
                move |conn| {
                    Ok(conn
                        .query_row(
                            "SELECT ordinal FROM session_messages \
                             WHERE session_id = ?1 AND source_event_id = ?2",
                            rusqlite::params![sid, source_event_id],
                            |row| row.get::<_, i64>(0),
                        )
                        .optional()?)
                },
            )
            .await
    }

    async fn append_control_event(
        &self,
        session_id: &SessionId,
        after_ordinal: i64,
        kind: ControlEventKind,
        text: &str,
        created_at: DateTime<Utc>,
        platform_msg_id: &str,
    ) -> Result<i64> {
        let sid = session_id.as_str().to_string();
        let kind = kind.as_str().to_string();
        let text = text.to_string();
        let platform_msg_id = platform_msg_id.to_string();
        let created_us = super::time::to_us(created_at);
        self.pool
            .interact_write("sessions.append_control_event", move |conn| {
                let tx =
                    conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                deny_super_agent_session(&tx, &sid)?;
                let seq: i64 = tx
                    .query_row(
                        "INSERT INTO session_control_events \
                     (session_id, seq, after_ordinal, kind, text, created_at, platform_msg_id) \
                     SELECT ?1, COALESCE(MAX(seq), -1) + 1, ?2, ?3, ?4, ?5, ?6 \
                     FROM session_control_events WHERE session_id = ?1 \
                     RETURNING seq",
                        rusqlite::params![
                            sid,
                            after_ordinal,
                            kind,
                            text,
                            created_us,
                            platform_msg_id
                        ],
                        |row| row.get(0),
                    )
                    .optional()?
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "INSERT … RETURNING returned no rows for session_control_events"
                        )
                    })?;
                tx.commit()?;
                Ok(seq)
            })
            .await
    }

    async fn list_control_events(&self, session_id: &SessionId) -> Result<Vec<ControlEvent>> {
        self.list_control_events_impl(session_id, None).await
    }

    async fn list_control_events_in_range(
        &self,
        session_id: &SessionId,
        lower: i64,
        upper: i64,
    ) -> Result<Vec<ControlEvent>> {
        self.list_control_events_impl(session_id, Some((lower, upper)))
            .await
    }

    async fn apply_session_compaction(
        &self,
        session_id: &SessionId,
        new_active: &[ChatMessage],
    ) -> Result<i64> {
        let session_param = session_id.as_str().to_string();
        // Serialize the message contents up front: a failure here is a
        // `StorageError::Storage`, which the pool's `anyhow` closure can't
        // build. `segmented` rides along for the same reason the row does —
        // deriving it inside the closure would mean carrying `ChatMessage` in.
        struct PreparedRow {
            role: String,
            content: super::payload::EncodedText,
            source: String,
            platform_msg_id: String,
            /// `None` for a row a chat surface never renders — the reseeded
            /// system prompt that compaction writes is exactly that.
            segmented: Option<String>,
        }
        let mut prepared: Vec<PreparedRow> = Vec::with_capacity(new_active.len());
        for msg in new_active {
            let content = serde_json::to_string(&msg.content)
                .map_err(|e| StorageError::Storage(format!("serialize message content: {e}")))?;
            let content = super::payload::EncodedText::prepare(content, "[]".to_string())
                .map_err(StorageError::Internal)?;
            prepared.push(PreparedRow {
                role: msg.role.as_str().to_string(),
                content,
                source: msg.source().as_str().to_string(),
                platform_msg_id: msg.platform_msg_id().to_string(),
                segmented: super::search::indexable_text(msg)
                    .as_deref()
                    .map(super::search::segment),
            });
        }

        self.pool
            .interact_write("sessions.apply_session_compaction", move |conn| {
                let tx =
                    conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                // Next ordinal doubles as the supersede pointer: every
                // existing active row points at it, and the first new active
                // message lands there.
                let next_ordinal: i64 = tx.query_row(
                    "SELECT COALESCE(MAX(ordinal), -1) + 1 FROM session_messages WHERE session_id = ?1",
                    rusqlite::params![session_param],
                    |row| row.get(0),
                )?;

                tx.execute(
                    "UPDATE session_messages SET superseded_by = ?2 \
                     WHERE session_id = ?1 AND superseded_by IS NULL",
                    rusqlite::params![session_param, next_ordinal],
                )?;

                let now_us = super::time::to_us(chrono::Utc::now());
                // Multi-row INSERT, batched under SQLite's 999-bind limit.
                // 8 columns per row → 124 rows per batch leaves 7 spare;
                // typical Summarize emits ≤4 rows so this is one batch in
                // practice. Keeps the whole compaction inside one tx and
                // round-trip count constant (1) instead of O(new_active).
                const COLS_PER_ROW: usize = 8;
                const ROWS_PER_BATCH: usize = 999 / COLS_PER_ROW;
                for (chunk_idx, chunk) in prepared.chunks(ROWS_PER_BATCH).enumerate() {
                    // `compaction_inserted` is a literal `1` on every row this
                    // writes (reseeded system + summary head + re-injected
                    // recent turns) — all of it is machinery the chat DISPLAY
                    // reads hide, so the view renders the real conversation once
                    // from the still-present superseded originals. It is NOT a
                    // bound column, so `COLS_PER_ROW` stays the bind count.
                    let mut sql = String::from(
                        "INSERT INTO session_messages \
                         (session_id, ordinal, role, content, created_at, source, platform_msg_id, \
                          content_payload_hash, compaction_inserted) VALUES ",
                    );
                    let mut params: Vec<rusqlite::types::Value> =
                        Vec::with_capacity(chunk.len() * COLS_PER_ROW);
                    let mut fts: Vec<(i64, &str)> = Vec::new();
                    for (i, row) in chunk.iter().enumerate() {
                        if i > 0 {
                            sql.push_str(", ");
                        }
                        let p = i * COLS_PER_ROW;
                        sql.push_str(&format!(
                            "(?{}, ?{}, ?{}, ?{}, ?{}, ?{}, ?{}, ?{}, 1)",
                            p + 1,
                            p + 2,
                            p + 3,
                            p + 4,
                            p + 5,
                            p + 6,
                            p + 7,
                            p + 8
                        ));
                        let ordinal = next_ordinal + (chunk_idx * ROWS_PER_BATCH) as i64 + i as i64;
                        params.push(rusqlite::types::Value::Text(session_param.clone()));
                        params.push(rusqlite::types::Value::Integer(ordinal));
                        params.push(rusqlite::types::Value::Text(row.role.clone()));
                        row.content.persist(&tx)?;
                        params.push(rusqlite::types::Value::Text(row.content.inline.clone()));
                        params.push(rusqlite::types::Value::Integer(now_us));
                        params.push(rusqlite::types::Value::Text(row.source.clone()));
                        params.push(rusqlite::types::Value::Text(row.platform_msg_id.clone()));
                        params.push(match &row.content.hash {
                            Some(hash) => rusqlite::types::Value::Blob(hash.to_vec()),
                            None => rusqlite::types::Value::Null,
                        });
                        if let Some(segmented) = row.segmented.as_deref() {
                            fts.push((ordinal, segmented));
                        }
                    }
                    tx.execute(&sql, rusqlite::params_from_iter(params))?;
                    for (ordinal, segmented) in fts {
                        super::search::index_segmented(&tx, &session_param, ordinal, segmented)?;
                    }
                }

                // The `superseded_by` UPDATE above deliberately leaves
                // `message_fts` alone: pre-compaction originals stay indexed, or
                // search would go blind exactly where a session got long enough
                // to be worth searching. See `docs/search.md`.
                tx.commit()?;
                Ok(next_ordinal)
            })
            .await
    }

    async fn load_active_session_message_rows(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<ActiveMessageRow>> {
        let sid = session_id.as_str().to_string();
        self.pool
            .interact("sessions.load_active_session_message_rows", move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT session_id, ordinal, role, content, source, platform_msg_id \
                     FROM session_messages_read \
                     WHERE session_id = ?1 AND superseded_by IS NULL \
                     ORDER BY ordinal",
                )?;
                ACTIVE_MESSAGE.complete(stmt.query(rusqlite::params![sid])?)
            })
            .await
    }

    async fn latest_session_ordinal(&self, session_id: &SessionId) -> Result<Option<i64>> {
        let sid = session_id.as_str().to_string();
        self.pool
            .interact("sessions.latest_session_ordinal", move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT MAX(ordinal) FROM session_messages WHERE session_id = ?1",
                        rusqlite::params![sid],
                        |row| row.get::<_, Option<i64>>(0),
                    )
                    .optional()?
                    .flatten())
            })
            .await
    }

    async fn record_token_anchor(
        &self,
        session_id: &SessionId,
        anchor: NewTokenAnchor<'_>,
    ) -> Result<()> {
        let sid = session_id.as_str().to_string();
        let model_id = anchor.model_id.to_string();
        let as_i64 = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
        let actual_tokens = as_i64(anchor.actual_tokens);
        let message_count = as_i64(anchor.message_count);
        let request_overhead = as_i64(anchor.request_overhead);
        self.pool
            .interact_write("sessions.record_token_anchor", move |conn| {
                // A session with no rows has nothing to anchor: the MAX is
                // NULL there, and the EXISTS keeps the row's columns untouched
                // rather than writing an anchor that names no ordinal.
                conn.execute(
                    "UPDATE sessions \
                        SET token_anchor_model = ?2, \
                            token_anchor_tokens = ?3, \
                            token_anchor_message_count = ?4, \
                            token_anchor_request_overhead = ?5, \
                            token_anchor_through_ordinal = \
                                (SELECT MAX(ordinal) FROM session_messages WHERE session_id = ?1) \
                      WHERE id = ?1 \
                        AND EXISTS (SELECT 1 FROM session_messages WHERE session_id = ?1)",
                    rusqlite::params![
                        sid,
                        model_id,
                        actual_tokens,
                        message_count,
                        request_overhead
                    ],
                )?;
                Ok(())
            })
            .await
    }

    async fn load_token_anchor(&self, session_id: &SessionId) -> Result<Option<TokenAnchor>> {
        let sid = session_id.as_str().to_string();
        self.pool
            .interact("sessions.load_token_anchor", move |conn| {
                // The five columns are only ever written together, so the
                // model being NULL means no anchor was recorded.
                Ok(conn
                    .query_row(
                        "SELECT token_anchor_model, token_anchor_tokens, \
                                token_anchor_message_count, token_anchor_request_overhead, \
                                token_anchor_through_ordinal \
                           FROM sessions WHERE id = ?1 AND token_anchor_model IS NOT NULL",
                        rusqlite::params![sid],
                        |row| {
                            let count = |i| row.get::<_, i64>(i).map(|n| n.max(0) as usize);
                            Ok(TokenAnchor {
                                model_id: row.get("token_anchor_model")?,
                                actual_tokens: count("token_anchor_tokens")?,
                                message_count: count("token_anchor_message_count")?,
                                request_overhead: count("token_anchor_request_overhead")?,
                                through_ordinal: row.get("token_anchor_through_ordinal")?,
                            })
                        },
                    )
                    .optional()?)
            })
            .await
    }

    async fn active_index_of_ordinal(
        &self,
        session_id: &SessionId,
        ordinal: i64,
    ) -> Result<Option<usize>> {
        let sid = session_id.as_str().to_string();
        // Both sub-selects hit `idx_session_messages_active`
        // (`session_id, ordinal WHERE superseded_by IS NULL`), so this
        // is two index-only counts — the row content is never read.
        let (count, present) = self
            .pool
            .interact("sessions.active_index_of_ordinal", move |conn| {
                let row = conn
                    .query_row(
                        "SELECT \
                           (SELECT COUNT(*) FROM session_messages \
                            WHERE session_id = ?1 AND superseded_by IS NULL AND ordinal < ?2) AS count, \
                           EXISTS (SELECT 1 FROM session_messages \
                                   WHERE session_id = ?1 AND superseded_by IS NULL AND ordinal = ?2) AS present",
                        rusqlite::params![sid, ordinal],
                        |row| Ok((row.get::<_, i64>("count")?, row.get::<_, i64>("present")?)),
                    )
                    .optional()?
                    .ok_or_else(|| anyhow::anyhow!("active_index returned no rows"))?;
                Ok(row)
            })
            .await?;
        if present == 0 {
            return Ok(None);
        }
        Ok(Some(count as usize))
    }

    async fn count_active_messages(&self, session_id: &SessionId) -> Result<usize> {
        let sid = session_id.as_str().to_string();
        let count = self
            .pool
            .interact("sessions.count_active_messages", move |conn| {
                let count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM session_messages \
                         WHERE session_id = ?1 AND superseded_by IS NULL",
                        rusqlite::params![sid],
                        |row| row.get(0),
                    )
                    .optional()?
                    .ok_or_else(|| anyhow::anyhow!("count_active returned no rows"))?;
                Ok(count)
            })
            .await?;
        Ok(count as usize)
    }

    async fn display_message_at(
        &self,
        session_id: &SessionId,
        ordinal: i64,
    ) -> Result<Option<ChatMessage>> {
        let sid = session_id.as_str().to_owned();
        self.pool.interact("sessions.display_message_at", move |conn| {
            let mut stmt = conn.prepare(
                "SELECT session_id, role, content, source, platform_msg_id FROM session_messages_read
                 WHERE session_id = ?1 AND ordinal = ?2 AND compaction_inserted = 0",
            )?;
            message_rows(decode_message_row).optional(stmt.query(rusqlite::params![sid, ordinal])?)
        }).await
    }

    async fn load_active_session_messages_tail(
        &self,
        session_id: &SessionId,
        before_ordinal: Option<i64>,
        limit: usize,
    ) -> Result<Vec<(i64, DateTime<Utc>, baybo_model::ChatMessage)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let sid = session_id.as_str().to_string();
        // `before_ordinal IS NULL OR ordinal < before_ordinal` so a
        // single SQL string handles both the "fresh tail" and the
        // scroll-up "next page" calls. This is a DISPLAY read: it filters
        // `compaction_inserted = 0` (not `superseded_by IS NULL`) so the
        // chat view is the real conversation — the still-present superseded
        // originals render, the re-injected compaction copies are hidden.
        // The `(session_id, ordinal)` primary key orders the DESC+LIMIT
        // walk; the handful of hidden machinery rows per compaction are
        // skipped as they're read, so the LIMIT still bites the tail.
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut rows = self.pool
            .interact("sessions.load_active_session_messages_tail", move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT session_id, ordinal, role, content, source, created_at, platform_msg_id FROM session_messages_read \
                     WHERE session_id = ?1 AND compaction_inserted = 0 \
                       AND (?2 IS NULL OR ordinal < ?2) \
                     ORDER BY ordinal DESC \
                     LIMIT ?3",
                )?;
                TIMED_MESSAGE.complete(stmt.query(rusqlite::params![sid, before_ordinal, limit_i64])?)
            })
            .await?;
        rows.reverse();
        Ok(rows)
    }

    async fn load_active_session_messages_since(
        &self,
        session_id: &SessionId,
        after_ordinal: i64,
        limit: usize,
    ) -> Result<Vec<(i64, DateTime<Utc>, baybo_model::ChatMessage)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let sid = session_id.as_str().to_string();
        // Forward difference: rows with ordinal strictly greater than the
        // client's cursor, capped at `limit`. DISPLAY read (chat sync +
        // push preview), so it filters `compaction_inserted = 0` — a live
        // compaction's summary/re-injected machinery is never delivered to
        // the thread; only genuine post-compaction turns advance the view.
        // The `(session_id, ordinal)` key bites the front of the range so
        // older rows cost nothing.
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        self.pool
            .interact("sessions.load_active_session_messages_since", move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT session_id, ordinal, role, content, source, created_at, platform_msg_id FROM session_messages_read \
                     WHERE session_id = ?1 AND compaction_inserted = 0 \
                       AND ordinal > ?2 \
                     ORDER BY ordinal ASC \
                     LIMIT ?3",
                )?;
                TIMED_MESSAGE.complete(stmt.query(rusqlite::params![sid, after_ordinal, limit_i64])?)
            })
            .await
    }

    async fn compaction_boundaries(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<(i64, DateTime<Utc>)>> {
        let sid = session_id.as_str().to_string();
        // Each distinct `superseded_by` value is a compaction watermark;
        // its value is the ordinal of the summary head that compaction
        // wrote, so the head row itself carries the compaction time as
        // its `created_at`. Served by the `idx_session_messages_superseded`
        // partial index — reading only those head rows keeps this off the
        // transcript-content path entirely.
        let raw: Vec<(i64, i64)> = self
            .pool
            .interact("sessions.compaction_boundaries", move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT ordinal, created_at FROM session_messages \
                     WHERE session_id = ?1 AND ordinal IN ( \
                         SELECT DISTINCT superseded_by FROM session_messages \
                         WHERE session_id = ?1 AND superseded_by IS NOT NULL \
                     ) \
                     ORDER BY ordinal ASC",
                )?;
                let rows = stmt
                    .query_map(rusqlite::params![sid], |row| {
                        Ok((
                            row.get::<_, i64>("ordinal")?,
                            row.get::<_, i64>("created_at")?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await?;
        raw.into_iter()
            .map(|(ordinal, created_us)| {
                let at = super::time::from_us(created_us).ok_or_else(|| {
                    StorageError::Storage(format!(
                        "session_messages.created_at out of range: {created_us}"
                    ))
                })?;
                Ok((ordinal, at))
            })
            .collect()
    }

    async fn find_message_ordinal_by_platform_msg_id(
        &self,
        session_id: &SessionId,
        platform_msg_id: &str,
    ) -> Result<Option<i64>> {
        if platform_msg_id.is_empty() {
            // Empty is the "no idempotency key" opt-out on the write
            // side; matching it would return an arbitrary keyless row.
            return Ok(None);
        }
        let sid = session_id.as_str().to_string();
        let platform_msg_id = platform_msg_id.to_string();
        // No superseded filter: a compacted-away row still proves the
        // send was durably persisted, which is all the outbox needs.
        self.pool
            .interact(
                "sessions.find_message_ordinal_by_platform_msg_id",
                move |conn| {
                    Ok(conn
                        .query_row(
                            PLATFORM_MSG_ORDINAL_SQL,
                            rusqlite::params![sid, platform_msg_id],
                            |row| row.get::<_, i64>(0),
                        )
                        .optional()?)
                },
            )
            .await
    }

    async fn load_session_messages_with_supersede(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<StoredMessage>> {
        self.load_messages_with_supersede_impl(session_id, None)
            .await
    }

    async fn load_session_messages_with_supersede_since(
        &self,
        session_id: &SessionId,
        after_ordinal: i64,
    ) -> Result<Vec<StoredMessage>> {
        self.load_messages_with_supersede_impl(session_id, Some(after_ordinal))
            .await
    }

    async fn supersede_watermark(&self, session_id: &SessionId) -> Result<Option<i64>> {
        let sid = session_id.as_str().to_string();
        self.pool
            .interact("sessions.supersede_watermark", move |conn| {
                Ok(conn.query_row(
                    "SELECT MAX(superseded_by) FROM session_messages WHERE session_id = ?1",
                    rusqlite::params![sid],
                    |row| row.get::<_, Option<i64>>(0),
                )?)
            })
            .await
    }

    async fn session_created_times(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<DateTime<Utc>>> {
        let from_us = super::time::to_us(from);
        let to_us = super::time::to_us(to);
        let raw = self
            .pool
            .interact("sessions.session_created_times", move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT created_at FROM sessions WHERE created_at >= ?1 AND created_at < ?2",
                )?;
                let rows = stmt
                    .query_map(rusqlite::params![from_us, to_us], |row| {
                        row.get::<_, i64>(0)
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await?;
        raw.into_iter()
            .map(|us| {
                super::time::from_us(us).ok_or_else(|| {
                    StorageError::Internal(anyhow::anyhow!(
                        "sessions.created_at out of range: {us}"
                    ))
                })
            })
            .collect()
    }

    async fn dream_candidates(
        &self,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Result<Vec<DreamCandidate>> {
        let since_us = super::time::to_us(since);
        let until_us = super::time::to_us(until);
        let rows =
            self.pool
                .interact("sessions.dream_candidates", move |conn| {
                    // Two arms over disjoint session sets, so `UNION ALL` needs
                    // no dedup pass. `latest_ordinal` comes from a correlated
                    // MAX over the primary key, which sqlite answers from the
                    // index's right edge.
                    //
                    // `compaction_inserted = 0` in both: compaction appends
                    // copies of rows that are still present as originals, so
                    // counting them fakes activity and reading them would
                    // consolidate one exchange twice.
                    let mut stmt = conn.prepare(&format!(
                    "SELECT session_id, agent_id, title, last_at, human_msgs, read_from, latest \
                     FROM ( \
                       SELECT m.session_id AS session_id, s.agent_id AS agent_id, \
                              s.title AS title, MAX(m.created_at) AS last_at, \
                              COUNT(*) AS human_msgs, MIN(m.ordinal) AS read_from, \
                              (SELECT MAX(z.ordinal) FROM session_messages z \
                                WHERE z.session_id = m.session_id) AS latest \
                       FROM session_messages m \
                       JOIN sessions s ON s.id = m.session_id \
                       WHERE s.dreamed_through_ordinal IS NULL \
                         AND s.trigger_kind NOT IN (?3, ?4, ?5) \
                         AND m.created_at >= ?1 AND m.created_at < ?2 \
                         AND m.compaction_inserted = 0 \
                         AND m.source IN ({human_sources}) \
                       GROUP BY m.session_id \
                       UNION ALL \
                       SELECT m.session_id, s.agent_id, s.title, MAX(m.created_at), \
                              SUM(CASE WHEN m.source IN ({human_sources}) THEN 1 ELSE 0 END), \
                              MIN(m.ordinal), \
                              (SELECT MAX(z.ordinal) FROM session_messages z \
                                WHERE z.session_id = m.session_id) \
                       FROM session_messages m \
                       JOIN sessions s ON s.id = m.session_id \
                       WHERE s.dreamed_through_ordinal IS NOT NULL \
                         AND s.trigger_kind NOT IN (?3, ?4, ?5) \
                         AND m.ordinal > s.dreamed_through_ordinal \
                         AND m.compaction_inserted = 0 \
                       GROUP BY m.session_id \
                     ) \
                     ORDER BY last_at DESC", human_sources = HUMAN_SOURCES_SQL.as_str(),
                ))?;
                    let rows = stmt
                        .query_map(
                            rusqlite::params![
                                since_us,
                                until_us,
                                baybo_model::TriggerKind::Issue.as_str(),
                                baybo_model::TriggerKind::SuperAgentWork.as_str(),
                                baybo_model::TriggerKind::SuperAgentSession.as_str()
                            ],
                            |row| {
                                Ok((
                                    row.get::<_, String>("session_id")?,
                                    row.get::<_, Option<String>>("agent_id")?,
                                    row.get::<_, Option<String>>("title")?,
                                    row.get::<_, i64>("last_at")?,
                                    row.get::<_, i64>("human_msgs")?,
                                    row.get::<_, i64>("read_from")?,
                                    row.get::<_, i64>("latest")?,
                                ))
                            },
                        )?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    Ok(rows)
                })
                .await?;
        rows.into_iter()
            .map(
                |(sid, agent_id, title, last_us, human, read_from_ordinal, latest_ordinal)| {
                    let session_id = SessionId::from(sid);
                    let last_activity_at = super::time::from_us(last_us).ok_or_else(|| {
                        StorageError::Storage(format!(
                            "session_messages.created_at out of range: {last_us}"
                        ))
                    })?;
                    // A binding we cannot read means we do not know whose
                    // conversation this is. The dream pass decides which memory
                    // tree a conversation belongs to from exactly this field, so
                    // guessing would file somebody's conversation under another
                    // agent — drop the row instead.
                    let agent_id =
                        match decode_agent_id(&agent_id, &session_id, OnCorruptBinding::Fail) {
                            Ok(agent_id) => agent_id,
                            Err(e) => {
                                tracing::warn!(
                                    session_id = %session_id,
                                    "skipping session with an unreadable agent binding: {e}"
                                );
                                return Ok(None);
                            }
                        };
                    Ok(Some(DreamCandidate {
                        agent_id,
                        session_id,
                        title,
                        last_activity_at,
                        human_message_count: human,
                        read_from_ordinal,
                        latest_ordinal,
                    }))
                },
            )
            .collect::<Result<Vec<_>>>()
            .map(|rows| rows.into_iter().flatten().collect())
    }

    async fn set_dreamed_through_ordinal(
        &self,
        session_id: &SessionId,
        ordinal: i64,
    ) -> Result<bool> {
        let sid = session_id.as_str().to_string();
        self.pool
            .interact_write("sessions.set_dreamed_through_ordinal", move |conn| {
                // MAX-wins so a slow writer cannot rewind the cursor and
                // hand the same conversation to a later pass a second time.
                Ok(conn.execute(
                    "UPDATE sessions \
                     SET dreamed_through_ordinal = MAX(COALESCE(dreamed_through_ordinal, -1), ?2) \
                     WHERE id = ?1",
                    rusqlite::params![sid, ordinal],
                )? > 0)
            })
            .await
    }

    async fn last_user_messages(
        &self,
        session_ids: &[SessionId],
    ) -> Result<Vec<(SessionId, DateTime<Utc>, ChatMessage)>> {
        if session_ids.is_empty() {
            return Ok(Vec::new());
        }
        let keys: Vec<String> = session_ids.iter().map(|s| s.as_str().to_string()).collect();
        self.pool
            .interact("sessions.last_user_messages", move |conn| {
                let placeholders = super::in_placeholders(keys.len());
                let mut stmt = conn.prepare(&format!(
                    "SELECT session_id, created_at, role, content, source, platform_msg_id FROM ( \
                         SELECT session_id, created_at, role, content, source, platform_msg_id, \
                                ROW_NUMBER() OVER (PARTITION BY session_id ORDER BY ordinal DESC) rn \
                         FROM session_messages_read \
                         WHERE session_id IN ({placeholders}) AND compaction_inserted = 0 \
                           AND source IN ({human_sources}) \
                     ) WHERE rn = 1", human_sources = HUMAN_SOURCES_SQL.as_str(),
                ))?;
                LAST_USER_MESSAGE.list(stmt.query(rusqlite::params_from_iter(keys.iter()))?)
            })
            .await
    }

    async fn active_tails(
        &self,
        session_ids: &[SessionId],
        limit: usize,
    ) -> Result<Vec<(SessionId, i64, DateTime<Utc>, ChatMessage)>> {
        if session_ids.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        // `VALUES` keeps duplicates where `IN` folded them, and the join below
        // would then emit one copy of the tail per repeated id.
        let mut seen = std::collections::HashSet::new();
        let keys: Vec<String> = session_ids
            .iter()
            .filter(|s| seen.insert(s.as_str()))
            .map(|s| s.as_str().to_string())
            .collect();
        // The floor is the `limit`-th newest row, so it sits at OFFSET
        // `limit - 1`. The `limit == 0` early return above is what keeps that
        // subtraction in range.
        let floor_offset = (limit - 1) as i64;
        self.pool
            .interact("sessions.active_tails", move |conn| {
                let sql =
                    ACTIVE_TAILS_SQL.replace("{{ids}}", &super::values_placeholders(keys.len()));
                let mut stmt = conn.prepare(&sql)?;
                let params: Vec<rusqlite::types::Value> = keys
                    .iter()
                    .map(|k| rusqlite::types::Value::from(k.clone()))
                    .chain(std::iter::once(rusqlite::types::Value::from(floor_offset)))
                    .collect();
                SESSION_TAIL.complete(stmt.query(rusqlite::params_from_iter(params))?)
            })
            .await
    }

    async fn unread_scan(
        &self,
        session_ids: &[SessionId],
        limit: usize,
    ) -> Result<Vec<(SessionId, ChatMessage)>> {
        if session_ids.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let keys: Vec<String> = session_ids.iter().map(|s| s.as_str().to_string()).collect();
        let limit = limit as i64;
        self.pool
            .interact("sessions.unread_scan", move |conn| {
                let placeholders = super::in_placeholders(keys.len());
                let mut stmt = conn.prepare(&format!(
                    "SELECT session_id, role, content, source, platform_msg_id FROM ( \
                         SELECT sm.session_id, sm.role, sm.content, sm.source, sm.platform_msg_id, \
                                ROW_NUMBER() OVER (PARTITION BY sm.session_id ORDER BY sm.ordinal) rn \
                         FROM session_messages_read sm JOIN sessions s ON s.id = sm.session_id \
                         WHERE sm.session_id IN ({placeholders}) AND sm.compaction_inserted = 0 \
                           AND sm.ordinal > COALESCE(s.read_cursor, -1) \
                     ) WHERE rn <= ? ORDER BY session_id"
                ))?;
                let params: Vec<rusqlite::types::Value> = keys
                    .iter()
                    .map(|k| rusqlite::types::Value::from(k.clone()))
                    .chain(std::iter::once(rusqlite::types::Value::from(limit)))
                    .collect();
                UNREAD_MESSAGE.complete(stmt.query(rusqlite::params_from_iter(params))?)
            })
            .await
    }

    async fn session_titles(
        &self,
        session_ids: &[SessionId],
    ) -> Result<Vec<(SessionId, Option<String>)>> {
        if session_ids.is_empty() {
            return Ok(Vec::new());
        }
        let keys: Vec<String> = session_ids.iter().map(|s| s.as_str().to_string()).collect();
        self.pool
            .interact("sessions.session_titles", move |conn| {
                let placeholders = super::in_placeholders(keys.len());
                let mut stmt = conn.prepare(&format!(
                    "SELECT id, title FROM sessions WHERE id IN ({placeholders})"
                ))?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(keys.iter()), |row| {
                        Ok((
                            SessionId::from(row.get::<_, String>("id")?),
                            row.get::<_, Option<String>>("title")?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await
    }

    async fn session_routes(
        &self,
        session_ids: &[SessionId],
    ) -> Result<Vec<(SessionId, ChannelType, TriggerKind)>> {
        if session_ids.is_empty() {
            return Ok(Vec::new());
        }
        let keys: Vec<String> = session_ids.iter().map(|s| s.as_str().to_string()).collect();
        self.pool
            .interact("sessions.session_routes", move |conn| {
                let placeholders = super::in_placeholders(keys.len());
                let mut stmt = conn.prepare(&format!(
                    "SELECT id, channel, trigger_kind FROM sessions \
                     WHERE id IN ({placeholders}) AND channel IS NOT NULL"
                ))?;
                RowDecoder {
                    table: "sessions",
                    key: "id",
                    decode: |row| {
                        Ok((
                            SessionId::from(row.get_ref("id")?.as_str()?),
                            ChannelType::from(row.get_ref("channel")?.as_str()?),
                            data::trigger_kind(row.get_ref("trigger_kind")?.as_str()?)?,
                        ))
                    },
                }
                .complete(stmt.query(rusqlite::params_from_iter(keys.iter()))?)
            })
            .await
    }

    async fn touch_last_active(&self, session_id: &SessionId, now: DateTime<Utc>) -> Result<bool> {
        let sid = session_id.as_str().to_string();
        let now_us = super::time::to_us(now);
        let remainder = super::time::subus_ns(now);
        let affected = self
            .pool
            .interact_write("sessions.touch_last_active", move |conn| {
                Ok(conn.execute(
                    "UPDATE sessions \
                     SET last_active = ?2, last_active_subus_ns = ?3 \
                     WHERE id = ?1",
                    rusqlite::params![sid, now_us, remainder],
                )?)
            })
            .await?;
        Ok(affected > 0)
    }

    async fn count_sessions(&self) -> Result<usize> {
        self.pool
            .interact("sessions.count_sessions", move |conn| {
                let n: i64 =
                    conn.query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))?;
                Ok(n as usize)
            })
            .await
    }
}

impl SqliteSessionStore {
    async fn list_control_events_impl(
        &self,
        session_id: &SessionId,
        anchor_range: Option<(i64, i64)>,
    ) -> Result<Vec<ControlEvent>> {
        let sid = session_id.as_str().to_string();
        // `i64::MIN..=i64::MAX` bounds make the unfiltered case the
        // same statement — the `(session_id, seq)` PK confines both to
        // one session partition.
        let (lower, upper) = anchor_range.unwrap_or((i64::MIN, i64::MAX));
        self.pool
            .interact("sessions.list_control_events", move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT seq, after_ordinal, kind, text, created_at, platform_msg_id \
                     FROM session_control_events \
                     WHERE session_id = ?1 AND after_ordinal >= ?2 AND after_ordinal <= ?3 \
                     ORDER BY seq",
                )?;
                let event = RowDecoder {
                    table: "session_control_events",
                    key: "seq",
                    decode: |row| {
                        Ok(ControlEvent {
                            seq: row.get("seq")?,
                            after_ordinal: row.get("after_ordinal")?,
                            kind: row
                                .get::<_, String>("kind")?
                                .parse::<ControlEventKind>()
                                .map_err(anyhow::Error::msg)?,
                            text: row.get("text")?,
                            created_at: super::time::from_us(row.get("created_at")?)
                                .ok_or_else(|| anyhow::anyhow!("created_at out of range"))?,
                            platform_msg_id: row.get("platform_msg_id")?,
                        })
                    },
                };
                event.complete(stmt.query(rusqlite::params![sid, lower, upper])?)
            })
            .await
    }

    async fn load_messages_with_supersede_impl(
        &self,
        session_id: &SessionId,
        after_ordinal: Option<i64>,
    ) -> Result<Vec<StoredMessage>> {
        let sid = session_id.as_str().to_string();
        self.pool
            .interact("sessions.load_session_messages_with_supersede", move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT session_id, ordinal, superseded_by, role, content, created_at, source, platform_msg_id, compaction_inserted \
                     FROM session_messages_read \
                     WHERE session_id = ?1 AND ordinal > ?2 ORDER BY ordinal",
                )?;
                STORED_MESSAGE.complete(stmt.query(rusqlite::params![sid, after_ordinal.unwrap_or(i64::MIN)])?)
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use baybo_model::{ChannelType, CronTrigger, IssueTrigger, SessionState, TriggerSource, User};

    fn make_root_session(id: &str) -> Session {
        let id = SessionId::from(id);
        Session {
            id: id.clone(),
            user: User {
                id: "u1".to_string(),
                name: Some("Test".to_string()),
                channel: ChannelType::tui(),
            },
            channel: ChannelType::tui(),
            created_at: Utc::now(),
            last_active: Utc::now(),
            state: SessionState::default(),
            root_session_id: id,
            trigger: TriggerSource::User,
            lineage: None,
            hidden: false,
            pinned: false,
            archived: false,
            folder_id: None,
            title: None,
        }
    }

    #[test]
    fn stored_trigger_matches_wire_fields_without_the_tag() {
        let project_id = baybo_model::ProjectId::parse("01JCONTRACT").unwrap();
        let mut session = make_root_session("trigger");
        for trigger in [
            TriggerSource::SuperAgentWork {
                work_id: baybo_model::WorkId::new(),
            },
            TriggerSource::User,
            TriggerSource::Cron(CronTrigger {
                cron_job_id: "job".into(),
                origin_session_id: None,
                conversation: false,
                job_title: None,
                project_id: None,
            }),
            TriggerSource::Cron(CronTrigger {
                cron_job_id: "job".into(),
                origin_session_id: Some(SessionId::from("origin")),
                conversation: true,
                job_title: Some("title".into()),
                project_id: Some(project_id.clone()),
            }),
            TriggerSource::Issue(IssueTrigger {
                project_id,
                issue_id: baybo_model::IssueId::generate(),
                number: 42,
            }),
        ] {
            session.trigger = trigger;
            let (kind, json) = data::encode(&session).unwrap();
            let mut expected = serde_json::to_value(&session.trigger).unwrap();
            assert_eq!(
                expected.as_object_mut().unwrap().remove("kind").unwrap(),
                kind
            );
            let data: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(data["trigger"], expected);
        }
    }

    /// Run one raw statement against the pool (test-only schema surgery /
    /// hand-written rows the store's own API can't produce).
    async fn exec(pool: &SqlitePool, sql: &'static str, params: Vec<rusqlite::types::Value>) {
        pool.interact_write("test.exec", move |conn| {
            conn.execute(sql, rusqlite::params_from_iter(params.iter()))?;
            Ok(())
        })
        .await
        .unwrap();
    }

    fn text_value(s: &str) -> rusqlite::types::Value {
        rusqlite::types::Value::Text(s.to_string())
    }

    /// The anchor names the rows that existed when it was written: a later
    /// row is outside it, a rewrite replaces it, a session with no rows has
    /// nothing to anchor, and a full `save` of the session leaves it alone.
    #[tokio::test]
    async fn token_anchor_is_stamped_with_the_newest_ordinal_and_replaced() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);
        let s = make_root_session("cli-anchor");
        store.save(&s).await.unwrap();

        store
            .record_token_anchor(
                &s.id,
                NewTokenAnchor {
                    model_id: "gpt-x",
                    actual_tokens: 1_234,
                    message_count: 1,
                    request_overhead: 7,
                },
            )
            .await
            .unwrap();
        assert_eq!(store.load_token_anchor(&s.id).await.unwrap(), None);

        for text in ["one", "two"] {
            store
                .append_session_message(
                    &s.id,
                    &ChatMessage::user(vec![baybo_model::ContentBlock::Text(text.into())]),
                )
                .await
                .unwrap();
        }
        store
            .record_token_anchor(
                &s.id,
                NewTokenAnchor {
                    model_id: "gpt-x",
                    actual_tokens: 1_234,
                    message_count: 2,
                    request_overhead: 7,
                },
            )
            .await
            .unwrap();
        store
            .append_session_message(
                &s.id,
                &ChatMessage::user(vec![baybo_model::ContentBlock::Text("three".into())]),
            )
            .await
            .unwrap();
        assert_eq!(
            store.load_token_anchor(&s.id).await.unwrap(),
            Some(TokenAnchor {
                model_id: "gpt-x".into(),
                actual_tokens: 1_234,
                message_count: 2,
                request_overhead: 7,
                through_ordinal: 1,
            })
        );

        store
            .record_token_anchor(
                &s.id,
                NewTokenAnchor {
                    model_id: "gpt-y",
                    actual_tokens: 9_000,
                    message_count: 3,
                    request_overhead: 7,
                },
            )
            .await
            .unwrap();
        let replaced = store.load_token_anchor(&s.id).await.unwrap().unwrap();
        assert_eq!(
            (
                replaced.model_id.as_str(),
                replaced.actual_tokens,
                replaced.through_ordinal
            ),
            ("gpt-y", 9_000, 2)
        );

        store.save(&s).await.unwrap();
        assert_eq!(
            store.load_token_anchor(&s.id).await.unwrap(),
            Some(replaced)
        );
    }

    #[tokio::test]
    async fn round_trip_session() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);
        let s = make_root_session("cli-1");
        store.save(&s).await.unwrap();

        let loaded = store.get(&s.id).await.unwrap().unwrap();
        assert_eq!(loaded.id, s.id);
        assert_eq!(loaded.root_session_id, s.id);
    }

    /// `sessions.project_id` is `json_extract(data, '$.trigger.project_id')`
    /// — a SQL literal standing on `baybo_model::TriggerSource`'s serde
    /// output, which lives in another crate and answers to no schema gate.
    /// Rename that field, flatten the enum, or add a `rename` attribute and
    /// the column silently reads NULL: every board's burn and both of its
    /// ceilings quietly go to zero with nothing red anywhere. Hence the real
    /// writer rather than a hand-written blob — hand-written JSON in a test
    /// is the one thing that cannot catch this.
    #[tokio::test]
    async fn the_board_column_reads_the_trigger_the_model_actually_serialises() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool.clone());

        let project_id = baybo_model::ProjectId::parse("01JCONTRACT").unwrap();
        let mut on_a_card = make_root_session("issue-1");
        on_a_card.trigger = TriggerSource::Issue(IssueTrigger {
            project_id: project_id.clone(),
            issue_id: baybo_model::IssueId::generate(),
            number: 7,
        });
        store.save(&on_a_card).await.unwrap();

        let mut swept = make_root_session("cron-1");
        swept.trigger = TriggerSource::Cron(CronTrigger {
            cron_job_id: "j1".to_owned(),
            origin_session_id: None,
            conversation: false,
            job_title: None,
            project_id: Some(project_id.clone()),
        });
        store.save(&swept).await.unwrap();

        store.save(&make_root_session("chat-1")).await.unwrap();

        let expected = project_id.as_str().to_owned();
        pool.interact("test.assert_board_column", move |conn| {
            let mut stmt = conn.prepare("SELECT id, project_id FROM sessions ORDER BY id")?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            assert_eq!(
                rows,
                vec![
                    ("chat-1".to_owned(), None),
                    ("cron-1".to_owned(), Some(expected.clone())),
                    ("issue-1".to_owned(), Some(expected)),
                ],
                "both board-bearing triggers must land at the same JSON path"
            );
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn control_events_round_trip_seq_kind_and_micros() {
        use baybo_model::ControlEventKind;

        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);
        let s = make_root_session("ctl-1");
        store.save(&s).await.unwrap();

        // Sub-second precision down to the microsecond, to prove `created_at`
        // survives the µs-granular column round-trip exactly.
        let at = DateTime::from_timestamp_micros(1_700_000_000_123_456).expect("valid timestamp");

        // `seq` is assigned monotonically from 0, per session. The Command echo
        // carries the send's `platform_msg_id`; notices carry none.
        let s0 = store
            .append_control_event(&s.id, -1, ControlEventKind::Command, "/stop", at, "pm-42")
            .await
            .unwrap();
        let s1 = store
            .append_control_event(&s.id, 7, ControlEventKind::NoticeInfo, "Stopped", at, "")
            .await
            .unwrap();
        let s2 = store
            .append_control_event(&s.id, 7, ControlEventKind::NoticeError, "boom", at, "")
            .await
            .unwrap();
        assert_eq!((s0, s1, s2), (0, 1, 2));

        let events = store.list_control_events(&s.id).await.unwrap();
        assert_eq!(events.len(), 3);

        // Ordered by seq; kind strings parse back to the typed enum; anchors,
        // text, the microsecond timestamp and the command's platform_msg_id all
        // preserved.
        assert_eq!(events[0].seq, 0);
        assert_eq!(events[0].after_ordinal, -1);
        assert_eq!(events[0].kind, ControlEventKind::Command);
        assert_eq!(events[0].text, "/stop");
        assert_eq!(events[0].created_at, at);
        assert_eq!(events[0].platform_msg_id, "pm-42");
        assert_eq!(events[1].kind, ControlEventKind::NoticeInfo);
        assert_eq!(events[1].after_ordinal, 7);
        assert_eq!(events[1].platform_msg_id, "", "a notice carries no msg id");
        assert_eq!(events[2].kind, ControlEventKind::NoticeError);
        assert_eq!(events[2].text, "boom");

        // A different session keeps its own independent seq space.
        let other = make_root_session("ctl-2");
        store.save(&other).await.unwrap();
        let o0 = store
            .append_control_event(&other.id, 0, ControlEventKind::NoticeWarn, "warn", at, "")
            .await
            .unwrap();
        assert_eq!(o0, 0, "seq is per-session, not global");
        assert_eq!(store.list_control_events(&s.id).await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn corrupt_message_fails_the_whole_transcript_and_cursor_page() {
        let dir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(dir.path().join("test.db")).await.unwrap();
        let store = SqliteSessionStore::new(pool.clone());
        let session = make_root_session("history");
        store.save(&session).await.unwrap();
        for value in ["first", "middle", "last"] {
            store
                .append_session_message(
                    &session.id,
                    &ChatMessage::user(vec![baybo_model::ContentBlock::Text(value.into())]),
                )
                .await
                .unwrap();
        }
        pool.interact_write("test.break_message", |conn| {
            conn.execute(
                "UPDATE session_messages SET content = '{' WHERE ordinal = 1",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        let history = store
            .load_active_session_message_rows(&session.id)
            .await
            .unwrap_err();
        let page = store
            .load_active_session_messages_since(&session.id, -1, 5)
            .await
            .unwrap_err();
        assert!(
            store
                .display_message_at(&session.id, 0)
                .await
                .unwrap()
                .is_some()
        );
        assert!(store.display_message_at(&session.id, 1).await.is_err());
        for err in [history, page] {
            assert!(
                matches!(err, StorageError::Corrupt { table: "session_messages", key, .. } if key == "history")
            );
        }
        assert_eq!(store.count_active_messages(&session.id).await.unwrap(), 3);
    }

    #[tokio::test]
    async fn list_all_skips_undeserializable_row() {
        // A bad row can carry a `lineage.kind` this build doesn't know.
        // `list_all` must skip that one row (log + continue) and still
        // return every good session, rather than erroring the whole listing
        // and 500-ing the CLI picker / web UI.
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);

        let good = make_root_session("good-1");
        store.save(&good).await.unwrap();

        let bad = make_root_session("bad-lineage");
        store.save(&bad).await.unwrap();
        exec(
            &store.pool,
            "UPDATE sessions SET lineage_kind = 'unknown', parent_session_id = 'good-1',
             parent_turn_id = ?1 WHERE id = 'bad-lineage'",
            vec![text_value(&baybo_model::TurnId::new().to_string())],
        )
        .await;
        assert!(matches!(
            store.get(&bad.id).await,
            Err(StorageError::Corrupt { .. })
        ));

        let listed = store.list_all().await.unwrap();
        let ids: Vec<&str> = listed.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["good-1"],
            "row with unknown lineage kind is skipped"
        );
    }

    #[tokio::test]
    async fn list_expired_filters_by_last_active() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);
        let mut old = make_root_session("old");
        old.last_active = Utc::now() - chrono::Duration::hours(2);
        store.save(&old).await.unwrap();
        let new = make_root_session("new");
        store.save(&new).await.unwrap();

        let cutoff = Utc::now() - chrono::Duration::hours(1);
        let expired = store.list_expired(cutoff).await.unwrap();
        assert_eq!(expired, vec![SessionId::from("old")]);
    }

    #[tokio::test]
    async fn list_by_channel_pushes_predicate_into_sql() {
        // Mixed-channel fixture: two http sessions, one telegram. The
        // chat REST surface only wants http; the push-down keeps
        // telegram rows out of the sqlite round-trip entirely so a
        // gateway hosting thousands of bot sessions doesn't pay an
        // O(all-sessions) cost on every chat-list refresh.
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);

        let mut http_a = make_root_session("http-a");
        http_a.channel = ChannelType::owner();
        store.save(&http_a).await.unwrap();

        let mut tg = make_root_session("tg-1");
        tg.channel = ChannelType::telegram();
        store.save(&tg).await.unwrap();

        let mut http_b = make_root_session("http-b");
        http_b.channel = ChannelType::owner();
        store.save(&http_b).await.unwrap();

        let http = store.list_by_channel(&ChannelType::owner()).await.unwrap();
        let http_ids: Vec<&str> = http.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(http_ids.len(), 2);
        assert!(http_ids.contains(&"http-a"));
        assert!(http_ids.contains(&"http-b"));
        assert!(!http_ids.contains(&"tg-1"));

        let telegram = store
            .list_by_channel(&ChannelType::telegram())
            .await
            .unwrap();
        assert_eq!(telegram.len(), 1);
        assert_eq!(telegram[0].id.as_str(), "tg-1");

        // A channel with no rows comes back empty, not as an error.
        let empty = store.list_by_channel(&ChannelType::weixin()).await.unwrap();
        assert!(empty.is_empty());
    }

    #[tokio::test]
    async fn list_awaiting_cron_reports_returns_only_sessions_owed_a_report() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);

        let cron_fire = |id: &str| {
            let mut session = make_root_session(id);
            session.trigger = TriggerSource::Cron(CronTrigger {
                cron_job_id: "cj-1".into(),
                origin_session_id: None,
                conversation: true,
                job_title: None,
                project_id: None,
            });
            session
        };

        let mut owed = cron_fire("owed");
        owed.state
            .background_notifications
            .expect_cron_reports(vec!["bg-1".into()]);
        store.save(&owed).await.unwrap();

        let mut settled = cron_fire("settled");
        settled
            .state
            .background_notifications
            .expect_cron_reports(vec!["bg-2".into()]);
        settled
            .state
            .background_notifications
            .settle_cron_report(&"bg-2".into());
        store.save(&settled).await.unwrap();

        store.save(&make_root_session("plain")).await.unwrap();

        let listed = store.list_awaiting_cron_reports().await.unwrap();
        let ids: Vec<&str> = listed.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["owed"]);
    }

    #[tokio::test]
    async fn list_by_channel_reflects_hidden_column() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);

        let mut s = make_root_session("hide-me");
        s.channel = ChannelType::owner();
        store.save(&s).await.unwrap();
        assert!(store.set_hidden(&s.id, true).await.unwrap());

        let listed = store.list_by_channel(&ChannelType::owner()).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].hidden, "hidden flag must reflect the column");
    }

    #[tokio::test]
    async fn touch_preserves_exact_time_without_writing_data() {
        let dir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(dir.path().join("test.db")).await.unwrap();
        let store = SqliteSessionStore::new(pool);
        let s = make_root_session("touch-me");
        store.save(&s).await.unwrap();
        exec(
            &store.pool,
            "CREATE TRIGGER reject_data_write BEFORE UPDATE OF data ON sessions
             BEGIN SELECT RAISE(ABORT, 'unexpected session rewrite'); END",
            vec![],
        )
        .await;
        let later = DateTime::from_timestamp(2_000_000_000, 123_456_789).unwrap();
        assert!(store.touch_last_active(&s.id, later).await.unwrap());
        assert!(
            !store
                .touch_last_active(&SessionId::from("missing"), later)
                .await
                .unwrap()
        );
        assert_eq!(store.get(&s.id).await.unwrap().unwrap().last_active, later);
        assert_eq!(store.list_all().await.unwrap()[0].last_active, later);
    }

    #[tokio::test]
    async fn session_columns_and_payload_round_trip_without_overlap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let store = SqliteSessionStore::new(SqlitePool::open(&path).await.unwrap());
        let mut s = make_root_session("child");
        s.channel = ChannelType::owner();
        s.created_at = DateTime::from_timestamp(1_700_000_000, 987_654_321).unwrap();
        s.last_active = s.created_at + chrono::Duration::nanoseconds(17);
        s.root_session_id = SessionId::from("root");
        s.lineage = Some(baybo_model::Lineage {
            parent_session_id: SessionId::from("parent"),
            parent_turn_id: baybo_model::TurnId::new(),
            parent_span_id: Some(baybo_model::SpanId::new()),
            kind: LineageKind::Subagent,
        });
        s.state.agent_id = Some(AgentProfileId::parse("01JAGENT").unwrap());
        s.state.agent_framework = Some(AgentFramework::Baybo);
        s.state.tool_allowlist = Some(vec![]);
        s.state.subagent_type = Some("review".into());
        s.state.extra.insert("x".into(), serde_json::json!([1, 2]));
        s.state
            .approved_resources
            .push(baybo_model::ApprovedResource::ExecCommand {
                command: "cargo".into(),
            });
        store.save(&s).await.unwrap();
        store.set_title(&s.id, Some("Title")).await.unwrap();
        store
            .set_last_llm(&s.id, Some(&LlmEntryName::from("provider")))
            .await
            .unwrap();
        store.set_last_model(&s.id, Some("model")).await.unwrap();
        store.set_last_effort(&s.id, Some("high")).await.unwrap();
        store
            .set_folder(&s.id, Some(&FolderId::from("folder")))
            .await
            .unwrap();
        s.title = Some("Title".into());
        s.state.last_llm = Some(LlmEntryName::from("provider"));
        s.state.last_model = Some("model".into());
        s.state.last_effort = Some("high".into());
        s.folder_id = Some(FolderId::from("folder"));
        store.save(&s).await.unwrap();
        let raw = store
            .pool
            .interact("test.data", |conn| {
                Ok(conn.query_row("SELECT data FROM sessions", [], |r| r.get::<_, String>(0))?)
            })
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&raw).unwrap(),
            serde_json::json!({
                "user": s.user, "trigger": {},
                "state": {"tool_allowlist": [], "subagent_type":"review", "extra":{"x":[1,2]},
                    "approved_resources":s.state.approved_resources}
            })
        );
        drop(store);
        let reopened = SqliteSessionStore::new(SqlitePool::open(&path).await.unwrap());
        let session = reopened.get(&s.id).await.unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(session).unwrap(),
            serde_json::to_value(s).unwrap()
        );
    }

    #[tokio::test]
    async fn save_does_not_clobber_hidden_set_by_set_hidden() {
        // A background-subagent persist saves the actor's in-memory
        // `Session` (hidden=false) AFTER the user hid the conversation
        // via `set_hidden`. `save` must not rewrite the flat `hidden`
        // column, or it would silently un-hide the row.
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);

        let s = make_root_session("hide-then-save");
        store.save(&s).await.unwrap();
        assert!(store.set_hidden(&s.id, true).await.unwrap());

        // Re-save the stale in-memory copy (still hidden=false).
        store.save(&s).await.unwrap();

        let loaded = store.get(&s.id).await.unwrap().expect("row present");
        assert!(
            loaded.hidden,
            "save must preserve the hidden column owned by set_hidden"
        );
    }

    #[tokio::test]
    async fn save_does_not_clobber_last_llm_set_by_set_last_llm() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);

        let s = make_root_session("pin-then-save");
        store.save(&s).await.unwrap();
        assert!(
            store
                .set_last_llm(&s.id, Some(&baybo_model::LlmEntryName::from("claude-opus")))
                .await
                .unwrap()
        );

        store.save(&s).await.unwrap();

        let loaded = store.get(&s.id).await.unwrap().expect("row present");
        assert_eq!(
            loaded.state.last_llm,
            Some(baybo_model::LlmEntryName::from("claude-opus")),
            "save must preserve the last_llm column owned by set_last_llm"
        );

        // Clearing pins back to default-llm (NULL column → None).
        assert!(store.set_last_llm(&s.id, None).await.unwrap());
        let cleared = store.get(&s.id).await.unwrap().expect("row present");
        assert_eq!(cleared.state.last_llm, None);
    }

    #[tokio::test]
    async fn the_agent_binding_is_seeded_once_and_then_unwritable() {
        // The binding decides soul, skills and memory partition, so it must
        // be fixed for the session's life. There is no setter; the guarantee
        // is that `save`'s DO UPDATE omits both columns, so even a save that
        // carries a DIFFERENT binding cannot move it.
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);

        let bound = AgentProfileId::parse("01JAGENT").unwrap();
        let mut s = make_root_session("bound-session");
        s.state.agent_id = Some(bound.clone());
        s.state.agent_framework = Some(AgentFramework::Baybo);
        store.save(&s).await.unwrap();

        let loaded = store.get(&s.id).await.unwrap().expect("row present");
        assert_eq!(loaded.state.agent_id, Some(bound.clone()));
        assert_eq!(loaded.state.agent_framework, Some(AgentFramework::Baybo));

        // A later save carrying a different (or absent) binding must not
        // move the columns.
        let mut rebind = s.clone();
        rebind.state.agent_id = Some(AgentProfileId::parse("01JOTHER").unwrap());
        rebind.state.agent_framework = Some(AgentFramework::Claude);
        store.save(&rebind).await.unwrap();
        let mut unbind = s.clone();
        unbind.state.agent_id = None;
        unbind.state.agent_framework = None;
        store.save(&unbind).await.unwrap();

        let after = store.get(&s.id).await.unwrap().expect("row present");
        assert_eq!(
            after.state.agent_id,
            Some(bound),
            "the binding must survive every later save"
        );
        assert_eq!(after.state.agent_framework, Some(AgentFramework::Baybo));
    }

    #[tokio::test]
    async fn an_unbound_session_reads_as_the_builtin() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);

        // Every pre-binding row, and every channel/TUI session.
        let s = make_root_session("unbound");
        store.save(&s).await.unwrap();
        let loaded = store.get(&s.id).await.unwrap().expect("row present");
        assert_eq!(loaded.state.agent_id, None);
        assert_eq!(
            loaded.state.agent_id_or_builtin(),
            AgentProfileId::builtin(),
            "NULL is the built-in, which is the partition old memories live in"
        );
    }

    /// The two readers of a damaged binding answer differently on purpose.
    ///
    /// `get` is what hydration uses, and a binding it cannot parse means the
    /// session's persona, skills and **memory partition** are unknown —
    /// running it as the built-in would put its writes somewhere they do not
    /// belong, with nothing on screen to say so. Listing is display, and a
    /// session row is user-facing core data: hiding the conversation, or
    /// failing the whole list, would turn a damaged column into an outage.
    #[tokio::test]
    async fn a_corrupt_binding_fails_hydration_but_still_lists() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool.clone());

        let s = make_root_session("corrupt-binding");
        store.save(&s).await.unwrap();
        let sid = s.id.as_str().to_string();
        pool.interact_write("test.corrupt", move |conn| {
            conn.execute(
                "UPDATE sessions SET agent_id = ?2, agent_framework = ?3 WHERE id = ?1",
                rusqlite::params![sid, "../escape", "borked"],
            )?;
            Ok(())
        })
        .await
        .unwrap();

        let err = store
            .get(&s.id)
            .await
            .expect_err("hydration must refuse a binding it cannot parse");
        assert!(
            err.to_string().contains("memory partition"),
            "the error must say what refusing protects: {err}"
        );
        assert_eq!(
            store.list_all().await.unwrap().len(),
            1,
            "the conversation stays in the user's list"
        );
    }

    #[test]
    fn fresh_platform_msg_id_does_not_walk_the_session() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::sqlite::init_db(&mut conn).unwrap();
        let rows = conn.execute(
            r#"WITH RECURSIVE seq(n) AS (
                   VALUES(0) UNION ALL SELECT n + 1 FROM seq WHERE n < 1023
               )
               INSERT INTO session_messages(session_id, ordinal, role, content, created_at, platform_msg_id)
               SELECT 'chat', n, 'user', '[]', n, 'old-' || n FROM seq"#,
            [],
        ).unwrap();
        let mut stmt = conn.prepare(PLATFORM_MSG_ORDINAL_SQL).unwrap();
        let found = stmt.exists(["chat", "new"]).unwrap();
        assert!(!found);
        // Count SQLite instructions instead of timing a warm or cold cache.
        let steps = stmt.get_status(rusqlite::StatementStatus::VmStep);
        assert!((steps as usize) < rows, "{steps} VM steps for {rows} rows");
    }

    #[tokio::test]
    async fn message_platform_msg_id_round_trips() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);
        let session = make_root_session("platform-msg-id");
        store.save(&session).await.unwrap();

        let msg = baybo_model::ChatMessage::user(vec![baybo_model::ContentBlock::Text(
            "from device".into(),
        )])
        .with_platform_msg_id("device-msg-1");
        store
            .append_session_message(&session.id, &msg)
            .await
            .unwrap();
        let loaded = store
            .load_active_session_messages(&session.id)
            .await
            .unwrap();
        assert_eq!(loaded[0].platform_msg_id(), "device-msg-1");
    }

    #[tokio::test]
    async fn source_event_append_is_idempotent_across_compaction() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);
        let session = make_root_session("source-event");
        store.save(&session).await.unwrap();

        let original =
            baybo_model::ChatMessage::cron_notification(vec![baybo_model::ContentBlock::Text(
                "original".into(),
            )]);
        let replay =
            baybo_model::ChatMessage::cron_notification(vec![baybo_model::ContentBlock::Text(
                "must not replace original".into(),
            )]);
        assert_eq!(
            store
                .append_session_message_idempotent(&session.id, "cron:execution-1", &original)
                .await
                .unwrap(),
            SessionMessageAppendOutcome::Inserted { ordinal: 0 }
        );
        assert_eq!(
            store
                .append_session_message_idempotent(&session.id, "cron:execution-1", &replay)
                .await
                .unwrap(),
            SessionMessageAppendOutcome::Existing { ordinal: 0 }
        );

        store
            .apply_session_compaction(
                &session.id,
                &[baybo_model::ChatMessage::system(vec![
                    baybo_model::ContentBlock::Text("summary".into()),
                ])],
            )
            .await
            .unwrap();
        assert_eq!(
            store
                .append_session_message_idempotent(&session.id, "cron:execution-1", &replay)
                .await
                .unwrap(),
            SessionMessageAppendOutcome::Existing { ordinal: 0 },
            "superseding a row must not release its source-event key"
        );

        let rows = store
            .load_session_messages_with_supersede(&session.id)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2, "one source row plus one compacted row");
        assert_eq!(rows[0].message.content, original.content);
    }
    #[tokio::test]
    async fn save_does_not_clobber_pinned_set_by_set_pinned() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);

        let s = make_root_session("pin-then-save");
        store.save(&s).await.unwrap();
        assert!(store.set_pinned(&s.id, true).await.unwrap());

        // Re-save the stale in-memory copy (still pinned=false).
        store.save(&s).await.unwrap();

        let loaded = store.get(&s.id).await.unwrap().expect("row present");
        assert!(
            loaded.pinned,
            "save must preserve the pinned column owned by set_pinned"
        );

        // Unpin clears it back.
        assert!(store.set_pinned(&s.id, false).await.unwrap());
        let cleared = store.get(&s.id).await.unwrap().expect("row present");
        assert!(!cleared.pinned);
    }

    #[tokio::test]
    async fn list_by_channel_reflects_pinned_column() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);

        let mut s = make_root_session("pin-list");
        s.channel = ChannelType::owner();
        store.save(&s).await.unwrap();
        assert!(store.set_pinned(&s.id, true).await.unwrap());

        let listed = store.list_by_channel(&ChannelType::owner()).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert!(
            listed[0].pinned,
            "pinned must reflect the column in list projections"
        );
    }

    #[tokio::test]
    async fn list_by_channel_reflects_last_llm_column() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);

        let mut s = make_root_session("pin-list");
        s.channel = ChannelType::owner();
        store.save(&s).await.unwrap();
        assert!(
            store
                .set_last_llm(&s.id, Some(&baybo_model::LlmEntryName::from("gpt-4o")))
                .await
                .unwrap()
        );

        let listed = store.list_by_channel(&ChannelType::owner()).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed[0].state.last_llm,
            Some(baybo_model::LlmEntryName::from("gpt-4o")),
            "last_llm must reflect the column in list projections"
        );
    }

    #[tokio::test]
    async fn save_does_not_clobber_archived_set_by_set_archived() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);

        let s = make_root_session("archive-then-save");
        store.save(&s).await.unwrap();
        assert!(store.set_archived(&s.id, true).await.unwrap());

        // Re-save the stale in-memory copy (still archived=false).
        store.save(&s).await.unwrap();

        let loaded = store.get(&s.id).await.unwrap().expect("row present");
        assert!(
            loaded.archived,
            "save must preserve the archived column owned by set_archived"
        );

        // Unarchive clears it back.
        assert!(store.set_archived(&s.id, false).await.unwrap());
        let cleared = store.get(&s.id).await.unwrap().expect("row present");
        assert!(!cleared.archived);

        // Unknown session id reports no row updated.
        assert!(
            !store
                .set_archived(&SessionId::from("nope"), true)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn list_by_channel_reflects_archived_column() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);

        let mut s = make_root_session("archive-list");
        s.channel = ChannelType::owner();
        store.save(&s).await.unwrap();
        assert!(store.set_archived(&s.id, true).await.unwrap());

        let listed = store.list_by_channel(&ChannelType::owner()).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert!(
            listed[0].archived,
            "archived must reflect the column in list projections"
        );
        let all = store.list_all().await.unwrap();
        assert!(
            all.iter().any(|row| row.id == s.id && row.archived),
            "list_all must project archived too"
        );
    }
    #[tokio::test]
    async fn set_folder_round_trips_and_clears() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);
        let s = make_root_session("fld-1");
        store.save(&s).await.unwrap();

        let fid = baybo_model::FolderId::from("folder-x");
        assert!(store.set_folder(&s.id, Some(&fid)).await.unwrap());
        assert_eq!(
            store.get(&s.id).await.unwrap().unwrap().folder_id,
            Some(fid.clone())
        );

        // None clears back to uncategorized.
        assert!(store.set_folder(&s.id, None).await.unwrap());
        assert_eq!(store.get(&s.id).await.unwrap().unwrap().folder_id, None);

        // Unknown session id reports no row updated.
        assert!(
            !store
                .set_folder(&SessionId::from("nope"), Some(&fid))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn save_does_not_clobber_folder_id_set_by_set_folder() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);

        let s = make_root_session("fld-then-save");
        store.save(&s).await.unwrap();
        let fid = baybo_model::FolderId::from("keepme");
        assert!(store.set_folder(&s.id, Some(&fid)).await.unwrap());

        // Re-save the stale in-memory copy (still folder_id = None).
        store.save(&s).await.unwrap();

        assert_eq!(
            store.get(&s.id).await.unwrap().unwrap().folder_id,
            Some(fid),
            "save must preserve the folder_id column owned by set_folder"
        );
    }

    #[tokio::test]
    async fn list_by_channel_reflects_folder_id_column() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);

        let mut s = make_root_session("fld-list");
        s.channel = ChannelType::owner();
        store.save(&s).await.unwrap();
        let fid = baybo_model::FolderId::from("folder-list");
        assert!(store.set_folder(&s.id, Some(&fid)).await.unwrap());

        let listed = store.list_by_channel(&ChannelType::owner()).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed[0].folder_id,
            Some(fid),
            "folder_id must reflect the column in list projections (guards the index renumber)"
        );
    }
    #[tokio::test]
    async fn set_title_round_trips_and_clears() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);
        let s = make_root_session("title-1");
        store.save(&s).await.unwrap();

        assert!(
            store
                .set_title(&s.id, Some("Fix login redirect"))
                .await
                .unwrap()
        );
        assert_eq!(
            store.get(&s.id).await.unwrap().unwrap().title.as_deref(),
            Some("Fix login redirect")
        );

        assert!(store.set_title(&s.id, None).await.unwrap());
        assert_eq!(store.get(&s.id).await.unwrap().unwrap().title, None);

        assert!(
            !store
                .set_title(&SessionId::from("nope"), Some("x"))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn set_title_if_absent_yields_to_an_existing_title() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);
        let s = make_root_session("title-cas");
        store.save(&s).await.unwrap();

        assert!(
            store
                .set_title_if_absent(&s.id, "Generated first")
                .await
                .unwrap(),
            "an untitled row must accept the write"
        );
        assert_eq!(
            store.get(&s.id).await.unwrap().unwrap().title.as_deref(),
            Some("Generated first")
        );

        // The auto-titler losing to a rename: the row is already titled, so
        // the late write must report that it did nothing and leave the user's
        // name in place.
        store
            .set_title(&s.id, Some("Renamed by user"))
            .await
            .unwrap();
        assert!(
            !store
                .set_title_if_absent(&s.id, "Generated late")
                .await
                .unwrap(),
            "a titled row must reject the auto write"
        );
        assert_eq!(
            store.get(&s.id).await.unwrap().unwrap().title.as_deref(),
            Some("Renamed by user")
        );

        assert!(
            !store
                .set_title_if_absent(&SessionId::from("nope"), "x")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn save_does_not_clobber_title_set_by_set_title() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);

        let s = make_root_session("title-then-save");
        store.save(&s).await.unwrap();
        assert!(store.set_title(&s.id, Some("Keep me")).await.unwrap());

        store.save(&s).await.unwrap();

        assert_eq!(
            store.get(&s.id).await.unwrap().unwrap().title.as_deref(),
            Some("Keep me"),
            "save must preserve the title column owned by set_title"
        );
    }

    #[tokio::test]
    async fn list_by_channel_reflects_title_column() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);

        let mut s = make_root_session("title-list");
        s.channel = ChannelType::owner();
        store.save(&s).await.unwrap();
        assert!(store.set_title(&s.id, Some("Listed title")).await.unwrap());

        let listed = store.list_by_channel(&ChannelType::owner()).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed[0].title.as_deref(),
            Some("Listed title"),
            "title must reflect the column in list projections (guards the index renumber)"
        );
    }

    #[tokio::test]
    async fn load_active_session_messages_tail_paginates_reverse() {
        // Seven user messages on one session, ordinals 0..=6. The
        // tail loader is the path the chat REST surface uses to ship
        // a long-running session's transcript a page at a time
        // without fetching the whole row stream up-front.
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);
        let session = make_root_session("paginate-me");
        store.save(&session).await.unwrap();
        for i in 0..7 {
            let msg = baybo_model::ChatMessage::user(vec![baybo_model::ContentBlock::Text(
                format!("msg-{i}"),
            )]);
            store
                .append_session_message(&session.id, &msg)
                .await
                .unwrap();
        }

        // Tail page: last 3 messages, ordinals 4..=6 in ascending order.
        let tail = store
            .load_active_session_messages_tail(&session.id, None, 3)
            .await
            .unwrap();
        let ordinals: Vec<i64> = tail.iter().map(|(o, _, _)| *o).collect();
        assert_eq!(ordinals, vec![4, 5, 6]);

        // Scroll-up page: the 3 messages strictly before ordinal 4,
        // i.e. 1..=3 in ascending order.
        let older = store
            .load_active_session_messages_tail(&session.id, Some(4), 3)
            .await
            .unwrap();
        let older_ords: Vec<i64> = older.iter().map(|(o, _, _)| *o).collect();
        assert_eq!(older_ords, vec![1, 2, 3]);

        // Final page: only ordinal 0 is older than 1, so a `limit=3`
        // request returns a single row (not three).
        let head = store
            .load_active_session_messages_tail(&session.id, Some(1), 3)
            .await
            .unwrap();
        let head_ords: Vec<i64> = head.iter().map(|(o, _, _)| *o).collect();
        assert_eq!(head_ords, vec![0]);

        // Beyond the start: empty result, no error.
        let empty = store
            .load_active_session_messages_tail(&session.id, Some(0), 3)
            .await
            .unwrap();
        assert!(empty.is_empty());
    }

    #[tokio::test]
    async fn compacted_display_shows_the_real_conversation_once() {
        // The Philosophy-B contract: after a compaction the DISPLAY reads
        // (`_tail`, `_since`) return the real conversation — the superseded
        // pre-compaction originals plus the genuine post-compaction turns —
        // and hide the machinery `apply_session_compaction` wrote (summary
        // head + re-injected recent turns). The LLM-context read
        // (`load_active_session_messages`) is unaffected: it still returns
        // the active set, machinery included.
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);
        let session = make_root_session("compacted-b");
        store.save(&session).await.unwrap();
        let text = |s: &str| vec![baybo_model::ContentBlock::Text(s.to_owned())];
        let umsg = |t: &str, pmid: &str| {
            baybo_model::ChatMessage::user(text(t)).with_platform_msg_id(pmid)
        };

        // Three real pre-compaction user turns (ordinals 0..=2).
        for (t, id) in [("a", "id-a"), ("b", "id-b"), ("c", "id-c")] {
            store
                .append_session_message(&session.id, &umsg(t, id))
                .await
                .unwrap();
        }

        // Compaction: supersede 0..=2, then re-seed [system, summary, and the
        // recent turns b/c kept verbatim] at ordinals 3..=6. All machinery.
        let head = store
            .apply_session_compaction(
                &session.id,
                &[
                    baybo_model::ChatMessage::system(text("sys")),
                    baybo_model::ChatMessage::assistant(text("summary")),
                    umsg("b", "id-b"),
                    umsg("c", "id-c"),
                ],
            )
            .await
            .unwrap();
        assert_eq!(head, 3);

        for (id, expected) in [
            ("id-a", Some(0)),
            ("id-b", Some(5)),
            ("", None),
            ("new", None),
        ] {
            assert_eq!(
                store
                    .find_message_ordinal_by_platform_msg_id(&session.id, id)
                    .await
                    .unwrap(),
                expected,
                "lookup {id:?} after compaction",
            );
        }

        assert!(
            store
                .display_message_at(&session.id, 1)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .display_message_at(&session.id, 5)
                .await
                .unwrap()
                .is_none()
        );

        // One genuine post-compaction user turn (ordinal 7).
        store
            .append_session_message(&session.id, &umsg("d", "id-d"))
            .await
            .unwrap();

        // DISPLAY tail: the real conversation, each turn once — the
        // superseded originals a/b/c (ords 0..=2) and the post-compaction d
        // (ord 7). NONE of the machinery ordinals 3..=6.
        let tail = store
            .load_active_session_messages_tail(&session.id, None, 100)
            .await
            .unwrap();
        let tail_ords: Vec<i64> = tail.iter().map(|(o, _, _)| *o).collect();
        assert_eq!(tail_ords, vec![0, 1, 2, 7]);

        // DISPLAY forward-since from before the log: same real conversation,
        // machinery never advances the thread.
        let since = store
            .load_active_session_messages_since(&session.id, -1, 100)
            .await
            .unwrap();
        let since_ords: Vec<i64> = since.iter().map(|(o, _, _)| *o).collect();
        assert_eq!(since_ords, vec![0, 1, 2, 7]);

        // LLM-CONTEXT read is untouched: the active set is the machinery
        // head 3..=6 + the post-compaction turn 7 — the model still sees the
        // summary and the re-injected turns.
        let active = store
            .load_active_session_messages(&session.id)
            .await
            .unwrap();
        assert_eq!(active.len(), 5, "system+summary+b+c+d");

        // One compaction → one boundary, anchored at the summary head ordinal.
        let boundaries = store.compaction_boundaries(&session.id).await.unwrap();
        let boundary_ords: Vec<i64> = boundaries.iter().map(|(o, _)| *o).collect();
        assert_eq!(boundary_ords, vec![3]);

        // A never-compacted session reports no boundaries and shows every
        // appended row (the two predicates coincide when nothing is machinery).
        let fresh = make_root_session("fresh-b");
        store.save(&fresh).await.unwrap();
        store
            .append_session_message(&fresh.id, &umsg("hi", "id-hi"))
            .await
            .unwrap();
        assert!(
            store
                .compaction_boundaries(&fresh.id)
                .await
                .unwrap()
                .is_empty()
        );
        let fresh_tail = store
            .load_active_session_messages_tail(&fresh.id, None, 100)
            .await
            .unwrap();
        assert_eq!(fresh_tail.len(), 1);
    }

    #[tokio::test]
    async fn chat_list_batch_queries_group_per_session() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);
        let text = |s: &str| vec![baybo_model::ContentBlock::Text(s.to_owned())];

        let a = make_root_session("batch-a");
        store.save(&a).await.unwrap();
        store.set_title(&a.id, Some("A")).await.unwrap();
        let b = make_root_session("batch-b");
        store.save(&b).await.unwrap();

        // Session A: user prompt, assistant reply, newer user prompt.
        for msg in [
            baybo_model::ChatMessage::user(text("first prompt")),
            baybo_model::ChatMessage::assistant(text("reply")),
            baybo_model::ChatMessage::user(text("second prompt")),
        ] {
            store.append_session_message(&a.id, &msg).await.unwrap();
        }
        // Session B: only an agent-injected row — no user preview.
        store
            .append_session_message(
                &b.id,
                &baybo_model::ChatMessage::agent_context(text("frame")),
            )
            .await
            .unwrap();

        let ids = [a.id.clone(), b.id.clone()];

        let last_users = store.last_user_messages(&ids).await.unwrap();
        assert_eq!(last_users.len(), 1, "B has no human-authored row");
        assert_eq!(last_users[0].0, a.id);

        let tails = store.active_tails(&ids, 2).await.unwrap();
        let a_tail: Vec<i64> = tails
            .iter()
            .filter(|(sid, ..)| sid == &a.id)
            .map(|(_, ordinal, ..)| *ordinal)
            .collect();
        assert_eq!(a_tail, vec![1, 2], "last 2 rows, ascending");
        assert_eq!(tails.iter().filter(|(sid, ..)| sid == &b.id).count(), 1);

        // Unread: A's cursor sits before the assistant reply, B has no cursor.
        store.set_read_cursor(&a.id, 0).await.unwrap();
        let unread = store.unread_scan(&ids, 10).await.unwrap();
        let a_unread: Vec<_> = unread.iter().filter(|(sid, _)| sid == &a.id).collect();
        assert_eq!(
            a_unread.len(),
            2,
            "reply + second prompt sit above the cursor"
        );

        let titles = store.session_titles(&ids).await.unwrap();
        let title_map: std::collections::HashMap<_, _> = titles.into_iter().collect();
        assert_eq!(title_map[&a.id], Some("A".into()));
        assert_eq!(title_map[&b.id], None);
    }

    // The tail window is cut on a floor ordinal found over
    // `compaction_inserted = 0` rows alone. A floor taken over every row
    // instead still returns rows and still looks ascending — it just returns
    // too few of them — so the cases that separate the two are the point of
    // this test, and the fixture in
    // `chat_list_batch_queries_group_per_session` (no compaction, no short
    // session, no repeated id) separates neither.
    #[tokio::test]
    async fn active_tails_cuts_the_window_past_compaction_machinery() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);
        let text = |s: &str| vec![baybo_model::ContentBlock::Text(s.to_owned())];
        let ordinals = |tails: &[(SessionId, i64, DateTime<Utc>, ChatMessage)],
                        want: &SessionId| {
            tails
                .iter()
                .filter(|(sid, ..)| sid == want)
                .map(|(_, ordinal, ..)| *ordinal)
                .collect::<Vec<_>>()
        };

        // Compacted: three real turns (0..=2), two compaction rows the
        // machinery wrote (3, 4), two real turns after it (5, 6).
        let compacted = make_root_session("tail-compacted");
        store.save(&compacted).await.unwrap();
        for msg in [
            baybo_model::ChatMessage::user(text("one")),
            baybo_model::ChatMessage::assistant(text("two")),
            baybo_model::ChatMessage::user(text("three")),
        ] {
            store
                .append_session_message(&compacted.id, &msg)
                .await
                .unwrap();
        }
        let base = store
            .apply_session_compaction(
                &compacted.id,
                &[
                    baybo_model::ChatMessage::system(text("summary")),
                    baybo_model::ChatMessage::user(text("carried")),
                ],
            )
            .await
            .unwrap();
        assert_eq!(
            base, 3,
            "compaction lands contiguously after the real turns"
        );
        for msg in [
            baybo_model::ChatMessage::assistant(text("after")),
            baybo_model::ChatMessage::user(text("and after that")),
        ] {
            store
                .append_session_message(&compacted.id, &msg)
                .await
                .unwrap();
        }

        // Shorter than the window, and an id the store has never seen.
        let short = make_root_session("tail-short");
        store.save(&short).await.unwrap();
        store
            .append_session_message(&short.id, &baybo_model::ChatMessage::user(text("only")))
            .await
            .unwrap();
        let absent = SessionId::from("tail-nothing-here");

        let ids = [compacted.id.clone(), short.id.clone(), absent.clone()];
        let tails = store.active_tails(&ids, 3).await.unwrap();
        assert_eq!(
            ordinals(&tails, &compacted.id),
            vec![2, 5, 6],
            "the three newest real rows — 3 and 4 are compaction machinery, \
             and a floor taken over every row would start at 5 and yield two"
        );
        assert_eq!(
            ordinals(&tails, &short.id),
            vec![0],
            "a session with fewer rows than the window yields all of them"
        );
        assert!(
            !tails.iter().any(|(sid, ..)| sid == &absent),
            "an id with no rows contributes none"
        );

        let one = store.active_tails(&ids, 1).await.unwrap();
        assert_eq!(
            ordinals(&one, &compacted.id),
            vec![6],
            "limit 1 is the newest"
        );
        assert_eq!(ordinals(&one, &short.id), vec![0]);

        assert!(
            store.active_tails(&ids, 0).await.unwrap().is_empty(),
            "limit 0 is the early return that keeps the floor offset in range"
        );

        // The `VALUES` row list keeps duplicates where `IN` folded them, so the
        // dedup in the wrapper is what stops one repeated id from emitting its
        // tail twice.
        let repeated = [compacted.id.clone(), compacted.id.clone()];
        assert_eq!(
            ordinals(
                &store.active_tails(&repeated, 3).await.unwrap(),
                &compacted.id
            ),
            vec![2, 5, 6],
            "a repeated id yields one tail, not two"
        );
    }

    #[tokio::test]
    async fn a_never_dreamt_session_is_selected_by_the_window_and_only_for_human_talk() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);
        let text = |s: &str| vec![baybo_model::ContentBlock::Text(s.to_owned())];

        let spoken_in = make_root_session("had-a-conversation");
        store.save(&spoken_in).await.unwrap();
        let silent = make_root_session("machine-only");
        store.save(&silent).await.unwrap();

        let before = Utc::now();
        store
            .append_session_message(&spoken_in.id, &baybo_model::ChatMessage::user(text("hi")))
            .await
            .unwrap();
        store
            .append_session_message(
                &spoken_in.id,
                &baybo_model::ChatMessage::assistant(text("hello")),
            )
            .await
            .unwrap();
        store
            .append_session_message(&spoken_in.id, &baybo_model::ChatMessage::user(text("more")))
            .await
            .unwrap();
        // A fire that ran entirely on its own — exactly the shape of a
        // dream fire, which must never feed the next one.
        store
            .append_session_message(
                &silent.id,
                &baybo_model::ChatMessage::assistant(text("nothing to report")),
            )
            .await
            .unwrap();
        let after = Utc::now() + chrono::Duration::seconds(1);

        let active = store.dream_candidates(before, after).await.unwrap();
        assert_eq!(active.len(), 1, "{active:?}");
        assert_eq!(active[0].session_id, spoken_in.id);
        assert_eq!(
            active[0].human_message_count, 2,
            "assistant rows don't count"
        );
        assert!(active[0].agent_id.is_none(), "NULL agent_id is the builtin");
        assert_eq!(active[0].read_from_ordinal, 0);
        assert_eq!(
            active[0].latest_ordinal, 2,
            "the cursor's next resting place"
        );

        // A row carrying a different `user.id` is still the same person's:
        // one human holds several ids, one per code path that minted a
        // session, so this query does not partition on it at all. See
        // `docs/todo/user-identity.md`.
        let mut other_id = make_root_session("same-human-other-id");
        other_id.user.id = "device-7b26".to_string();
        store.save(&other_id).await.unwrap();
        store
            .append_session_message(&other_id.id, &baybo_model::ChatMessage::user(text("hi")))
            .await
            .unwrap();
        let both = store
            .dream_candidates(before, Utc::now() + chrono::Duration::seconds(1))
            .await
            .unwrap();
        assert_eq!(both.len(), 2, "{both:?}");

        // The window is half-open on both ends: a pass that already ran
        // must not re-read the same conversation.
        assert!(
            store
                .dream_candidates(after, after + chrono::Duration::seconds(60))
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// The reason the cursor exists. Once a conversation has been offered,
    /// selection stops asking about human messages and about time: rows a
    /// still-running turn appends afterwards — or a background delivery
    /// hours later — are `MessageSource::Agent`, and no window over human
    /// messages would ever surface them again.
    #[tokio::test]
    async fn once_offered_a_session_is_selected_by_cursor_whoever_wrote_the_new_rows() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);
        let text = |s: &str| vec![baybo_model::ContentBlock::Text(s.to_owned())];

        let session = make_root_session("long-runner");
        store.save(&session).await.unwrap();
        let before = Utc::now();
        store
            .append_session_message(&session.id, &baybo_model::ChatMessage::user(text("ask")))
            .await
            .unwrap();
        store
            .append_session_message(
                &session.id,
                &baybo_model::ChatMessage::assistant(text("partial")),
            )
            .await
            .unwrap();

        let first = store
            .dream_candidates(before, Utc::now() + chrono::Duration::seconds(1))
            .await
            .unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].read_from_ordinal, 0);
        assert!(
            store
                .set_dreamed_through_ordinal(&session.id, first[0].latest_ordinal)
                .await
                .unwrap()
        );

        // Same window, nothing new: the cursor takes it out of the running.
        assert!(
            store
                .dream_candidates(before, Utc::now() + chrono::Duration::seconds(1))
                .await
                .unwrap()
                .is_empty()
        );

        // The turn finishes, appending only machine rows. The human never
        // comes back. A time-and-human-message window is blind to this.
        store
            .append_session_message(
                &session.id,
                &baybo_model::ChatMessage::assistant(text("the actual answer")),
            )
            .await
            .unwrap();
        let second = store
            .dream_candidates(before, Utc::now() + chrono::Duration::seconds(1))
            .await
            .unwrap();
        assert_eq!(second.len(), 1, "{second:?}");
        assert_eq!(second[0].read_from_ordinal, 2, "starts at the new row");
        assert_eq!(
            second[0].human_message_count, 0,
            "nobody spoke, but it counts"
        );

        // Max-wins: a stale writer cannot rewind the cursor and hand the
        // same conversation over twice.
        assert!(
            store
                .set_dreamed_through_ordinal(&session.id, 0)
                .await
                .unwrap()
        );
        assert_eq!(
            store
                .dream_candidates(before, Utc::now() + chrono::Duration::seconds(1))
                .await
                .unwrap()[0]
                .read_from_ordinal,
            2,
            "a lower ordinal must not rewind the cursor"
        );
    }

    /// Every router-level dream test runs against `MemorySessionStore`, and
    /// the SQL runs in none of them — so a divergence between the two would
    /// be invisible exactly where it decides what gets consolidated. One
    /// fixture, both stores, identical output.
    #[tokio::test]
    async fn the_memory_fake_selects_what_the_sql_selects() {
        use baybo_session::test_support::MemorySessionStore;

        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let sqlite = SqliteSessionStore::new(pool);
        let memory = MemorySessionStore::new();
        let text = |s: &str| vec![baybo_model::ContentBlock::Text(s.to_owned())];

        let quiet = make_root_session("machine-only");
        let talked = make_root_session("had-a-conversation");
        let before = Utc::now();
        for store in [&sqlite as &dyn SessionStore, &memory as &dyn SessionStore] {
            for session in [&quiet, &talked] {
                store.save(session).await.unwrap();
            }
            store
                .append_session_message(
                    &quiet.id,
                    &baybo_model::ChatMessage::assistant(text("nobody asked")),
                )
                .await
                .unwrap();
            store
                .append_session_message(&talked.id, &baybo_model::ChatMessage::user(text("hi")))
                .await
                .unwrap();
            store
                .append_session_message(
                    &talked.id,
                    &baybo_model::ChatMessage::assistant(text("hello")),
                )
                .await
                .unwrap();
        }

        let shape = |c: &[baybo_store::DreamCandidate]| {
            c.iter()
                .map(|c| {
                    (
                        c.session_id.as_str().to_string(),
                        c.human_message_count,
                        c.read_from_ordinal,
                        c.latest_ordinal,
                    )
                })
                .collect::<Vec<_>>()
        };
        let until = || Utc::now() + chrono::Duration::seconds(1);

        // Arm one: never offered, so the time window and its human-message
        // requirement decide.
        let a = sqlite.dream_candidates(before, until()).await.unwrap();
        let b = memory.dream_candidates(before, until()).await.unwrap();
        assert_eq!(shape(&a), shape(&b), "sql {a:?} vs fake {b:?}");
        assert_eq!(a.len(), 1, "the machine-only session is not activity");

        // Arm two: offered, so the cursor decides — and a machine row above
        // it counts, which is the arm the whole design turns on.
        for store in [&sqlite as &dyn SessionStore, &memory as &dyn SessionStore] {
            store
                .set_dreamed_through_ordinal(&talked.id, 1)
                .await
                .unwrap();
            store
                .append_session_message(
                    &talked.id,
                    &baybo_model::ChatMessage::assistant(text("late tail")),
                )
                .await
                .unwrap();
        }
        let a = sqlite.dream_candidates(before, until()).await.unwrap();
        let b = memory.dream_candidates(before, until()).await.unwrap();
        assert_eq!(shape(&a), shape(&b), "sql {a:?} vs fake {b:?}");
        assert_eq!(shape(&a), vec![("had-a-conversation".to_string(), 0, 2, 2)]);
    }

    /// Compaction appends copies of rows that are still present as
    /// originals. Counting them fakes activity; selecting on them would
    /// re-offer a conversation nothing happened in.
    #[tokio::test]
    async fn compaction_alone_does_not_make_a_conversation_look_unconsolidated() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);
        let text = |s: &str| vec![baybo_model::ContentBlock::Text(s.to_owned())];

        let session = make_root_session("compacted");
        store.save(&session).await.unwrap();
        let before = Utc::now();
        store
            .append_session_message(&session.id, &baybo_model::ChatMessage::user(text("hi")))
            .await
            .unwrap();
        let offered = store
            .dream_candidates(before, Utc::now() + chrono::Duration::seconds(1))
            .await
            .unwrap();
        store
            .set_dreamed_through_ordinal(&session.id, offered[0].latest_ordinal)
            .await
            .unwrap();

        store
            .apply_session_compaction(
                &session.id,
                &[
                    baybo_model::ChatMessage::agent_context(text("summary of the above")),
                    baybo_model::ChatMessage::user(text("hi")),
                ],
            )
            .await
            .unwrap();

        assert!(
            store
                .dream_candidates(before, Utc::now() + chrono::Duration::seconds(1))
                .await
                .unwrap()
                .is_empty(),
            "a compaction is not new activity"
        );
    }

    #[tokio::test]
    async fn last_user_messages_finds_freshest_human_turn_past_tool_churn() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);
        let session = make_root_session("preview-me");
        store.save(&session).await.unwrap();
        let text = |s: &str| vec![baybo_model::ContentBlock::Text(s.to_owned())];

        // No user turn yet -> no entry for the session.
        assert!(
            store
                .last_user_messages(std::slice::from_ref(&session.id))
                .await
                .unwrap()
                .is_empty()
        );

        store
            .append_session_message(
                &session.id,
                &baybo_model::ChatMessage::user(text("first prompt")),
            )
            .await
            .unwrap();
        store
            .append_session_message(
                &session.id,
                &baybo_model::ChatMessage::assistant(text("first reply")),
            )
            .await
            .unwrap();
        store
            .append_session_message(
                &session.id,
                &baybo_model::ChatMessage::user(text("the freshest prompt")),
            )
            .await
            .unwrap();
        // A long tool loop after the prompt: agent-sourced rows that must
        // not shadow the user's turn (the bug the targeted query fixes).
        for i in 0..12 {
            store
                .append_session_message(
                    &session.id,
                    &baybo_model::ChatMessage::assistant(text(&format!("tool churn {i}"))),
                )
                .await
                .unwrap();
        }

        let rows = store
            .last_user_messages(std::slice::from_ref(&session.id))
            .await
            .unwrap();
        let (_, _, msg) = rows.first().expect("a user turn");
        assert!(msg.from_user());
        assert_eq!(
            msg.content,
            text("the freshest prompt"),
            "returns the newest human-authored turn, not the trailing agent rows"
        );
    }

    #[tokio::test]
    async fn last_user_messages_counts_interjections_not_agent_user_rows() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);
        let session = make_root_session("interjection-me");
        store.save(&session).await.unwrap();
        let text = |s: &str| vec![baybo_model::ContentBlock::Text(s.to_owned())];

        store
            .append_session_message(
                &session.id,
                &baybo_model::ChatMessage::user(text("genuine")),
            )
            .await
            .unwrap();
        store
            .append_session_message(
                &session.id,
                &baybo_model::ChatMessage::user_interjection(text("interjected")),
            )
            .await
            .unwrap();
        // Agent-injected Role::User row (e.g. a skill reminder) must not count.
        store
            .append_session_message(
                &session.id,
                &baybo_model::ChatMessage::agent_context(text("injected reminder")),
            )
            .await
            .unwrap();

        let rows = store
            .last_user_messages(std::slice::from_ref(&session.id))
            .await
            .unwrap();
        let (_, _, msg) = rows.first().expect("a user turn");
        assert_eq!(
            msg.content,
            text("interjected"),
            "interjection is human-authored; agent_context is not"
        );
    }

    #[tokio::test]
    async fn load_active_session_messages_since_forward_pages_above_cursor() {
        // Same 7-row fixture as the `_tail` test, but exercising the
        // forward difference scan the REST sync endpoint uses to
        // deliver missed rows to a client presenting its cursor.
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .unwrap();
        let store = SqliteSessionStore::new(pool);
        let session = make_root_session("catch-up-me");
        store.save(&session).await.unwrap();
        for i in 0..7 {
            let msg = baybo_model::ChatMessage::user(vec![baybo_model::ContentBlock::Text(
                format!("msg-{i}"),
            )]);
            store
                .append_session_message(&session.id, &msg)
                .await
                .unwrap();
        }

        // From cursor 3, ask for up to 10: every row with ordinal > 3,
        // ascending — i.e. 4, 5, 6.
        let after_3 = store
            .load_active_session_messages_since(&session.id, 3, 10)
            .await
            .unwrap();
        let ords: Vec<i64> = after_3.iter().map(|(o, _, _)| *o).collect();
        assert_eq!(ords, vec![4, 5, 6]);

        // `limit` is the cap: from cursor 0, ask for 2 — the first
        // two missed rows (1, 2), not the whole tail.
        let cap = store
            .load_active_session_messages_since(&session.id, 0, 2)
            .await
            .unwrap();
        let cap_ords: Vec<i64> = cap.iter().map(|(o, _, _)| *o).collect();
        assert_eq!(cap_ords, vec![1, 2]);

        // Caught up: the cursor is at (or past) the latest row, so
        // the slice is empty. `limit + 1` over-fetch sees zero ⇒
        // server's "nothing missed" branch.
        let none = store
            .load_active_session_messages_since(&session.id, 6, 10)
            .await
            .unwrap();
        assert!(none.is_empty());

        // From before the first row: returns every row in order.
        let all = store
            .load_active_session_messages_since(&session.id, -1, 10)
            .await
            .unwrap();
        let all_ords: Vec<i64> = all.iter().map(|(o, _, _)| *o).collect();
        assert_eq!(all_ords, vec![0, 1, 2, 3, 4, 5, 6]);
    }
}
