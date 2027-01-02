//! `TurnLifecycle` — thin orchestration layer over `TurnStore` for the
//! Turn state machine. See `docs/modules/turn.md` for the design.

use std::sync::Arc;

use crate::cancellation_registry::{TurnCancellationGuard, TurnCancellationRegistry};
use crate::{
    CancelReason, Turn, TurnError, TurnIdle, TurnInputKind, TurnOutput, TurnSpec, TurnStatusKind,
};
use crate::{CancellationDetails, TurnReason, TurnStatus, store::TurnState};
use baybo_model::{SessionId, SpanId, TurnId};
use baybo_store::{StorageError, TurnStore};
use chrono::Utc;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

type Result<T> = std::result::Result<T, TurnError>;

/// Process-wide capacity for the lifecycle-event broadcast bus.
///
/// Sized to absorb the burst a multi-turn subagent fan-out can produce
/// without lagging the parent's wait loop. Subscribers that lag still
/// reconcile against the store (`list_by_session` /
/// `active_turn_started_at`) so dropped events don't cause lost
/// terminations or stale turn state — capacity is a latency knob, not
/// correctness.
const TURN_LIFECYCLE_EVENT_CAPACITY: usize = 256;

/// Which lifecycle transition a [`TurnLifecycleEvent`] marks. The bus
/// publishes the `Pending → InProgress` **start** edge and the three
/// terminal edges; the intermediate `stuck` / `recover` transitions are
/// not published (rare maintenance moves; the store stays the source of
/// truth for them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnPhase {
    Started,
    /// `reply_ordinal` is the persisted `session_messages.ordinal` of the
    /// completing turn's reply, carried so the push dispatcher reads exactly that
    /// row off the event (no read-after-write poll). `None` when the completed
    /// turn produced no message reply (maintenance / subagent) or ran with no
    /// durable store — the ordinal only ever rides this edge, so the absence
    /// lives on the variant, not as a field on every other phase.
    Completed {
        reply_ordinal: Option<i64>,
    },
    Failed,
    Cancelled,
}

impl TurnPhase {
    /// The terminal turn status this phase denotes, or `None` for
    /// [`TurnPhase::Started`] — lets a terminal-only consumer (the
    /// subagent waiter) filter out the start edge in one match.
    pub fn terminal_status(&self) -> Option<TurnStatusKind> {
        match self {
            TurnPhase::Started => None,
            TurnPhase::Completed { .. } => Some(TurnStatusKind::Completed),
            TurnPhase::Failed => Some(TurnStatusKind::Failed),
            TurnPhase::Cancelled => Some(TurnStatusKind::Cancelled),
        }
    }
}

/// A turn lifecycle transition published by `TurnLifecycle` on the
/// broadcast bus: the `Pending → InProgress` start edge and the three
/// terminal edges. Carries the minimum identifiers a subscriber needs to
/// filter without going back to the store: the `TurnId`, its session, and
/// the optional parent for hierarchy-scoped waits (subagent path).
///
/// Subagent waiters and Work scheduling observe terminal edges. The
/// turn-state projector recomputes activity on either edge.
#[derive(Debug, Clone)]
pub struct TurnLifecycleEvent {
    pub turn_id: TurnId,
    pub session_id: SessionId,
    pub parent_turn_id: Option<TurnId>,
    pub phase: TurnPhase,
    /// Input class of the turn. Lets the push dispatcher filter to real user
    /// turns (`kind == UserChat`) without re-fetching the Turn.
    pub kind: TurnInputKind,
}

pub enum TurnStart {
    Started(TurnCancellationGuard),
    Active(Turn),
    Terminal(Turn),
}

/// Coordinates execution ownership, conditional writes and notifications.
pub struct TurnLifecycle {
    store: Arc<dyn TurnStore>,
    /// Process-wide registry of `TurnId → CancellationToken` for
    /// in-flight turns. `cancel()` trips the matching token (if any)
    /// in addition to flipping the DB row.
    cancellation: Arc<TurnCancellationRegistry>,
    /// Fire-and-forget bus for lifecycle transitions (start + terminal).
    /// The subagent runtime subscribes to unblock the parent on a child's
    /// terminal edge; the turn-state projector subscribes to drive the
    /// web chat's per-session turn activity off both edges.
    lifecycle_events: broadcast::Sender<TurnLifecycleEvent>,
}

