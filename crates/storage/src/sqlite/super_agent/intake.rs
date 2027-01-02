use super::*;

pub(super) const MIME: &str = "text/plain; charset=utf-8";

fn accepted(
    conn: &Connection,
    scope: &EventScope,
    key: Uuid,
) -> anyhow::Result<Option<SuperAgentInputAccepted>> {
    let Some(event) = lookup_for(
        conn,
        scope,
        SuperAgentInputAccepted::PRODUCER,
        SuperAgentInputAccepted::key(key),
    )?
    else {
        return Ok(None);
    };
    let saved: SuperAgentInputAccepted = decode(&event)?;
    anyhow::ensure!(saved.matches_source(&event), "inconsistent receipt");
    Ok(Some(saved))
}

fn assigned_work(
    conn: &Connection,
    scope: &EventScope,
    source: EventId,
) -> anyhow::Result<Vec<(WorkInputAssigned, WorkRow)>> {
    let mut stmt = conn.prepare(
        r#"SELECT e.*, w.* FROM event_log e
           LEFT JOIN work_items w ON w.scope=e.scope AND w.work_id=e.subject_id
           WHERE e.scope=?1 AND e.cause_id=?2 AND e.producer=?3 AND e.kind=?4
           ORDER BY e.seq"#,
    )?;
    RowDecoder {
        table: EVENT.table,
        key: EVENT.key,
        decode: |row| {
            let event = (EVENT.decode)(row)?;
            let work = (WORK.decode)(row)?;
            let assignment = checked_assignment(&event, work.id)?;
            anyhow::ensure!(
                assignment.input_seq <= work.input_seq,
                "inconsistent assignment sequence"
            );
            Ok((assignment, work))
        },
    }
    .complete(stmt.query(params![
        scope.0,
        source.to_string(),
        WorkInputAssigned::PRODUCER,
        WorkInputAssigned::KIND,
    ])?)
}

fn prefix(scope: &EventScope) -> String {
    format!("intake:{}:", scope.0)
}

// Scopes can themselves contain ':'. Only the fixed-width UUID:ULID suffix
// may follow the prefix, even when another scope shares the same index range.
const SCOPED_MATERIALS: &str = r#"SELECT uploader_identity, size FROM blobs
    WHERE uploader_identity >= ?1 AND uploader_identity < ?2
      AND length(CAST(uploader_identity AS BLOB)) = ?3"#;

fn uploader_range(scope: &EventScope) -> anyhow::Result<(String, String, i64)> {
    let lower = prefix(scope);
    let upper = format!("{lower}\u{7f}");
    let width = lower.len() + uuid::fmt::Hyphenated::LENGTH + 1 + ulid::ULID_LEN;
    Ok((lower, upper, width.try_into()?))
}

pub(super) fn uploader(scope: &EventScope, input: &SuperAgentInputAccepted) -> String {
    format!(
        "{}{}:{}",
        prefix(scope),
        input.material_id,
        input.receipt_id
    )
}

pub(super) fn material(conn: &Connection, owner: &str) -> anyhow::Result<Option<String>> {
    let mut stmt = conn
        .prepare("SELECT blob_id FROM blobs WHERE uploader_identity=?1 AND mime_type=?2 LIMIT 2")?;
    let mut rows = stmt.query(params![owner, MIME])?;
    let id = rows.next()?.map(|r| r.get(0)).transpose()?;
    Ok(if rows.next()?.is_none() { id } else { None })
}

