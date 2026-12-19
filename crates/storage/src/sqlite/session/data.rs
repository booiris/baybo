use std::collections::HashMap;

use baybo_model::{
    ApprovedResource, BackgroundNotificationState, ChannelType, FolderId, Lineage, LlmEntryName,
    Session, SessionId, SessionState, SubagentBackendTag, User,
};
use baybo_store::tagged;
use rusqlite::Row;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{OnCorruptBinding, decode_agent_framework, decode_agent_id, lineage_kind};
use crate::sqlite::time::from_parts;

const TRIGGER_TAG: &str = "kind";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionData<U, S> {
    user: U,
    trigger: Map<String, Value>,
    state: S,
}

// Borrow potentially large pending notifications on write. Reads use the
// model's SessionState decoder, including its policy for retired backends.
#[derive(Serialize)]
struct StateRef<'a> {
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    approved_resources: &'a [ApprovedResource],
    #[serde(flatten)]
    background_notifications: &'a BackgroundNotificationState,
    #[serde(skip_serializing_if = "Option::is_none")]
    subagent_backend: Option<&'a SubagentBackendTag>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subagent_type: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_allowlist: Option<&'a [String]>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    extra: &'a HashMap<String, Value>,
}

pub(super) fn encode(session: &Session) -> serde_json::Result<(String, String)> {
    let (kind, trigger) = tagged::split(&session.trigger, TRIGGER_TAG)?;
    let state = &session.state;
    let data = SessionData {
        user: &session.user,
        trigger,
        state: StateRef {
            approved_resources: &state.approved_resources,
            background_notifications: &state.background_notifications,
            subagent_backend: state.subagent_backend.as_ref(),
            subagent_type: state.subagent_type.as_deref(),
            tool_allowlist: state.tool_allowlist.as_deref(),
            extra: &state.extra,
        },
    };
    Ok((kind, serde_json::to_string(&data)?))
}

fn decode_lineage(row: &Row<'_>) -> anyhow::Result<Option<Lineage>> {
    let parent: Option<String> = row.get("parent_session_id")?;
    let turn: Option<String> = row.get("parent_turn_id")?;
    let span: Option<String> = row.get("parent_span_id")?;
    let kind: Option<String> = row.get("lineage_kind")?;
    match (parent, turn, span, kind) {
        (None, None, None, None) => Ok(None),
        (Some(parent), Some(turn), span, Some(kind)) => Ok(Some(Lineage {
            parent_session_id: SessionId::from(parent),
            parent_turn_id: turn.parse()?,
            parent_span_id: span.map(|s| s.parse()).transpose()?,
            kind: lineage_kind(&kind).ok_or_else(|| anyhow::anyhow!("unknown lineage kind"))?,
        })),
        _ => anyhow::bail!("incomplete session lineage"),
    }
}

pub(super) fn decode(row: &Row<'_>, on_corrupt: OnCorruptBinding) -> anyhow::Result<Session> {
    let id = SessionId::from(row.get::<_, String>("id")?);
    let data: SessionData<User, SessionState> =
        serde_json::from_str(row.get_ref("data")?.as_str()?)?;
    let state = SessionState {
        last_llm: row
            .get::<_, Option<String>>("last_llm")?
            .map(LlmEntryName::from),
        last_model: row.get("last_model")?,
        last_effort: row.get("last_effort")?,
        agent_id: decode_agent_id(&row.get("agent_id")?, &id, on_corrupt)?,
        agent_framework: decode_agent_framework(&row.get("agent_framework")?, &id, on_corrupt)?,
        ..data.state
    };
    Ok(Session {
        id,
        root_session_id: SessionId::from(row.get::<_, String>("root_session_id")?),
        user: data.user,
        channel: ChannelType::from(row.get::<_, String>("channel")?),
        created_at: from_parts(row.get("created_at")?, row.get("created_subus_ns")?)?,
        last_active: from_parts(row.get("last_active")?, row.get("last_active_subus_ns")?)?,
        state,
        trigger: tagged::join(data.trigger, TRIGGER_TAG, row.get("trigger_kind")?)?,
        lineage: decode_lineage(row)?,
        hidden: row.get("hidden")?,
        pinned: row.get("pinned")?,
        archived: row.get("archived")?,
        folder_id: row
            .get::<_, Option<String>>("folder_id")?
            .map(FolderId::from),
        title: row.get("title")?,
    })
}
