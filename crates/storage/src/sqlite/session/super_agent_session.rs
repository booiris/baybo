use anyhow::{Result, ensure};
use baybo_model::{
    AttemptId, ChatMessage, ContentBlock, EventId, MessageSource, Role, SessionId, TriggerKind,
    event_log::EventFact,
};
use baybo_store::event_log::Event;
use baybo_store::session::{
    DeliveryOrigin, SuperAgentSessionAppend, SuperAgentSessionIntent, SuperAgentSessionMessageLink,
};
use baybo_store::work::intake::{
    DecisionOrigin, HandledAs, ReplyEvidence, StopPromptDelivered, SuperAgentInputAccepted,
    SuperAgentInputDecided, content_digest,
};
use baybo_store::work::{
    AttemptEnded, Decision, NotificationRequested, WorkCompleted, WorkStateChanged,
};
use rusqlite::{Connection, Transaction, params};

use super::{SESSION, SESSION_COLUMNS};
use crate::sqlite::{
    event_log::{EVENT, append_in_tx, event_by_id},
    row::RowDecoder,
    super_agent,
};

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

pub(in crate::sqlite) fn check_binding(conn: &Connection, id: &str, owner: &str) -> Result<()> {
    let session = SESSION.required(
        conn.prepare(&format!(
            "SELECT {SESSION_COLUMNS} FROM sessions WHERE id=?1"
        ))?
        .query([id])?,
    )?;
    ensure!(
        session.is_super_agent_session_for(owner),
        "SuperAgentSession binding conflict"
    );
    Ok(())
}

pub(super) fn validate_and_record_delivery(
    conn: &Transaction<'_>,
    id: &str,
    evidence: &SuperAgentSessionAppend,
    message: &ChatMessage,
    inserted: Option<i64>,
) -> Result<()> {
    check_binding(conn, id, &evidence.owner)?;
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
                    && message.source() == MessageSource::WorkNotification
                    && message.platform_msg_id().is_empty()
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
                    baybo_model::ChannelType::OWNER
                ],
                |row| row.get(0),
            )?;
            ensure!(current, "Work changed before SuperAgentSession append");
        }
        SuperAgentSessionIntent::Reply { receipt } => {
            let event = event_by_id(conn, scope, source)?
                .ok_or_else(|| anyhow::anyhow!("missing decision"))?;
            let decision = event
                .decode::<SuperAgentInputDecided>()?
                .ok_or_else(|| anyhow::anyhow!("expected a decision"))?;
            let [ContentBlock::Text(body)] = message.content.as_slice() else {
                anyhow::bail!("missing reply")
            };
            let DecisionOrigin::Route {
                reply: Some(proof), ..
            } = &decision.origin
            else {
                anyhow::bail!("expected route")
            };
            ensure!(
                message.role == Role::Assistant
                    && message.source() == MessageSource::SuperAgentReply
                    && message.platform_msg_id().is_empty()
                    && decision.receipt_id == *receipt
                    && decision.matches_source(&event)
                    && decision.reply().is_some(),
                "invalid route reply"
            );
            let echoed: bool = conn.query_row(
                r#"SELECT EXISTS(SELECT 1 FROM session_messages WHERE session_id=?1
                    AND ordinal=?2 AND source_event_id=?3 AND source=?4
                    AND role='user' AND compaction_inserted=0)"#,
                params![
                    id,
                    decision.ordinal,
                    receipt.to_string(),
                    MessageSource::SuperAgentInput.as_str()
                ],
                |row| row.get(0),
            )?;
            ensure!(echoed, "missing route echo");
            let actual = content_digest(body);
            let valid = match (decision.reply(), proof) {
                (
                    Some(HandledAs::Stop { work_id, .. }),
                    ReplyEvidence::Stop {
                        cancelled,
                        finished,
                    },
                ) => {
                    let state: String = conn.query_row(
                        r#"SELECT state FROM work_items WHERE scope=?1 AND work_id=?2
                           AND grant_owner=?3 AND super_agent_session_id=?4"#,
                        params![scope.0, work_id.to_string(), evidence.owner, id],
                        |row| row.get(0),
                    )?;
                    match state.as_str() {
                        "Cancelled" => &actual == cancelled,
                        "Done" | "Failed" => &actual == finished,
                        _ => false,
                    }
                }
                (Some(HandledAs::Stop { .. }), _) => false,
                (_, ReplyEvidence::Text { digest }) => &actual == digest,
                (_, ReplyEvidence::Guarded { digest, denied, .. }) => {
                    &actual == digest || &actual == denied
                }
                _ => false,
            };
            ensure!(valid, "mismatched route reply");
            // An acceptance can precede the prompt even when its echo follows it.
            if let Some(ordinal) = inserted
                && matches!(decision.reply(), Some(HandledAs::StopPrompt { .. }))
            {
                append_in_tx(
                    conn,
                    EventId::new(),
                    &EventFact {
                        scope: scope.clone(),
                        dedup_key: StopPromptDelivered::key(source),
                        cause: Some(source),
                        occurred_at: chrono::Utc::now(),
                        event: StopPromptDelivered {
                            receipt_id: *receipt,
                            prompt: source,
                            ordinal,
                        },
                    },
                )?;
            }
        }
        SuperAgentSessionIntent::Input => {
            let event = event_by_id(conn, scope, source)?
                .ok_or_else(|| anyhow::anyhow!("missing input receipt"))?;
            let accepted = event
                .decode::<SuperAgentInputAccepted>()?
                .ok_or_else(|| anyhow::anyhow!("expected an intake receipt"))?;
            ensure!(
                accepted.matches_source(&event)
                    && accepted.matches_recipient(&SessionId::from(id), &evidence.owner)
                    && message.role == Role::User
                    && message.source() == MessageSource::SuperAgentInput
                    && message.platform_msg_id() == accepted.client_event_id,
                "invalid SuperAgentSession input"
            );
        }
    }
    Ok(())
}

