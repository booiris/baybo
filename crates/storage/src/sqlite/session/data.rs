mod trigger;

use std::collections::HashMap;

use baybo_model::{
    ApprovedResource, BackgroundNotificationState, ChannelType, FolderId, Lineage, LlmEntryName,
    Session, SessionId, SessionState, SubagentBackendTag, TriggerSource, User,
};
use baybo_store::tagged::Object;
use rusqlite::Row;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{OnCorruptBinding, decode_agent_framework, decode_agent_id, lineage_kind};
use crate::sqlite::time::from_parts;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionData<U = User, T = TriggerSource, S = SessionState> {
    user: U,
    trigger: T,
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

pub(super) fn encode(session: &Session) -> serde_json::Result<(&'static str, String)> {
    Ok((session.trigger.kind().as_str(), trigger::encode(session)?))
}

impl SessionData {
    fn encode_with(session: &Session, trigger: impl Serialize) -> serde_json::Result<String> {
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
        serde_json::to_string(&data)
    }

    fn decode_with<T: serde::de::DeserializeOwned>(
        json: &str,
        build: impl FnOnce(T) -> TriggerSource,
    ) -> serde_json::Result<Self> {
        let SessionData {
            user,
            trigger: Object(trigger),
            state,
        } = serde_json::from_str(json)?;
        Ok(Self {
            user,
            trigger: build(trigger),
            state,
        })
    }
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
    let data = trigger::decode(
        row.get_ref("trigger_kind")?.as_str()?,
        row.get_ref("data")?.as_str()?,
    )?;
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
        trigger: data.trigger,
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
