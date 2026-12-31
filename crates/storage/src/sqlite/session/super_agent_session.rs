use anyhow::{Result, ensure};
use baybo_model::{ChatMessage, ContentBlock, Role, SessionId, TriggerKind};
use baybo_store::event_log::Event;
use baybo_store::session::{
    SuperAgentSessionAppend, SuperAgentSessionIntent, SuperAgentSessionMessageLink,
};
use baybo_store::work::{AttemptEnded, Decision, NotificationRequested, WorkStateChanged};
use rusqlite::{Connection, params};

use super::{SESSION, SESSION_COLUMNS};
use crate::sqlite::{event_log::EVENT, row::RowDecoder, super_agent};

pub(super) fn deny_super_agent_session(conn: &Connection, id: &str) -> Result<()> {
    let is_super_agent_session: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1 AND trigger_kind=?2)",
        (id, TriggerKind::SuperAgentSession.as_str()),
        |row| row.get(0),
    )?;
    ensure!(
        !is_super_agent_session,
        "SuperAgentSession requires a committed source event"
    );
    Ok(())
}

pub(super) fn check_super_agent_session_append(
    conn: &Connection,
    id: &str,
    evidence: &SuperAgentSessionAppend,
    message: &ChatMessage,
) -> Result<()> {
    let session = SESSION.required(
        conn.prepare(&format!(
            "SELECT {SESSION_COLUMNS} FROM sessions WHERE id=?1"
        ))?
        .query([id])?,
    )?;
    ensure!(
        session.is_super_agent_session_for(&evidence.owner),
        "SuperAgentSession binding conflict"
    );
    ensure!(
        matches!(&message.content[..], [ContentBlock::Text(text)] if !text.trim().is_empty()),
        "invalid SuperAgentSession content"
    );
    let scope = &evidence.scope;
    let source = evidence.source;
    match &evidence.intent {
        SuperAgentSessionIntent::Notification(request) => {
            ensure!(
                message.role == Role::Assistant
                    && request.super_agent_session_id.as_str() == id
                    && super_agent::notification_pending(conn, scope, source, request)?,
                "invalid SuperAgentSession notification"
            );
            // An answer or stop can commit while the Actor waits for the SQLite writer.
            let current: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM work_items
             WHERE scope=?1 AND work_id=?2 AND version=?3 AND super_agent_session_id=?4
               AND grant_owner=?5 AND grant_channel=?6)",
                params![
                    scope.0,
                    request.work_id.to_string(),
                    i64::try_from(request.result_version)?,
                    id,
                    evidence.owner,
                    session.channel.as_str()
                ],
                |row| row.get(0),
            )?;
            ensure!(current, "Work changed before SuperAgentSession append");
        }
        SuperAgentSessionIntent::Input {
            producer,
            kind,
            version,
        } => {
            let accepted: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM event_log WHERE scope=?1 AND event_id=?2 AND producer=?3 AND kind=?4 AND schema_version=?5)",
            params![scope.0, source.to_string(), producer, kind, version], |row| row.get(0),
        )?;
            ensure!(
                accepted && message.from_user() && !message.platform_msg_id().trim().is_empty(),
                "invalid SuperAgentSession input"
            );
        }
    }
    Ok(())
}

// Follow the original decision, since an answer clears the current question.
pub(super) fn super_agent_session_links(
    conn: &Connection,
    id: &SessionId,
    first: i64,
    last: i64,
) -> Result<Vec<SuperAgentSessionMessageLink>> {
    let mut stmt = conn.prepare(
        r#"SELECT m.ordinal, e.*, d.payload AS decision, a.payload AS attempt
           FROM session_messages m
           JOIN event_log e ON e.event_id=m.source_event_id
           LEFT JOIN event_log d ON d.event_id=e.cause_id AND d.scope=e.scope
             AND d.producer=?4 AND d.kind=?5 AND d.schema_version=?6
           LEFT JOIN event_log a ON a.event_id=d.cause_id AND a.scope=e.scope
             AND a.producer=?4 AND a.kind=?7 AND a.schema_version=?8
           WHERE m.session_id=?1 AND m.ordinal BETWEEN ?2 AND ?3 ORDER BY m.ordinal"#,
    )?;
    RowDecoder {
        table: "session_messages",
        key: "ordinal",
        decode: |row| {
            let event = (EVENT.decode)(row)?;
            let notice = event.decode::<NotificationRequested>()?;
            let mut link = SuperAgentSessionMessageLink {
                ordinal: row.get("ordinal")?,
                source: event.reference.id,
                work: notice.as_ref().map(|n| n.work_id),
                question: None,
            };
            if let Some(notice) = notice
                && let Some(data) = row.get::<_, Option<String>>("decision")?
            {
                let decision: WorkStateChanged = serde_json::from_str(&data)?;
                ensure!(
                    decision.work_id == notice.work_id && decision.version == notice.result_version,
                    "SuperAgentSession decision mismatch"
                );
                if decision.decision == Decision::WaitingUser {
                    let attempt: AttemptEnded =
                        serde_json::from_str(&row.get::<_, String>("attempt")?)?;
                    ensure!(
                        attempt.work_id == notice.work_id,
                        "SuperAgentSession question mismatch"
                    );
                    link.question = Some(attempt.attempt_id);
                }
            }
            Ok(link)
        },
    }
    .complete(stmt.query(params![
        id.as_str(),
        first,
        last,
        WorkStateChanged::PRODUCER,
        WorkStateChanged::KIND,
        WorkStateChanged::VERSION,
        AttemptEnded::KIND,
        AttemptEnded::VERSION
    ])?)
}
