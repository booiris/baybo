use super::*;

pub(super) const MIME: &str = "text/plain; charset=utf-8";

pub(super) fn accepted(
    conn: &Connection,
    scope: &EventScope,
    key: &str,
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
    anyhow::ensure!(
        saved.matches_source(&event) && saved.client_event_id == key,
        "inconsistent receipt"
    );
    Ok(Some(saved))
}

pub(super) fn assigned_work(
    conn: &Connection,
    scope: &EventScope,
    source: EventId,
) -> anyhow::Result<Vec<WorkRow>> {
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
            Ok(work)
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

fn admission(
    tx: &Transaction<'_>,
    scope: &EventScope,
    input: &SuperAgentInputAccepted,
    limits: IntakeLimits,
    creates: u32,
) -> anyhow::Result<Option<InputCommit>> {
    if let Some(saved) = accepted(tx, scope, &input.client_event_id)? {
        return Ok(Some(InputCommit::Existing(saved)));
    }
    if creates > 0 {
        let open: u32 = tx.query_row(
            "SELECT count(*) FROM work_items WHERE scope=?1 AND state NOT IN ('Done','Failed','Cancelled')",
            [&scope.0], |row| row.get(0),
        )?;
        if creates > limits.open_work.saturating_sub(open) {
            return Ok(Some(InputCommit::Full));
        }
    }
    Ok(None)
}

pub(super) fn reserve(
    tx: &Transaction<'_>,
    scope: &EventScope,
    input: &SuperAgentInputAccepted,
    size: u64,
    planned_creates: u32,
    limits: IntakeLimits,
) -> anyhow::Result<InputCommit> {
    if let Some(existing) = admission(tx, scope, input, limits, planned_creates)? {
        return Ok(existing);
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
    assignments: &[Write],
    limits: IntakeLimits,
    now: DateTime<Utc>,
) -> anyhow::Result<InputCommit> {
    let creates = assignments
        .iter()
        .filter(|write| matches!(write.change, WorkChange::Create(_)))
        .count()
        .try_into()?;
    if let Some(existing) = admission(tx, scope, &input, limits, creates)? {
        return Ok(existing);
    }
    let receipt = input.receipt_id;
    anyhow::ensure!(
        material(tx, &uploader(scope, &input))?.is_some(),
        "missing staged input"
    );
    for write in assignments {
        let row = &write.row;
        anyhow::ensure!(
            row.scope == *scope
                && input.permits_assignment(row)
                && matches!(write.change, WorkChange::Create(id) | WorkChange::Wake(id) | WorkChange::Assign(id) if id == receipt),
            "inconsistent input assignment"
        );
        if write.save(tx)? != Commit::Saved {
            return Ok(InputCommit::Stale);
        }
    }
    append_in_tx(
        tx,
        receipt,
        &EventFact {
            scope: scope.clone(),
            dedup_key: SuperAgentInputAccepted::key(&input.client_event_id),
            cause: None,
            occurred_at: now,
            event: input,
        },
    )?;
    for write in assignments {
        write.publish(tx)?;
    }
    Ok(InputCommit::Saved)
}