impl TurnLifecycle {
    pub fn new(store: Arc<dyn TurnStore>) -> Self {
        let (lifecycle_events, _rx) = broadcast::channel(TURN_LIFECYCLE_EVENT_CAPACITY);
        Self {
            store,
            cancellation: Arc::new(TurnCancellationRegistry::default()),
            lifecycle_events,
        }
    }

    /// Subscribe to lifecycle events (start + terminal). Subscribers must
    /// reconcile against the store on
    /// `broadcast::error::RecvError::Lagged` — a dropped event is not
    /// re-published (the subagent waiter re-checks via the store; the
    /// turn-state projector recomputes on the next event, with the
    /// Subscribe snapshot covering the gap).
    pub fn subscribe_lifecycle_events(&self) -> broadcast::Receiver<TurnLifecycleEvent> {
        self.lifecycle_events.subscribe()
    }

    /// Allocate a fresh ID for callers that never redeliver.
    pub async fn begin_fresh(
        &self,
        spec: TurnSpec,
        token: &CancellationToken,
    ) -> Result<(TurnId, TurnCancellationGuard)> {
        let id = TurnId::new();
        match self.begin_turn(id, spec, token).await? {
            TurnStart::Started(guard) => Ok((id, guard)),
            TurnStart::Active(_) | TurnStart::Terminal(_) => Err(TurnError::AlreadyRunning(id)),
        }
    }

    /// Keep the parent registration live while owned tasks finish cleanup.
    /// Call only from inside the admitted Turn scope.
    pub fn retain_execution(&self, id: TurnId) -> TurnCancellationGuard {
        self.cancellation.track(id)
    }

    /// Includes delivery before insert and cleanup after the terminal write.
    /// Absence alone is not an exit fence. Only the sole dispatcher may use
    /// it to re-send a *missing* Turn with the original identity.
    pub fn is_execution_tracked(&self, id: &TurnId) -> bool {
        self.cancellation.tracks(id)
    }

    /// Only the insert winner may enter execution. Keep its guard until
    /// the body and terminal write have both unwound.
    pub async fn begin_turn(
        &self,
        id: TurnId,
        spec: TurnSpec,
        token: &CancellationToken,
    ) -> Result<TurnStart> {
        let guard = self.cancellation.track(id);
        let turn = Turn::with_id(id, spec);
        if let Some(existing) = self.insert_or_load(&turn).await? {
            return Ok(if existing.is_terminal() {
                TurnStart::Terminal(existing)
            } else {
                TurnStart::Active(existing)
            });
        }
        guard.register(token)?;
        if !token.is_cancelled()
            && let Err(error) = self.start_state(TurnState::from_turn(&turn)).await
            && !token.is_cancelled()
        {
            let _ = self.fail(&id, format!("start failed: {error}")).await;
            return Err(error);
        }
        if token.is_cancelled() {
            self.cancel(&id, CancelReason::ParentCancelled, Vec::new())
                .await?;
            return Err(TurnError::CancelledBeforeStart(id));
        }
        Ok(TurnStart::Started(guard))
    }

    /// Stop a known delivery even before its first arrival. A cancelled
    /// insert consumes the ID permanently without registering an execution.
    pub async fn cancel_or_create(
        &self,
        id: TurnId,
        spec: TurnSpec,
        reason: CancelReason,
    ) -> Result<()> {
        let mut turn = Turn::with_id(id, spec);
        let _ = turn.cancel(reason, Vec::new())?;
        if self.insert_or_load(&turn).await?.is_some() {
            self.cancel(&id, reason, Vec::new()).await?;
        } else {
            self.publish(&TurnState::from_turn(&turn), TurnPhase::Cancelled);
        }
        Ok(())
    }