pub(super) fn usage(conn: &Connection, scope: &EventScope) -> anyhow::Result<MaterialUsage> {
    let (lower, upper, width) = uploader_range(scope)?;
    let (count, bytes, unreferenced_count, unreferenced_bytes): (i64, i64, i64, i64) = conn
        .query_row(
            &r#"WITH scoped AS ({{scoped}}), materials AS (
             SELECT size, uploader_identity NOT IN (
                 SELECT ?1 || (payload ->> '$.material_id') || ':' || event_id
                 FROM event_log WHERE scope=?4 AND producer=?5 AND kind=?6
             ) AS unreferenced FROM scoped
           )
           SELECT count(*), coalesce(sum(size),0), count(*) FILTER (WHERE unreferenced),
                  coalesce(sum(size) FILTER (WHERE unreferenced),0) FROM materials"#
                .replace("{{scoped}}", SCOPED_MATERIALS),
            params![
                lower,
                upper,
                width,
                scope.0,
                SuperAgentInputAccepted::PRODUCER,
                SuperAgentInputAccepted::KIND
            ],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
    Ok(MaterialUsage {
        count: count.try_into()?,
        bytes: bytes.try_into()?,
        unreferenced_count: unreferenced_count.try_into()?,
        unreferenced_bytes: unreferenced_bytes.try_into()?,
    })
}

