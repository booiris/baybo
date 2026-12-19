//! In-memory `TurnStore` for downstream tests.
//!
//! Gated behind the `test-support` cargo feature so it never ships in
//! release builds. Lives in `baybo-turn` (next to the row conversions it
//! pairs with) so crates that depend on `baybo-turn` can spin up a fake
//! store without pulling the sqlite adapter.

use std::collections::HashMap;

use async_trait::async_trait;
use baybo_model::{SessionId, TurnId};
use baybo_store::turn::{Result, TurnHeader, TurnUpdate, TurnUpgrade};
use baybo_store::{SessionTurnStats, StorageError, TurnRow, TurnStore};
use chrono::{DateTime, Utc};
use parking_lot::Mutex;

/// In-memory `TurnStore` for tests. Keyed by `row.header.id`.
#[derive(Debug, Default)]
pub struct MemoryTurnStore {
    turns: Mutex<HashMap<TurnId, TurnRow>>,
}

impl MemoryTurnStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.turns.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[async_trait]
impl TurnStore for MemoryTurnStore {
    async fn create(&self, turn: &TurnRow) -> Result<()> {
        if let std::collections::hash_map::Entry::Vacant(slot) =
            self.turns.lock().entry(turn.header.id)
        {
            slot.insert(turn.clone());
        } else {
            return Err(StorageError::Conflict(turn.header.id.to_string()));
        }
        Ok(())
    }

    async fn get(&self, turn_id: &TurnId) -> Result<Option<TurnRow>> {
        Ok(self.turns.lock().get(turn_id).cloned())
    }

    async fn header(&self, id: &TurnId) -> Result<Option<TurnHeader>> {
        Ok(self.turns.lock().get(id).map(|r| r.header.clone()))
    }

    async fn active_headers(&self, session: &SessionId) -> Result<Vec<TurnHeader>> {
        Ok(self
            .turns
            .lock()
            .values()
            .map(|r| &r.header)
            .filter(|h| &h.session_id == session && h.ended_at.is_none())
            .cloned()
            .collect())
    }

    async fn active_child_ids(&self, parent: &TurnId) -> Result<Vec<TurnId>> {
        Ok(self
            .turns
            .lock()
            .values()
            .map(|r| &r.header)
            .filter(|h| h.parent_turn_id.as_ref() == Some(parent) && h.ended_at.is_none())
            .map(|h| h.id)
            .collect())
    }

    async fn transition(&self, update: TurnUpdate, upgrade: Option<TurnUpgrade>) -> Result<bool> {
        let mut turns = self.turns.lock();
        let row = turns
            .get_mut(&update.id)
            .ok_or_else(|| StorageError::NotFound(update.id.to_string()))?;
        if row.header.status_kind != update.expected_status
            || row.header.origin.is_none() != upgrade.is_some()
        {
            return Ok(false);
        }
        if let Some(old) = upgrade {
            row.header.origin = Some(old.origin);
            row.header.kind = old.kind;
            row.header.created_at = old.created_at;
            row.input = old.input;
            row.emitted_span_ids = old.emitted_span_ids;
        }
        row.header.status_kind = update.status_kind;
        row.header.started_at = update.started_at;
        row.header.ended_at = update.ended_at;
        row.status_detail = update.status_detail;
        row.final_result = update.final_result;
        Ok(true)
    }

    async fn list_by_session(&self, session_id: &SessionId) -> Result<Vec<TurnRow>> {
        Ok(self
            .turns
            .lock()
            .values()
            .filter(|j| &j.header.session_id == session_id)
            .cloned()
            .collect())
    }

    async fn list_active_by_session(&self, session_id: &SessionId) -> Result<Vec<TurnRow>> {
        Ok(self
            .turns
            .lock()
            .values()
            .filter(|j| &j.header.session_id == session_id && j.header.ended_at.is_none())
            .cloned()
            .collect())
    }

    async fn sessions_with_live_turns(&self) -> Result<Vec<SessionId>> {
        let mut out: Vec<SessionId> = self
            .turns
            .lock()
            .values()
            .filter(|j| j.header.ended_at.is_none())
            .map(|j| j.header.session_id.clone())
            .collect();
        out.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        out.dedup();
        Ok(out)
    }

    async fn list_by_status_kind(&self, status_kind: &str) -> Result<Vec<TurnRow>> {
        Ok(self
            .turns
            .lock()
            .values()
            .filter(|j| j.header.status_kind == status_kind)
            .cloned()
            .collect())
    }

    async fn list_recoverable(&self) -> Result<Vec<TurnRow>> {
        Ok(self
            .turns
            .lock()
            .values()
            .filter(|j| j.header.ended_at.is_none())
            .cloned()
            .collect())
    }

    async fn list_children(&self, parent_turn_id: &TurnId) -> Result<Vec<TurnRow>> {
        Ok(self
            .turns
            .lock()
            .values()
            .filter(|j| j.header.parent_turn_id.as_ref() == Some(parent_turn_id))
            .cloned()
            .collect())
    }

    async fn list_all(&self) -> Result<Vec<TurnRow>> {
        Ok(self.turns.lock().values().cloned().collect())
    }

    async fn list_page(
        &self,
        status_kind: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<TurnRow>, usize)> {
        let mut rows: Vec<TurnRow> = self
            .turns
            .lock()
            .values()
            .filter(|j| status_kind.is_none_or(|k| j.header.status_kind == k))
            .cloned()
            .collect();
        rows.sort_by_key(|j| std::cmp::Reverse(j.header.created_at));
        let total = rows.len();
        let page = rows.into_iter().skip(offset).take(limit).collect();
        Ok((page, total))
    }

    async fn count_by_status_kind(&self, status_kind: &str) -> Result<usize> {
        Ok(self
            .turns
            .lock()
            .values()
            .filter(|j| j.header.status_kind == status_kind)
            .count())
    }

    async fn session_turn_stats(&self) -> Result<Vec<SessionTurnStats>> {
        let mut by_session: HashMap<SessionId, (usize, DateTime<Utc>, String)> = HashMap::new();
        for j in self.turns.lock().values() {
            let entry = by_session.entry(j.header.session_id.clone()).or_insert((
                0,
                j.header.created_at,
                j.header.status_kind.clone(),
            ));
            entry.0 += 1;
            if j.header.created_at >= entry.1 {
                entry.1 = j.header.created_at;
                entry.2 = j.header.status_kind.clone();
            }
        }
        Ok(by_session
            .into_iter()
            .map(
                |(session_id, (turn_count, _, latest_status_kind))| SessionTurnStats {
                    session_id,
                    turn_count,
                    latest_status_kind,
                },
            )
            .collect())
    }
}