// A completion has its own event. Only a waiting decision points at a question.
fn notification_question(
    row: &rusqlite::Row<'_>,
    notice: &NotificationRequested,
) -> Result<Option<AttemptId>> {
    let body: String = row.get("decision")?;
    if row.get::<_, String>("decision_kind")? == WorkCompleted::KIND {
        let done: WorkCompleted = serde_json::from_str(&body)?;
        ensure!(
            done.work_id == notice.work_id && done.result_version == notice.result_version,
            "SuperAgentSession completion mismatch"
        );
        return Ok(None);
    }
    let change: WorkStateChanged = serde_json::from_str(&body)?;
    ensure!(
        change.work_id == notice.work_id && change.version == notice.result_version,
        "SuperAgentSession decision mismatch"
    );
    match change.decision {
        Decision::Failed(_) => Ok(None),
        Decision::WaitingUser => {
            let end: AttemptEnded = serde_json::from_str(&row.get::<_, String>("attempt")?)?;
            ensure!(
                end.work_id == notice.work_id,
                "SuperAgentSession question mismatch"
            );
            Ok(Some(end.attempt_id))
        }
        _ => anyhow::bail!("unexpected SuperAgentSession decision"),
    }
}

// Follow the original decision, since an answer clears the current question.
pub(super) fn super_agent_session_links(
    conn: &Connection,
    id: &SessionId,
    first: i64,
    last: i64,
) -> Result<Vec<SuperAgentSessionMessageLink>> {
    let mut stmt = conn.prepare(
        r#"SELECT m.ordinal, m.session_id, m.platform_msg_id, e.*,
                  d.kind AS decision_kind, d.payload AS decision, a.payload AS attempt
           FROM session_messages m
           JOIN event_log e ON e.event_id=m.source_event_id
           LEFT JOIN event_log d ON d.event_id=e.cause_id AND d.scope=e.scope
             AND d.producer=?4 AND ((d.kind=?5 AND d.schema_version=?6)
                                     OR (d.kind=?9 AND d.schema_version=?10))
           LEFT JOIN event_log a ON a.event_id=d.cause_id AND a.scope=e.scope
             AND a.producer=?4 AND a.kind=?7 AND a.schema_version=?8
           WHERE m.session_id=?1 AND m.compaction_inserted=0 AND m.ordinal BETWEEN ?2 AND ?3 ORDER BY m.ordinal"#,
    )?;
    RowDecoder {
        table: "session_messages",
        key: "ordinal",
        decode: |row| {
            let event = (EVENT.decode)(row)?;
            let source = event.reference.id;
            let session_id = row.get::<_, String>("session_id")?;
            let origin = if let Some(notice) = event.decode::<NotificationRequested>()? {
                ensure!(
                    notice.super_agent_session_id.as_str() == session_id,
                    "wrong notification destination"
                );
                DeliveryOrigin::WorkNotification {
                    work: notice.work_id,
                    question: notification_question(row, &notice)?,
                }
            } else if let Some(decision) = event.decode::<SuperAgentInputDecided>()? {
                ensure!(
                    decision.matches_source(&event)
                        && decision.reply().is_some()
                        && row.get::<_, String>("platform_msg_id")?.is_empty(),
                    "mismatched reply"
                );
                let work = match decision.reply() {
                    Some(
                        HandledAs::Stop { work_id, .. } | HandledAs::StopPrompt { work_id, .. },
                    ) => Some(work_id),
                    _ => None,
                };
                DeliveryOrigin::SuperAgentReply {
                    receipt: decision.receipt_id,
                    work,
                }
            } else {
                let input = event
                    .decode::<SuperAgentInputAccepted>()?
                    .ok_or_else(|| anyhow::anyhow!("unexpected delivery source"))?;
                ensure!(
                    input.receipt_id == source
                        && input.super_agent_session_id.as_str() == session_id
                        && input.client_event_id == row.get::<_, String>("platform_msg_id")?,
                    "mismatched input receipt"
                );
                DeliveryOrigin::SuperAgentInput
            };
            Ok(SuperAgentSessionMessageLink {
                ordinal: row.get("ordinal")?,
                source,
                origin,
            })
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
        AttemptEnded::VERSION,
        WorkCompleted::KIND,
        WorkCompleted::VERSION,
    ])?)
}