pub(super) fn reserve(
    tx: &Transaction<'_>,
    scope: &EventScope,
    input: &SuperAgentInputAccepted,
    size: u64,
    limits: IntakeLimits,
) -> anyhow::Result<InputCommit> {
    if let Some(saved) = accepted(tx, scope, input.client_uuid()?)? {
        return Ok(InputCommit::Existing(saved));
    }
    let (lower, upper, width) = uploader_range(scope)?;
    let (count, bytes): (u32, i64) = tx.query_row(
        &format!("SELECT count(*), coalesce(sum(size),0) FROM ({SCOPED_MATERIALS})"),
        params![lower, upper, width],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if count >= limits.materials
        || u64::try_from(bytes)?.saturating_add(size) > limits.material_bytes
    {
        return Ok(InputCommit::Full);
    }
    // Reserve before filesystem I/O. A crash leaves a charged, unreferenced object.
    SqliteBlobStore::insert_metadata(
        tx,
        &input.content_digest,
        MIME,
        size,
        Some(&uploader(scope, input)),
    )?;
    Ok(InputCommit::Saved)
}

pub(super) fn accept(
    tx: &Transaction<'_>,
    scope: &EventScope,
    input: SuperAgentInputAccepted,
) -> anyhow::Result<InputCommit> {
    if let Some(saved) = accepted(tx, scope, input.client_uuid()?)? {
        return Ok(InputCommit::Existing(saved));
    }
    let receipt = input.receipt_id;
    anyhow::ensure!(
        material(tx, &uploader(scope, &input))?.is_some(),
        "missing staged input"
    );
    append_in_tx(
        tx,
        receipt,
        &EventFact {
            scope: scope.clone(),
            dedup_key: SuperAgentInputAccepted::key(input.client_uuid()?),
            cause: None,
            occurred_at: Utc::now(),
            event: input,
        },
    )?;
    Ok(InputCommit::Saved)
}

fn checked_ordinal(
    row: &rusqlite::Row<'_>,
    input: &SuperAgentInputAccepted,
) -> anyhow::Result<i64> {
    anyhow::ensure!(
        row.get::<_, String>("role")? == baybo_model::Role::User.as_str()
            && row.get::<_, String>("source")?
                == baybo_model::MessageSource::SuperAgentInput.as_str()
            && row.get::<_, String>("platform_msg_id")? == input.client_event_id
            && !row.get::<_, bool>("compaction_inserted")?,
        "invalid input echo"
    );
    Ok(row.get("ordinal")?)
}

fn echo_ordinal(conn: &Connection, input: &SuperAgentInputAccepted) -> anyhow::Result<Option<i64>> {
    let session = input.super_agent_session_id.as_str();
    let mut stmt = conn.prepare(
        r#"SELECT ordinal, role, source, platform_msg_id, compaction_inserted
           FROM session_messages WHERE session_id=?1 AND source_event_id=?2"#,
    )?;
    let mut rows = stmt.query(params![session, input.receipt_id.to_string()])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    crate::sqlite::session::super_agent_session::check_binding(conn, session, &input.owner)?;
    Ok(Some(checked_ordinal(row, input)?))
}

pub(super) fn pending(
    conn: &Connection,
    scope: &EventScope,
    owner: &str,
    session: &SessionId,
    after: EventPosition,
    limit: u32,
) -> anyhow::Result<Vec<EchoedInput>> {
    let mut stmt = conn.prepare(
        r#"SELECT e.*, m.ordinal, m.role, m.source, m.platform_msg_id, m.compaction_inserted
           FROM event_log e
           JOIN session_messages m ON m.session_id=?1 AND m.source_event_id=e.event_id
           WHERE e.scope=?2 AND e.producer=?3 AND e.kind=?4 AND e.seq>?5
             AND NOT EXISTS (SELECT 1 FROM event_log d WHERE d.scope=e.scope
                   AND d.cause_id=e.event_id AND d.producer=?6 AND d.kind=?7)
           ORDER BY e.seq LIMIT ?8"#,
    )?;
    let mut rows = stmt.query(params![
        session.as_str(),
        scope.0,
        SuperAgentInputAccepted::PRODUCER,
        SuperAgentInputAccepted::KIND,
        after.0,
        SuperAgentInputDecided::PRODUCER,
        SuperAgentInputDecided::KIND,
        limit
    ])?;
    let mut pending = Vec::new();
    while let Some(row) = rows.next()? {
        let event = (EVENT.decode)(row)?;
        let input: SuperAgentInputAccepted = decode(&event)?;
        anyhow::ensure!(
            input.matches_source(&event) && input.matches_recipient(session, owner),
            "inconsistent input receipt"
        );
        pending.push(EchoedInput {
            source: event.reference,
            ordinal: checked_ordinal(row, &input)?,
        });
    }
    if !pending.is_empty() {
        crate::sqlite::session::super_agent_session::check_binding(conn, session.as_str(), owner)?;
    }
    Ok(pending)
}

pub(super) fn snapshot(
    conn: &Connection,
    scope: &EventScope,
    input: &SuperAgentInputAccepted,
) -> anyhow::Result<InputSnapshot> {
    let id = input.receipt_id;
    let ordinal = echo_ordinal(conn, input)?;
    let decision = if let Some(event) = lookup_for(
        conn,
        scope,
        SuperAgentInputDecided::PRODUCER,
        SuperAgentInputDecided::key(id),
    )? {
        let decision: SuperAgentInputDecided = decode(&event)?;
        anyhow::ensure!(
            event.cause == Some(id)
                && decision.receipt_id == id
                && Some(decision.ordinal) == ordinal,
            "inconsistent input decision"
        );
        Some(decision)
    } else {
        None
    };
    let mut assignments = assigned_work(conn, scope, id)?;
    restore_denials(conn, assignments.iter_mut().map(|(_, row)| row))?;
    Ok(InputSnapshot {
        ordinal,
        decision,
        assignments,
    })
}

pub(super) fn decide(
    tx: &Transaction<'_>,
    scope: &EventScope,
    input: &SuperAgentInputAccepted,
    decision: &SuperAgentInputDecided,
    writes: &[Write],
    open_limit: u32,
    now: DateTime<Utc>,
) -> anyhow::Result<Commit> {
    let receipt = input.receipt_id;
    anyhow::ensure!(
        decision.receipt_id == receipt
            && accepted(tx, scope, input.client_uuid()?)?.as_ref() == Some(input)
            && echo_ordinal(tx, input)? == Some(decision.ordinal),
        "missing receipt or user echo"
    );
    let key = SuperAgentInputDecided::key(receipt);
    if lookup_for(tx, scope, SuperAgentInputDecided::PRODUCER, key.clone())?.is_some() {
        return Ok(Commit::Stale);
    }
    if let DecisionOrigin::Route { turn_id, .. } = &decision.origin {
        let present: bool = tx.query_row(
            r#"SELECT EXISTS(SELECT 1 FROM turns WHERE id=?1 AND session_id=?2
                AND kind='super_agent_route' AND origin='super_agent_session'
                AND CASE WHEN ?3 THEN status_kind IN ('failed','cancelled')
                         ELSE status_kind='completed' END)"#,
            params![
                turn_id.to_string(),
                input.super_agent_session_id.as_str(),
                matches!(decision.reply(), Some(HandledAs::Unavailable))
            ],
            |row| row.get(0),
        )?;
        anyhow::ensure!(present, "missing terminal routing turn");
    }
    if let Some(
        kind @ (HandledAs::StopPrompt { work_id, version }
        | HandledAs::Stop {
            work_id, version, ..
        }),
    ) = decision.reply()
    {
        let current: bool = tx.query_row(
            r#"SELECT EXISTS(SELECT 1 FROM work_items WHERE scope=?1 AND grant_owner=?2 AND
               super_agent_session_id=?3 AND grant_channel=?4 AND work_id=?5 AND version=?6)"#,
            params![
                scope.0,
                input.owner,
                input.super_agent_session_id.as_str(),
                ChannelType::OWNER,
                work_id.to_string(),
                i64::try_from(version)?
            ],
            |row| row.get(0),
        )?;
        if !current {
            return Ok(Commit::Stale);
        }
        if let HandledAs::Stop { prompt, .. } = kind {
            let event = event_by_id(tx, scope, prompt)?
                .ok_or_else(|| anyhow::anyhow!("missing stop question"))?;
            let request: SuperAgentInputDecided = decode(&event)?;
            let visible: bool=tx.query_row(
                r#"SELECT EXISTS(SELECT 1 FROM session_messages m
                WHERE m.session_id=?1 AND m.source_event_id=?2 AND m.ordinal<?3
                  AND m.source=?4 AND m.role='assistant' AND m.compaction_inserted=0
                  AND NOT EXISTS (SELECT 1 FROM session_messages later
                    WHERE later.session_id=m.session_id AND later.ordinal>m.ordinal AND later.ordinal<?3
                      AND later.compaction_inserted=0 AND later.source_event_id IS NOT NULL))"#,
                params![input.super_agent_session_id.as_str(),prompt.to_string(),decision.ordinal,
                    baybo_model::MessageSource::SuperAgentReply.as_str()], |row|row.get(0))?;
            if !visible
                || !request.matches_source(&event)
                || request.reply() != Some(HandledAs::StopPrompt { work_id, version })
            {
                return Ok(Commit::Stale);
            }
        }
    }
    let creates = writes
        .iter()
        .filter(|write| matches!(write.change, WorkChange::Create(_)))
        .count();
    if creates > 0 {
        let open: u32 = tx.query_row(
            "SELECT count(*) FROM work_items WHERE scope=?1 AND state NOT IN ('Done','Failed','Cancelled')",
            [&scope.0], |row| row.get(0),
        )?;
        if u32::try_from(creates)? > open_limit.saturating_sub(open) {
            return Ok(Commit::AtCapacity);
        }
    }
    let actions = decision.disposition.actions();
    anyhow::ensure!(actions.len() == writes.len(), "missing input assignments");
    for (write, action) in writes.iter().zip(actions) {
        let row = &write.row;
        anyhow::ensure!(
            row.scope == *scope
                && input.matches_work(row)
                && row.id == action.work_id()
                && matches!(write.change, WorkChange::Create(id) | WorkChange::Wake(id) | WorkChange::Assign(id) if id == receipt),
            "inconsistent input assignment"
        );
        if write.save(tx)? != Commit::Saved {
            return Ok(Commit::Stale);
        }
        write.publish(tx)?;
    }
    append_in_tx(
        tx,
        EventId::new(),
        &EventFact {
            scope: scope.clone(),
            dedup_key: key,
            cause: Some(receipt),
            occurred_at: now,
            event: decision.clone(),
        },
    )?;
    Ok(Commit::Saved)
}