    async fn insert_or_load(&self, turn: &Turn) -> Result<Option<Turn>> {
        match self.store.create(&turn.to_row()?).await {
            Ok(()) => Ok(None),
            Err(StorageError::Conflict(_)) => {
                let existing = self.load_turn(&turn.id).await?;
                if !existing.matches_identity(
                    &turn.session_id,
                    turn.origin,
                    turn.parent_turn_id,
                    &turn.input,
                ) {
                    return Err(TurnError::IdentityConflict(turn.id));
                }
                Ok(Some(existing))
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Create a pending row for fixtures. Execution uses [`Self::begin_turn`].
    #[cfg(any(test, feature = "test-support"))]
    pub async fn start_turn(
        &self,
        session_id: SessionId,
        origin: baybo_model::TriggerKind,
        input: crate::TurnInput,
        parent_turn_id: Option<TurnId>,
    ) -> Result<Turn> {
        let turn = Turn::new(session_id, origin, input, parent_turn_id);
        self.store.create(&turn.to_row()?).await?;
        Ok(turn)
    }

    pub async fn start(&self, turn_id: &TurnId) -> Result<()> {
        self.start_state(self.load_state(turn_id).await?).await
    }

    async fn start_state(&self, state: TurnState) -> Result<()> {
        state.status.require(TurnStatusKind::Pending, state.id)?;
        self.apply(
            state,
            TurnStatus::InProgress,
            None,
            Some(TurnPhase::Started),
        )
        .await
    }

    pub async fn complete(&self, turn_id: &TurnId, output: TurnOutput) -> Result<()> {
        let reply_ordinal = match &output {
            TurnOutput::Message { ordinal, .. } => *ordinal,
            TurnOutput::Structured { .. } => None,
        };
        self.apply(
            self.load_state(turn_id).await?,
            TurnStatus::Completed,
            Some(output),
            Some(TurnPhase::Completed { reply_ordinal }),
        )
        .await
    }

    pub async fn fail(&self, turn_id: &TurnId, reason: impl Into<String>) -> Result<()> {
        self.apply(
            self.load_state(turn_id).await?,
            TurnStatus::Failed(TurnReason {
                reason: reason.into(),
            }),
            None,
            Some(TurnPhase::Failed),
        )
        .await
    }

    /// Signal the owner before the durable write. Already-terminal turns
    /// are unchanged, including when another writer wins the race.
    pub async fn cancel(
        &self,
        turn_id: &TurnId,
        reason: CancelReason,
        partial_artifacts: Vec<SpanId>,
    ) -> Result<()> {
        let turn = self.load_state(turn_id).await?;
        self.cancel_loaded(turn, reason, partial_artifacts, None)
            .await?;
        Ok(())
    }

    /// Recovery backdates the end to the last observed activity or actor
    /// crash. Returns true only when this call committed the cancellation.
    pub async fn cancel_at(
        &self,
        turn_id: &TurnId,
        reason: CancelReason,
        partial_artifacts: Vec<SpanId>,
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool> {
        let turn = self.load_state(turn_id).await?;
        self.cancel_loaded(turn, reason, partial_artifacts, Some(at))
            .await
    }

    async fn cancel_loaded(
        &self,
        mut turn: TurnState,
        reason: CancelReason,
        artifacts: Vec<SpanId>,
        at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<bool> {
        if turn.status.is_terminal() {
            // Another lifecycle can commit cancellation without reaching this owner.
            if at.is_none() && turn.status == TurnStatusKind::Cancelled {
                self.cancellation.cancel(&turn.id, reason, artifacts);
            }
            return Ok(false);
        }
        let (reason, artifacts) = if at.is_some() {
            (reason, artifacts)
        } else {
            self.cancellation.cancel(&turn.id, reason, artifacts)
        };
        let target = TurnStatus::Cancelled(CancellationDetails {
            reason,
            partial_artifacts: artifacts,
        });
        while !turn.status.is_terminal() {
            if self
                .commit(
                    &turn,
                    &target,
                    None,
                    at.unwrap_or_else(Utc::now),
                    Some(TurnPhase::Cancelled),
                )
                .await?
            {
                return Ok(true);
            }
            // Start or recovery can win the first write. A cancellation
            // remains valid against the new non-terminal state.
            turn = self.load_state(&turn.id).await?;
        }
        Ok(false)
    }

    /// Check the durable fence before looking for the scope. Every local
    /// execution is tracked before insert, so a terminal row with no scope
    /// cannot acquire a new owner on redelivery.
    pub async fn wait_until_idle(
        &self,
        id: &TurnId,
        timeout: std::time::Duration,
    ) -> Result<TurnIdle> {
        let deadline = tokio::time::Instant::now() + timeout;
        let Ok(row) = tokio::time::timeout_at(deadline, self.state(id)).await else {
            return Ok(TurnIdle::TimedOut);
        };
        let Some(turn) = row? else {
            return Ok(TurnIdle::Unconfirmed);
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        Ok(
            match self.cancellation.wait_until_idle(id, remaining).await {
                TurnIdle::Unconfirmed if turn.status.is_terminal() => TurnIdle::Exited,
                outcome => outcome,
            },
        )
    }

    /// Check descendants after the root has drained. A crash can leave a
    /// terminal parent with an open grandchild if boot repair only partly
    /// succeeded. A terminal child may itself still hold a cleanup guard.
    pub async fn wait_until_tree_idle(
        &self,
        id: &TurnId,
        timeout: std::time::Duration,
    ) -> Result<TurnIdle> {
        let deadline = tokio::time::Instant::now() + timeout;
        let check = async {
            let mut pending = vec![*id];
            while let Some(parent) = pending.pop() {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                let idle = self.wait_until_idle(&parent, remaining).await?;
                if idle != TurnIdle::Exited {
                    return Ok(idle);
                }
                for child in self.list_children(&parent).await? {
                    if !child.is_terminal() {
                        return Ok(TurnIdle::Unconfirmed);
                    }
                    pending.push(child.id);
                }
            }
            Ok(TurnIdle::Exited)
        };
        tokio::time::timeout_at(deadline, check)
            .await
            .unwrap_or(Ok(TurnIdle::TimedOut))
    }

    pub async fn stuck(&self, turn_id: &TurnId, reason: impl Into<String>) -> Result<()> {
        let reason = reason.into();
        self.apply(
            self.load_state(turn_id).await?,
            TurnStatus::Stuck(TurnReason { reason }),
            None,
            None,
        )
        .await
    }

    pub async fn recover(&self, turn_id: &TurnId, _reason: impl Into<String>) -> Result<()> {
        let state = self.load_state(turn_id).await?;
        state.status.require(TurnStatusKind::Stuck, state.id)?;
        self.apply(state, TurnStatus::InProgress, None, None).await
    }

    pub async fn get(&self, turn_id: &TurnId) -> Result<Option<Turn>> {
        self.store
            .get(turn_id)
            .await?
            .map(Turn::from_row)
            .transpose()
    }

    /// List turns, optionally filtered by status discriminator. Newest
    /// `created_at` first.
    pub async fn list(&self, status: Option<TurnStatusKind>) -> Result<Vec<Turn>> {
        let mut rows = match status {
            Some(k) => self.store.list_by_status_kind(k.as_snake_case()).await?,
            None => self.store.list_all().await?,
        };
        rows.sort_by_key(|b| std::cmp::Reverse(b.header.created_at));
        rows.into_iter().map(Turn::from_row).collect()
    }

    /// List every non-terminal turn (`Pending` / `InProgress` / `Stuck`)
    /// in one query. One trip to the store instead of three —
    /// `QueryApi::find_recoverable_turns` used to call `list(Some(k))`
    /// for each kind serially.
    pub async fn list_recoverable(&self) -> Result<Vec<Turn>> {
        self.store
            .list_recoverable()
            .await?
            .into_iter()
            .map(Turn::from_row)
            .collect()
    }

    /// List turns scoped to one session. Hits the `idx_turns_session`
    /// index instead of scanning the full table. Newest first.
    pub async fn list_by_session(
        &self,
        session_id: &baybo_model::SessionId,
        status: Option<TurnStatusKind>,
    ) -> Result<Vec<Turn>> {
        let mut turns = self
            .store
            .list_by_session(session_id)
            .await?
            .into_iter()
            .map(Turn::from_row)
            .collect::<Result<Vec<_>>>()?;
        if let Some(k) = status {
            turns.retain(|j| j.status.kind() == k);
        }
        turns.sort_by_key(|b| std::cmp::Reverse(b.created_at));
        Ok(turns)
    }

    /// The newest execution of this run in its assigned session. A later
    /// interrupted attempt supersedes even an earlier terminal one.
    pub async fn latest_issue_run(
        &self,
        session: &SessionId,
        run: &baybo_model::IssueRunId,
    ) -> Result<Option<(Turn, chrono::DateTime<Utc>)>> {
        let mut rows = self.store.list_by_session_for_recovery(session).await?;
        rows.sort_by_key(|row| std::cmp::Reverse((row.header.created_at, row.header.id)));
        for row in rows {
            let turn = Turn::from_row(row)?;
            if let Some(at) = turn.issue_run_briefed_at(run) {
                return Ok(Some((turn, at)));
            }
        }
        Ok(None)
    }

    /// Per-session turn aggregates (count + latest status kind) in one
    /// grouped store query — list surfaces use this instead of a
    /// `list_by_session` fan-out across every session.
    pub async fn session_turn_stats(&self) -> Result<Vec<baybo_store::SessionTurnStats>> {
        Ok(self.store.session_turn_stats().await?)
    }

    /// Number of turns in the given status — a SQL COUNT, no rows
    /// materialised.
    pub async fn count_by_status(&self, status: TurnStatusKind) -> Result<usize> {
        Ok(self
            .store
            .count_by_status_kind(status.as_snake_case())
            .await?)
    }

    /// One page of turns (newest `created_at` first) plus the total
    /// matching count — paging lives in SQL, so a page never
    /// materialises the whole table.
    pub async fn list_page(
        &self,
        status: Option<TurnStatusKind>,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<Turn>, usize)> {
        let (rows, total) = self
            .store
            .list_page(status.map(|k| k.as_snake_case()), limit, offset)
            .await?;
        let turns = rows
            .into_iter()
            .map(Turn::from_row)
            .collect::<Result<Vec<_>>>()?;
        Ok((turns, total))
    }

    /// Full non-terminal turns for recovery, status-filtered at the store.
    pub async fn list_active_by_session(
        &self,
        session_id: &baybo_model::SessionId,
    ) -> Result<Vec<Turn>> {
        self.store
            .list_active_by_session(session_id)
            .await?
            .into_iter()
            .map(Turn::from_row)
            .collect()
    }

    /// Every session with a turn still writing, as one grouped query.
    ///
    /// The dream pass asks this to leave those conversations alone: reading
    /// one now consolidates half an exchange, and the rows the turn appends
    /// afterwards are `MessageSource::Agent`, so no human-message predicate
    /// would ever offer them again. Unfiltered by kind on purpose — a
    /// `/compact` or a background-notification turn appends rows just as a
    /// chat turn does, and it is the appending, not the visibility, that
    /// makes reading early lossy.
    pub async fn sessions_with_live_turns(
        &self,
    ) -> Result<std::collections::HashSet<baybo_model::SessionId>> {
        Ok(self
            .store
            .sessions_with_live_turns()
            .await?
            .into_iter()
            .collect())
    }

    /// Full non-terminal chat turns. Callers that only interrupt work can
    /// use [`Self::active_chat_turn_ids`] to skip loading input and output.
    pub async fn list_active_chat_turns_by_session(
        &self,
        session_id: &baybo_model::SessionId,
    ) -> Result<Vec<Turn>> {
        Ok(self
            .list_active_by_session(session_id)
            .await?
            .into_iter()
            .filter(|j| j.is_chat_turn())
            .collect())
    }

    /// When the session has a turn in flight (a non-terminal chat turn — see
    /// [`Turn::is_chat_turn`]), the instant it started. Chat
    /// surfaces use this to tell a late-joining client "a reply is being
    /// produced since T"; `None` means the session is idle. A still-
    /// `Pending` turn reports its `created_at` (queued counts as in
    /// flight from the user's point of view).
    pub async fn active_turn_started_at(
        &self,
        session_id: &baybo_model::SessionId,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
        let turns = self.active_chat_states(session_id).await?;
        Ok(turns
            .into_iter()
            .map(|j| j.started_at.unwrap_or(j.created_at))
            .max())
    }

    /// Turn bounds for a bounded list of sessions, one grouped store query —
    /// see [`baybo_store::TurnStore::session_turn_bounds`]. A pass-through:
    /// this carries no lifecycle state of its own, but the store handle lives
    /// here and callers (the subagent list surface) hold a `TurnLifecycle`.
    pub async fn session_turn_bounds(
        &self,
        session_ids: &[baybo_model::SessionId],
    ) -> Result<Vec<baybo_store::SessionTurnBounds>> {
        Ok(self.store.session_turn_bounds(session_ids).await?)
    }

    /// IDs only, for interruption paths that do not need the original input.
    pub async fn active_chat_turn_ids(&self, session: &SessionId) -> Result<Vec<TurnId>> {
        Ok(self
            .active_chat_states(session)
            .await?
            .into_iter()
            .map(|s| s.id)
            .collect())
    }

    async fn active_chat_states(&self, session: &SessionId) -> Result<Vec<TurnState>> {
        let mut active = Vec::new();
        for header in self.store.active_headers(session).await? {
            let state = TurnState::from_header(header)?;
            if !state.status.is_terminal() && state.kind.is_chat_turn() {
                active.push(state);
            }
        }
        Ok(active)
    }

    pub async fn active_child_ids(&self, parent: &TurnId) -> Result<Vec<TurnId>> {
        Ok(self.store.active_child_ids(parent).await?)
    }

    pub async fn list_children(&self, parent_turn_id: &TurnId) -> Result<Vec<Turn>> {
        self.store
            .list_children(parent_turn_id)
            .await?
            .into_iter()
            .map(Turn::from_row)
            .collect()
    }

    async fn state(&self, id: &TurnId) -> Result<Option<TurnState>> {
        self.store
            .header(id)
            .await?
            .map(TurnState::from_header)
            .transpose()
    }

    async fn load_state(&self, id: &TurnId) -> Result<TurnState> {
        self.state(id)
            .await?
            .ok_or_else(|| TurnError::NotFound(format!("turn {id}")))
    }

    async fn apply(
        &self,
        state: TurnState,
        target: TurnStatus,
        output: Option<TurnOutput>,
        phase: Option<TurnPhase>,
    ) -> Result<()> {
        if self
            .commit(&state, &target, output.as_ref(), Utc::now(), phase)
            .await?
        {
            return Ok(());
        }
        let winner = self.load_state(&state.id).await?;
        Err(TurnError::InvalidTransition(format!(
            "turn {} changed to {} before {}",
            state.id,
            winner.status,
            target.kind()
        )))
    }

    async fn commit(
        &self,
        state: &TurnState,
        target: &TurnStatus,
        output: Option<&TurnOutput>,
        at: chrono::DateTime<Utc>,
        phase: Option<TurnPhase>,
    ) -> Result<bool> {
        let update = state.update(target, output, at)?;
        let changed = self.store.transition(update).await?;
        if changed && let Some(phase) = phase {
            self.publish(state, phase);
        }
        Ok(changed)
    }

    fn publish(&self, turn: &TurnState, phase: TurnPhase) {
        let _ = self.lifecycle_events.send(TurnLifecycleEvent {
            turn_id: turn.id,
            session_id: turn.session_id.clone(),
            parent_turn_id: turn.parent_turn_id,
            phase,
            kind: turn.kind,
        });
    }

    async fn load_turn(&self, turn_id: &TurnId) -> Result<Turn> {
        self.get(turn_id)
            .await?
            .ok_or_else(|| TurnError::NotFound(format!("turn {turn_id}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::MemoryTurnStore;
    use crate::{ContentInput, SpawnedInput, TurnInput};
    use baybo_model::{ContentBlock, TriggerKind};

    fn user_chat_input() -> TurnInput {
        TurnInput::UserChat(ContentInput {
            content: vec![ContentBlock::Text("hi".into())],
        })
    }

    fn dummy_output() -> crate::TurnOutput {
        crate::TurnOutput::Message {
            content: vec![ContentBlock::Text("ok".into())],
            ordinal: None,
        }
    }

    fn make_lifecycle() -> TurnLifecycle {
        TurnLifecycle::new(Arc::new(MemoryTurnStore::new()))
    }

    #[tokio::test]
    async fn full_success_path() {
        let lc = make_lifecycle();
        let turn = lc
            .start_turn(
                SessionId::from("s1"),
                TriggerKind::User,
                user_chat_input(),
                None,
            )
            .await
            .unwrap();
        assert!(matches!(turn.status, TurnStatus::Pending));

        lc.start(&turn.id).await.unwrap();
        lc.complete(&turn.id, dummy_output()).await.unwrap();

        let done = lc.get(&turn.id).await.unwrap().expect("turn exists");
        assert!(matches!(done.status, TurnStatus::Completed));
    }

    #[tokio::test]
    async fn cancel_rechecks_a_stale_pending_snapshot_after_start() {
        let lc = make_lifecycle();
        let mut events = lc.subscribe_lifecycle_events();
        let pending = lc
            .start_turn(
                SessionId::from("session"),
                TriggerKind::User,
                user_chat_input(),
                None,
            )
            .await
            .unwrap();
        let id = pending.id;
        let guard = lc.cancellation.track(id);
        lc.start(&id).await.unwrap();
        let started = lc.load_turn(&id).await.unwrap().started_at;
        let artifact = SpanId::new();
        assert!(
            lc.cancel_loaded(
                TurnState::from_turn(&pending),
                CancelReason::UserStopped,
                vec![artifact],
                None
            )
            .await
            .unwrap()
        );
        let token = CancellationToken::new();
        guard.register(&token).unwrap();
        assert!(token.is_cancelled());
        let winner = lc.load_turn(&id).await.unwrap();
        assert_eq!(winner.started_at, started);
        assert_eq!(
            winner.status,
            TurnStatus::Cancelled(CancellationDetails {
                reason: CancelReason::UserStopped,
                partial_artifacts: vec![artifact],
            })
        );
        assert_eq!(events.try_recv().unwrap().phase, TurnPhase::Started);
        assert_eq!(events.try_recv().unwrap().phase, TurnPhase::Cancelled);
        assert!(events.is_empty());
    }

    #[tokio::test]
    async fn cancel_before_registration_cannot_confirm_exit_until_scope_drops() {
        use std::time::Duration;
        let lc = make_lifecycle();
        let turn = lc
            .start_turn(
                SessionId::from("session"),
                TriggerKind::User,
                user_chat_input(),
                None,
            )
            .await
            .unwrap();
        let id = turn.id;
        assert_eq!(
            lc.wait_until_idle(&id, Duration::ZERO).await.unwrap(),
            TurnIdle::Unconfirmed
        );
        let guard = lc.cancellation.track(id);
        lc.cancel(&id, CancelReason::UserStopped, vec![])
            .await
            .unwrap();
        assert_eq!(
            lc.wait_until_idle(&id, Duration::ZERO).await.unwrap(),
            TurnIdle::TimedOut
        );
        let token = CancellationToken::new();
        guard.register(&token).unwrap();
        assert!(token.is_cancelled());
        assert!(lc.start(&id).await.is_err());
        drop(guard);
        assert_eq!(
            lc.wait_until_idle(&id, Duration::ZERO).await.unwrap(),
            TurnIdle::Exited
        );
    }

    #[tokio::test]
    async fn cancel_trips_registered_token_and_unregisters_via_guard() {
        let lc = make_lifecycle();
        let turn = lc
            .start_turn(
                SessionId::from("s1"),
                TriggerKind::User,
                user_chat_input(),
                None,
            )
            .await
            .unwrap();
        lc.start(&turn.id).await.unwrap();

        let token = CancellationToken::new();
        let guard = lc.cancellation.track(turn.id);
        guard.register(&token).unwrap();
        assert!(!token.is_cancelled());

        // External cancel observes the token before flipping the row.
        lc.cancel(&turn.id, CancelReason::UserPreempt, vec![])
            .await
            .unwrap();
        assert!(token.is_cancelled(), "registered token must be tripped");

        // Drop the guard; subsequent cancels for the same turn_id find
        // no live token (the registry is empty).
        drop(guard);
        let unrelated_token = CancellationToken::new();
        // Cancelling an already-terminal turn is rejected by the state
        // machine, but we just want to assert the registry didn't keep
        // the entry alive past the guard's drop.
        let turn2 = lc
            .start_turn(
                SessionId::from("s2"),
                TriggerKind::User,
                user_chat_input(),
                None,
            )
            .await
            .unwrap();
        lc.start(&turn2.id).await.unwrap();
        let turn2_guard = lc.cancellation.track(turn2.id);
        turn2_guard.register(&unrelated_token).unwrap();
        // Cancelling turn (already terminal) should not trip turn2's token.
        let _ = lc.cancel(&turn.id, CancelReason::UserPreempt, vec![]).await;
        assert!(
            !unrelated_token.is_cancelled(),
            "cancel of unrelated turn_id must not trip our token"
        );
    }

    #[tokio::test]
    async fn origin_recorded_as_is_for_any_input_under_any_trigger() {
        // origin is the session's root trigger, recorded honestly and
        // independent of the input payload. The subagent dispatch path
        // relies on a Spawned input working under any inherited root
        // trigger; more broadly, no input/trigger pairing is rejected.
        let lc = make_lifecycle();
        for trigger in [TriggerKind::User, TriggerKind::Cron] {
            let turn = lc
                .start_turn(
                    SessionId::from(format!("child-of-{trigger:?}")),
                    trigger,
                    TurnInput::Spawned(SpawnedInput {
                        initial_prompt: vec![ContentBlock::Text("task".into())],
                    }),
                    None,
                )
                .await
                .expect("any input is allowed under any root trigger");
            assert_eq!(turn.origin, trigger);
            assert_eq!(turn.input_kind(), crate::TurnInputKind::Spawned);
        }
    }

    #[tokio::test]
    async fn user_chat_input_under_cron_session_records_cron_origin() {
        // Input kind and origin are recorded side by side and independently:
        // a UserChat payload in a Cron-trigger session yields input kind =
        // UserChat, origin = Cron, with no payload/trigger constraint.
        let lc = make_lifecycle();
        let turn = lc
            .start_turn(
                SessionId::from("cron-session"),
                TriggerKind::Cron,
                TurnInput::UserChat(ContentInput {
                    content: vec![ContentBlock::Text("hi".into())],
                }),
                None,
            )
            .await
            .expect("input no longer constrained by trigger");
        assert_eq!(turn.origin, TriggerKind::Cron);
        assert_eq!(turn.input_kind(), crate::TurnInputKind::UserChat);
    }

    #[tokio::test]
    async fn active_turns_exclude_compact_turns() {
        let lc = make_lifecycle();
        let session_id = SessionId::from("s1");
        let turn = lc
            .start_turn(
                session_id.clone(),
                TriggerKind::User,
                user_chat_input(),
                None,
            )
            .await
            .unwrap();
        lc.start(&turn.id).await.unwrap();
        let compact = lc
            .start_turn(
                session_id.clone(),
                TriggerKind::User,
                TurnInput::Compact,
                None,
            )
            .await
            .unwrap();
        lc.start(&compact.id).await.unwrap();

        let all_active = lc.list_active_by_session(&session_id).await.unwrap();
        assert_eq!(all_active.len(), 2);

        let turns = lc
            .list_active_chat_turns_by_session(&session_id)
            .await
            .unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].id, turn.id);
        assert_eq!(
            lc.active_turn_started_at(&session_id).await.unwrap(),
            turns[0].started_at
        );
    }

    #[tokio::test]
    async fn cancel_on_terminal_turn_is_noop() {
        let lc = make_lifecycle();
        let turn = lc
            .start_turn(
                SessionId::from("s1"),
                TriggerKind::User,
                user_chat_input(),
                None,
            )
            .await
            .unwrap();
        let guard = lc.cancellation.track(turn.id);
        let token = CancellationToken::new();
        guard.register(&token).unwrap();
        lc.start(&turn.id).await.unwrap();
        lc.complete(&turn.id, dummy_output()).await.unwrap();
        // Race: an admin cancel arriving after natural completion must
        // not return InvalidTransition — it's a benign "already done".
        lc.cancel(&turn.id, CancelReason::OperatorCancel, vec![])
            .await
            .expect("cancel of terminal turn is no-op");
        let loaded = lc.get(&turn.id).await.unwrap().unwrap();
        assert!(matches!(loaded.status, TurnStatus::Completed));
        assert!(
            matches!(loaded.final_result, Some(TurnOutput::Message { content, .. }) if content == vec![ContentBlock::Text("ok".into())])
        );
        assert!(!token.is_cancelled());
    }

    #[tokio::test]
    async fn cancel_with_partial_artifacts() {
        let lc = make_lifecycle();
        let turn = lc
            .start_turn(
                SessionId::from("s1"),
                TriggerKind::User,
                user_chat_input(),
                None,
            )
            .await
            .unwrap();
        lc.start(&turn.id).await.unwrap();
        let span = SpanId::new();
        lc.cancel(&turn.id, CancelReason::UserPreempt, vec![span])
            .await
            .unwrap();
        let loaded = lc.get(&turn.id).await.unwrap().unwrap();
        match loaded.status {
            TurnStatus::Cancelled(CancellationDetails {
                reason,
                partial_artifacts,
            }) => {
                assert_eq!(reason, CancelReason::UserPreempt);
                assert_eq!(partial_artifacts, vec![span]);
            }
            _ => panic!("expected Cancelled"),
        }
    }
}
