use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use baybo_channels::{AgentEvent, AgentOutput};
use baybo_human_ask::ActorStopCost;
use baybo_model::SessionId;
use chrono::Duration;
use dashmap::DashMap;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, info, warn};

use crate::actor::mailbox::{self, MailboxSender, TrySendError};
use crate::actor::router::ActorSpawner;
use crate::actor::runner::run_actor;
use crate::actor::{AgentActor, AgentMessage};
use crate::recovery::TurnRecovery;
use crate::runtime::execution::ExecutionContext;
use crate::runtime::running_calls::RunningCalls;
use baybo_session::SessionManager;

/// Per-parent record of one in-flight background job — whatever tool started
/// it — enough for `/stop` to enumerate it (cancel it, report what it was
/// doing) and for the idle reaper to know the parent has outstanding work,
/// without a turn-store lineage walk. Keyed by its handle in the registry.
#[derive(Clone)]
pub struct InFlightJob {
    /// The user-facing handle (`bg-…`) the model, `JobList` / `JobStop` and
    /// the notification share.
    pub handle: baybo_model::BackgroundHandle,
    /// What's running: a subagent's profile name, or `"command"` for a
    /// detached `Bash` command.
    pub kind: String,
    pub task_summary: String,
    /// Keep command lines and task descriptions in the parent's own JobList.
    pub private_summary: bool,
    /// The session the job itself runs in, when it has one (a subagent's
    /// child), so `/stop` can stamp that session's turn as user-stopped.
    pub session: Option<SessionId>,
    /// The job's cancellation token. `/stop` cancels this directly so a job
    /// dispatched but not yet running is still stopped — a turn-store lookup
    /// would miss it in that window and let it run to completion.
    pub cancel_token: CancellationToken,
}

/// Manages AgentActor instances, one per active session.
///
/// Cheap to clone: the actor registry is a [`DashMap`] behind an `Arc`,
/// so router, runtime, and individual actors can share the same view
/// with sharded-lock concurrency (no global mutex held across reads).
/// The task tracker also covers one-shot actors that have no routing entry.
///
/// `in_flight_background_jobs` tracks background jobs (subagents, detached
/// commands — whatever tool started them) still running per parent session
/// — `parent_session → (handle → [`InFlightJob`])`. The idle reaper consults
/// it before shutting an actor down: a parent with outstanding background
/// work is protected so its mailbox stays alive to receive the eventual
/// `AgentMessage::BackgroundJobFinished` when each job ends. `/stop` drains
/// it to enumerate what to cancel + report, and the removal doubles as the
/// suppress signal (an escort whose entry is gone delivers nothing). Process-local (background dispatches don't survive restart).
#[derive(Clone)]
pub struct AgentSupervisor {
    root: CancellationToken,
    recovery: TurnRecovery,
    tasks: TaskTracker,
    actors: Arc<DashMap<SessionId, MailboxSender<AgentMessage>>>,
    response_tx: mpsc::Sender<AgentOutput>,
    in_flight_background_jobs:
        Arc<DashMap<SessionId, HashMap<baybo_model::BackgroundHandle, InFlightJob>>>,
    /// What stopping an idle session's actor would cost its live asks, which
    /// decides whether the reaper may end its turn (see [`Self::reap_idle`]).
    live_asks: Arc<dyn baybo_human_ask::LivePendingAsks>,
    /// The turn each registered actor is running, for the reaper to end one
    /// parked on resumable asks.
    turn_releases: Arc<DashMap<SessionId, TurnRelease>>,
}

/// What the supervisor holds of a running turn.
struct TurnRelease {
    /// Cancelling it ends the turn the way a shutdown would. A child of the
    /// actor's own token, so later turns are untouched.
    token: CancellationToken,
    /// How many of the turn's tool calls are executing.
    running: RunningCalls,
}

/// Keeps a running turn registered with the supervisor; the registration
/// ends when the turn does.
pub struct TurnReleaseGuard {
    releases: Arc<DashMap<SessionId, TurnRelease>>,
    session_id: SessionId,
}

impl Drop for TurnReleaseGuard {
    fn drop(&mut self) {
        self.releases.remove(&self.session_id);
    }
}

impl AgentSupervisor {
    pub fn new(
        response_tx: mpsc::Sender<AgentOutput>,
        live_asks: Arc<dyn baybo_human_ask::LivePendingAsks>,
        root: CancellationToken,
        recovery: TurnRecovery,
    ) -> Self {
        Self {
            root,
            recovery,
            tasks: TaskTracker::new(),
            actors: Arc::new(DashMap::new()),
            response_tx,
            in_flight_background_jobs: Arc::new(DashMap::new()),
            live_asks,
            turn_releases: Arc::new(DashMap::new()),
        }
    }

    /// Root of the actor cancellation tree, a child of the process shutdown token.
    pub fn root_token(&self) -> CancellationToken {
        self.root.clone()
    }

    pub fn spawn_actor(&self, actor: AgentActor, capacity: usize) -> MailboxSender<AgentMessage> {
        let (sender, mailbox) = mailbox::channel(capacity);
        // Count the task before checking admission so shutdown also waits for
        // a spawn that has passed the check but has not started running yet.
        let execution = ExecutionContext::caller();
        let task = self.tasks.track_future(run_actor(
            actor,
            mailbox,
            self.recovery.clone(),
            execution.clone(),
        ));
        if !self.root.is_cancelled() {
            execution.spawn(task);
        }
        sender
    }

    /// End `session_id`'s running turn the way a shutdown would, if all it
    /// is doing is waiting on resumable asks: nothing is appended, each ask
    /// stays pending, and an answer resumes the session through the Resume
    /// door. `false` (and nothing touched) when the turn is not parked, is
    /// parked on an ask that ending it would abandon, or has a call running
    /// that is not one of the waiters — a foreground subagent or a slow tool
    /// beside the parked call, whose work the release would cut.
    ///
    /// The cost is read here, at the moment of the cancel, and not taken from
    /// an earlier probe: an answer landing in between turns the parked call
    /// back into running work, which the cancel must not cut.
    fn release_parked_turn(&self, session_id: &SessionId) -> bool {
        let ActorStopCost::ReleasesTurn { waiting_calls } =
            self.live_asks.actor_stop_cost(session_id)
        else {
            return false;
        };
        let Some(release) = self.turn_releases.get(session_id) else {
            return false;
        };
        let running = release.running.count();
        if running > waiting_calls {
            debug!(
                %session_id,
                running,
                waiting_calls,
                "not ending a parked turn: a sibling call is still running"
            );
            return false;
        }
        info!(%session_id, "ending a turn parked on resumable asks");
        release.token.cancel();
        true
    }

    /// Register the turn `session_id`'s actor is about to run: its release
    /// token and its loop's running-call count. Drop the guard when the turn
    /// ends.
    pub(super) fn track_turn(
        &self,
        session_id: &SessionId,
        release: CancellationToken,
        running: RunningCalls,
    ) -> TurnReleaseGuard {
        self.turn_releases.insert(
            session_id.clone(),
            TurnRelease {
                token: release,
                running,
            },
        );
        TurnReleaseGuard {
            releases: Arc::clone(&self.turn_releases),
            session_id: session_id.clone(),
        }
    }

    /// Mark that `job` now runs in the background for `parent_session_id`.
    /// Pair each call with exactly one [`Self::note_background_job_finished`]
    /// from the escort that sees the job end.
    pub fn note_background_job_started(&self, parent_session_id: &SessionId, job: InFlightJob) {
        self.in_flight_background_jobs
            .entry(parent_session_id.clone())
            .or_default()
            .insert(job.handle.clone(), job);
    }

    /// Counterpart to [`Self::note_background_job_started`]. Removes the
    /// job's record, dropping the parent's entry when its last job clears so
    /// the map doesn't accumulate stale keys. A no-op if `/stop` already
    /// drained it (see [`Self::take_in_flight_background_jobs`]).
    pub fn note_background_job_finished(
        &self,
        parent_session_id: &SessionId,
        handle: &baybo_model::BackgroundHandle,
    ) {
        use dashmap::mapref::entry::Entry;
        // Hold the parent `Entry` guard across the remove + emptiness check so
        // a concurrent `started` can't re-insert into a map we then delete
        // (which would drop the in-flight marker and let the idle reaper reap
        // a parent whose new background job is still running).
        if let Entry::Occupied(mut entry) = self
            .in_flight_background_jobs
            .entry(parent_session_id.clone())
        {
            entry.get_mut().remove(handle);
            if entry.get().is_empty() {
                entry.remove();
            }
        }
    }

    /// Peek whether a specific background job is still tracked. The escort
    /// calls this BEFORE delivering its result: a `false` means `/stop`
    /// already drained the entry, so the delivery must be suppressed (a
    /// user-stopped result must not repopulate the notification buffer).
    pub fn is_background_job_in_flight(
        &self,
        parent_session_id: &SessionId,
        handle: &baybo_model::BackgroundHandle,
    ) -> bool {
        self.in_flight_background_jobs
            .get(parent_session_id)
            .is_some_and(|m| m.contains_key(handle))
    }

    /// True iff at least one background job dispatched from
    /// `parent_session_id` is still running.
    pub fn has_in_flight_background_jobs(&self, parent_session_id: &SessionId) -> bool {
        self.in_flight_background_jobs
            .get(parent_session_id)
            .is_some_and(|m| !m.is_empty())
    }

    /// Remove and return every in-flight background job for
    /// `parent_session_id`. Used by `/stop`: they are the cancellation
    /// targets + ack summaries, and the removal is the suppress signal — each
    /// job's escort will see its entry gone and drop the delivery instead of
    /// re-buffering it.
    pub fn take_in_flight_background_jobs(
        &self,
        parent_session_id: &SessionId,
    ) -> Vec<InFlightJob> {
        self.in_flight_background_jobs
            .remove(parent_session_id)
            .map(|(_, jobs)| jobs.into_values().collect())
            .unwrap_or_default()
    }

    /// Non-draining snapshot of every in-flight background job for a parent —
    /// backs the `JobList` tool.
    pub fn list_in_flight_background(&self, parent_session_id: &SessionId) -> Vec<InFlightJob> {
        self.in_flight_background_jobs
            .get(parent_session_id)
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Every in-flight background job across all parents, as
    /// `(parent_session_id, InFlightJob)` — backs the cross-session
    /// `/v1/background-jobs` dashboard. Snapshots into a `Vec` so no shard
    /// lock is held past the call.
    pub fn list_all_in_flight_background(&self) -> Vec<(SessionId, InFlightJob)> {
        self.in_flight_background_jobs
            .iter()
            .flat_map(|parent| {
                let parent_id = parent.key().clone();
                parent
                    .value()
                    .values()
                    .map(move |info| {
                        let mut job = info.clone();
                        if job.private_summary {
                            job.task_summary.clear();
                        }
                        (parent_id.clone(), job)
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Cancel and drop ONE in-flight background job by its user-facing
    /// `handle` (`bg-…`) — backs the `JobStop` tool. Cancels the token (which
    /// ends the job) and removes the entry, which doubles as the suppress
    /// signal (the escort finds its entry gone and drops delivery). Returns
    /// the dropped info, or `None` if no such job is in flight for this
    /// parent.
    pub fn cancel_in_flight_background(
        &self,
        parent_session_id: &SessionId,
        handle: &str,
    ) -> Option<InFlightJob> {
        use dashmap::mapref::entry::Entry;
        let mut removed = None;
        if let Entry::Occupied(mut entry) = self
            .in_flight_background_jobs
            .entry(parent_session_id.clone())
        {
            if let Some(info) = entry.get_mut().remove(handle) {
                info.cancel_token.cancel();
                removed = Some(info);
            }
            if entry.get().is_empty() {
                entry.remove();
            }
        }
        removed
    }

    /// Send a message to the actor for a given session.
    /// Returns false if the actor doesn't exist.
    pub async fn route(&self, session_id: &SessionId, message: AgentMessage) -> bool {
        // Clone the sender out of the shard lock so we don't hold it
        // across the `.await` below.
        let Some(sender) = self.actors.get(session_id).map(|e| e.value().clone()) else {
            return false;
        };
        Self::send(&sender, session_id, message).await
    }

    async fn send(
        sender: &MailboxSender<AgentMessage>,
        session_id: &SessionId,
        message: AgentMessage,
    ) -> bool {
        if let Err(e) = sender.send(message).await {
            warn!(%session_id, error = %e, "failed to send message to actor");
            return false;
        }
        true
    }

    pub(super) async fn route_session(
        &self,
        session: &baybo_model::Session,
        message: AgentMessage,
        spawn: &ActorSpawner,
        pins: impl Future<Output = baybo_model::LlmPin>,
    ) -> bool {
        if self.root.is_cancelled() {
            return false;
        }
        let sender = self.actors.get(&session.id).map(|e| e.value().clone());
        let message = if let Some(sender) = sender {
            match sender.send(message).await {
                Ok(()) => return true,
                Err(closed) => closed.0,
            }
        } else {
            message
        };
        let pins = pins.await;
        self.route_or_spawn(&session.id, message, || {
            spawn(
                session.clone(),
                pins,
                Some(self.clone()),
                self.response_tx.clone(),
                self.root.child_token(),
            )
        })
        .await
    }

    // The shard lock serializes concurrent cold starts for the same session.
    async fn route_or_spawn<F>(
        &self,
        session_id: &SessionId,
        message: AgentMessage,
        spawn: F,
    ) -> bool
    where
        F: FnOnce() -> MailboxSender<AgentMessage>,
    {
        use dashmap::Entry;
        if self.root.is_cancelled() {
            return false;
        }
        let sender = match self.actors.entry(session_id.clone()) {
            Entry::Occupied(slot) if !slot.get().is_closed() => slot.get().clone(),
            slot => {
                debug!(%session_id, "registering actor");
                let sender = spawn();
                if sender.is_closed() {
                    return false;
                }
                slot.insert(sender.clone());
                sender
            }
        };
        Self::send(&sender, session_id, message).await
    }

    /// Register a fixture mailbox without routing its first message.
    #[cfg(any(test, feature = "test-support"))]
    pub fn register_if_absent(
        &self,
        session_id: SessionId,
        sender: MailboxSender<AgentMessage>,
    ) -> Result<(), MailboxSender<AgentMessage>> {
        use dashmap::Entry;
        match self.actors.entry(session_id.clone()) {
            Entry::Vacant(slot) => {
                debug!(%session_id, "registering actor");
                slot.insert(sender);
                Ok(())
            }
            Entry::Occupied(_) => Err(sender),
        }
    }

    pub(super) fn remove_closed_mailbox(&self, session_id: &SessionId) {
        // An older actor can finish after its session has a replacement.
        self.actors
            .remove_if(session_id, |_, sender| sender.is_closed());
    }

    #[cfg(test)]
    fn remove(&self, session_id: &SessionId) {
        if self.actors.remove(session_id).is_some() {
            debug!(%session_id, "deregistering actor");
        }
    }

    /// Returns the number of currently registered actors. Intended for
    /// diagnostics and the idle reaper.
    pub fn len(&self) -> usize {
        self.actors.len()
    }

    /// Returns true when no actors are registered.
    pub fn is_empty(&self) -> bool {
        self.actors.is_empty()
    }

    /// Snapshot of currently registered session ids. The reaper uses
    /// this to consult [`SessionManager`] for last-active timestamps
    /// without holding shard locks across the await boundary.
    pub fn registered_session_ids(&self) -> Vec<SessionId> {
        self.actors.iter().map(|e| e.key().clone()).collect()
    }

    /// Get the response channel sender (for creating new actors).
    pub fn response_tx(&self) -> &mpsc::Sender<AgentOutput> {
        &self.response_tx
    }

    /// Reap actors whose underlying sessions have been idle for longer
    /// than `idle_threshold`.
    ///
    /// Per reaped session: send `AgentMessage::ActorStop` to the actor's
    /// mailbox. The actor's `run` loop matches `ActorStop`, trips its
    /// `actor_token`, and exits; the runner then removes the
    /// entry from `self.actors` on drop.
    ///
    /// `ActorStop` is only served between turns, so a turn parked on an ask
    /// would hold its actor forever. When every ask it is parked on is
    /// resumable, the reaper also cancels that turn's release token: the turn
    /// ends as it would at shutdown (nothing appended, each ask left pending),
    /// and an answer later resumes the session through the Resume door. A
    /// turn parked on a non-resumable during-execute approval is left alone —
    /// ending it would abandon the prompt — until the approval's own deadline
    /// (`DURING_EXECUTE_APPROVAL_TIMEOUT`) lets the turn finish.
    ///
    /// Returns the number of `ActorStop` sends attempted. Idle sessions
    /// that were not registered (cron / maintenance / subagent
    /// one-shots) are skipped — those manage their own lifetime.
    pub async fn reap_idle(&self, sessions: &SessionManager, idle_threshold: Duration) -> usize {
        let candidates = match sessions.idle_sessions(idle_threshold).await {
            Ok(ids) => ids,
            Err(e) => {
                warn!(error = %e, "idle reaper: failed to list idle sessions");
                return 0;
            }
        };
        if candidates.is_empty() {
            return 0;
        }
        let registered: HashSet<SessionId> = self.registered_session_ids().into_iter().collect();
        let mut reaped = 0usize;
        for session_id in candidates {
            if !registered.contains(&session_id) {
                continue;
            }
            if self.has_in_flight_background_jobs(&session_id) {
                // Parent has at least one background job still running;
                // reaping now would kill the mailbox before its escort can
                // deliver `AgentMessage::BackgroundJobFinished`. Skip — the
                // next tick after every job finishes will see the counter
                // at zero and proceed.
                debug!(
                    %session_id,
                    "idle reaper: skipping parent with in-flight background subagent(s)"
                );
                continue;
            }
            let cost = self.live_asks.actor_stop_cost(&session_id);
            if cost == ActorStopCost::AbandonsAsks {
                debug!(
                    %session_id,
                    "idle reaper: skipping a session parked on a non-resumable during-execute approval"
                );
                continue;
            }
            let Some(sender) = self.actors.get(&session_id).map(|e| e.value().clone()) else {
                continue;
            };
            match sender.try_send(AgentMessage::ActorStop) {
                Ok(()) => {
                    // After the stop is queued, so the actor is certain to exit
                    // once the parked turn ends.
                    if matches!(cost, ActorStopCost::ReleasesTurn { .. }) {
                        self.release_parked_turn(&session_id);
                    }
                    debug!(%session_id, "idle reaper: sent Shutdown");
                    reaped += 1;
                }
                Err(TrySendError::Full(_)) => {
                    debug!(
                        %session_id,
                        "idle reaper: mailbox full, skipping (will retry next tick)"
                    );
                }
                Err(TrySendError::Closed(_)) => {
                    debug!(
                        %session_id,
                        "idle reaper: mailbox already closed; entry will be removed by the actor runner"
                    );
                }
            }
        }
        if reaped > 0 {
            info!(reaped, "idle reaper: shut down idle actors");
        }
        reaped
    }

    /// Cancel actors and wait for their final writes, including panic recovery.
    pub async fn shutdown_all(&self) {
        self.root.cancel();
        self.tasks.close();
        self.tasks.wait().await;
    }
}

/// How often the idle reaper ticks. The reaper itself is cheap (one
/// store query + a few mailbox sends); 5 minutes balances responsiveness
/// against per-tick overhead for many-session deployments.
pub const REAP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// How long a session must have been idle before its actor is eligible
/// for reaping. The session row stays in the store; only the in-memory
/// actor is dropped. The next user message hydrates a fresh actor from
/// the durable state. Session conversation data is never deleted — see
/// CLAUDE.md ("Session data is core data").
pub fn idle_timeout() -> Duration {
    Duration::minutes(30)
}

/// Spawn the idle-actor reaper task.
///
/// Periodically calls [`AgentSupervisor::reap_idle`] every
/// [`REAP_INTERVAL`], shutting down registered actors whose underlying
/// sessions have been idle longer than [`idle_timeout`]. The session
/// row stays in the store; hydration on the next user message rebuilds
/// the actor from durable state.
///
/// The returned [`JoinHandle`] is ignorable; the task exits when
/// `cancel_token` fires (typically tied to the process actor parent).
pub fn spawn_idle_reaper(
    supervisor: AgentSupervisor,
    sessions: Arc<SessionManager>,
    cancel_token: CancellationToken,
) -> JoinHandle<()> {
    let idle_threshold = idle_timeout();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(REAP_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // `interval`'s first tick fires immediately; consume it so the
        // first reap is one full period after boot, not on startup
        // when no actor has had a chance to see a message.
        ticker.tick().await;
        loop {
            tokio::select! {
                _ = cancel_token.cancelled() => {
                    debug!("idle reaper: cancelled");
                    break;
                }
                _ = ticker.tick() => {
                    supervisor.reap_idle(&sessions, idle_threshold).await;
                }
            }
        }
    })
}

/// Spawn the per-process turn-state projector — the **sole** producer of
/// the web chat's `Frame::TurnState`.
///
/// Both edges are derived here from the one source of truth (the turn
/// store) rather than emitted by the actor: every turn lifecycle
/// transition publishes on
/// [`baybo_turn::TurnLifecycle::subscribe_lifecycle_events`] (the
/// `Pending → InProgress` start edge and the three terminal edges), and on
/// each one we recompute the session's
/// [`baybo_turn::TurnLifecycle::active_turn_started_at`] and broadcast the
/// current value through the same `response_tx` → channel fan-out the
/// actor's own output uses. The gateway's per-`Subscribe` snapshot reads
/// the *same* `active_turn_started_at` — so the live start broadcast, the
/// live end broadcast, and the join-time snapshot all agree by
/// construction, and the actor never touches `TurnState` at all.
///
/// Recompute-is-truth keeps this robust to *which* turn's transition fired
/// it: the turn itself or a child-session subagent just means "recompute this
/// session now", and the broadcast is whatever is currently true — never a
/// stale "X started/ended". A `Lagged` drop is harmless: the next event
/// recomputes, and the Subscribe snapshot covers a client that joined during
/// the gap.
pub fn spawn_turn_state_projector(
    turn_lifecycle: Arc<baybo_turn::TurnLifecycle>,
    sessions: Arc<SessionManager>,
    response_tx: mpsc::Sender<AgentOutput>,
    cancel_token: CancellationToken,
) -> JoinHandle<()> {
    // Subscribe synchronously, before the spawn returns, so no lifecycle
    // event published after this call can slip through unobserved.
    let mut events = turn_lifecycle.subscribe_lifecycle_events();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel_token.cancelled() => break,
                recv = events.recv() => match recv {
                    Ok(ev) => {
                        project_turn_state(&turn_lifecycle, &sessions, &response_tx, &ev.session_id)
                            .await
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        debug!(skipped = n, "turn-state projector lagged; next event recomputes");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
            }
        }
        debug!("turn-state projector: stopped");
    })
}

/// Recompute one session's turn activity from the turn store and broadcast
/// the current `TurnState`. The Subscribe-time snapshot
/// (`gateway::channel::route`) reads the same `active_turn_started_at`
/// directly, so a freshly-joined tab and a live broadcast never disagree.
async fn project_turn_state(
    turn_lifecycle: &baybo_turn::TurnLifecycle,
    sessions: &SessionManager,
    response_tx: &mpsc::Sender<AgentOutput>,
    session_id: &SessionId,
) {
    // A turn may precede its session row. Never guess an owner channel for
    // an unbound turn, and apply the same isolation to inherited triggers.
    let session = match sessions.lookup_for_chat(session_id).await {
        Ok(Some(session)) => session,
        Ok(None) | Err(baybo_session::SessionError::NotFound(_)) => return,
        Err(error) => {
            warn!(%session_id, %error, "turn-state projector: session lookup failed");
            return;
        }
    };
    let started_at = match turn_lifecycle.active_turn_started_at(session_id).await {
        Ok(started_at) => started_at,
        Err(e) => {
            warn!(%session_id, error = %e, "turn-state projector: recompute failed");
            return;
        }
    };
    let out = AgentOutput {
        session_id: session_id.clone(),
        user_id: session.user.id,
        channel: session.channel,
        event: AgentEvent::TurnState {
            active: started_at.is_some(),
            started_at,
        },
    };
    let _ = response_tx.send(out).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actor::mailbox;
    use baybo_model::{ChannelType, SessionId, User};
    use baybo_session::SessionStore;
    use baybo_session::test_support::{MemorySessionFolderStore, MemorySessionStore};
    use baybo_turn::test_support::MemoryTurnStore;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn make_supervisor() -> AgentSupervisor {
        let (tx, _rx) = mpsc::channel::<AgentOutput>(8);
        AgentSupervisor::new(
            tx,
            std::sync::Arc::new(baybo_human_ask::test_support::NoLivePendingAsks),
            tokio_util::sync::CancellationToken::new(),
            TurnRecovery::in_memory(),
        )
    }

    #[tokio::test]
    async fn turn_state_requires_a_chat_session_including_for_spawned_turns() {
        let sessions = SessionManager::new(
            Arc::new(MemorySessionStore::new()),
            Arc::new(MemorySessionFolderStore::new()),
        );
        let turns = baybo_turn::TurnLifecycle::new(Arc::new(MemoryTurnStore::new()));
        let (tx, mut rx) = mpsc::channel(8);
        let id = SessionId::from("legacy-root");
        project_turn_state(&turns, &sessions, &tx, &id).await;
        let root = sessions
            .worker_root(
                &id,
                baybo_model::WorkId::new(),
                "owner",
                ChannelType::owner(),
                baybo_model::AgentProfileId::builtin(),
            )
            .await
            .unwrap();
        let child = sessions
            .create_spawned_session(
                root.user.clone(),
                root.channel.clone(),
                &root,
                baybo_model::Lineage {
                    parent_session_id: id.clone(),
                    parent_turn_id: baybo_model::TurnId::new(),
                    parent_span_id: None,
                    kind: baybo_model::LineageKind::Subagent,
                },
            )
            .await
            .unwrap();
        project_turn_state(&turns, &sessions, &tx, &root.id).await;
        project_turn_state(&turns, &sessions, &tx, &child.id).await;
        let chat = sessions
            .create_session(root.user, root.channel)
            .await
            .unwrap();
        project_turn_state(&turns, &sessions, &tx, &chat.id).await;
        assert_eq!(rx.try_recv().unwrap().session_id, chat.id);
        assert!(rx.is_empty());
    }

    #[test]
    fn register_and_remove_round_trip() {
        let supervisor = make_supervisor();
        let session_id = SessionId::from("s-1");
        let (tx, _rx) = mailbox::channel(8);
        supervisor
            .register_if_absent(session_id.clone(), tx)
            .expect("first insert always succeeds");
        assert_eq!(supervisor.len(), 1);
        supervisor.remove(&session_id);
        assert_eq!(supervisor.len(), 0);
    }

    #[tokio::test]
    async fn late_cleanup_preserves_a_replacement_mailbox() {
        let supervisor = make_supervisor();
        let session_id = SessionId::from("s-2");
        let (tx, old_rx) = mailbox::channel(8);
        supervisor
            .register_if_absent(session_id.clone(), tx)
            .expect("first insert always succeeds");
        drop(old_rx);
        let (replacement, mut rx) = mailbox::channel(8);
        assert!(
            supervisor
                .route_or_spawn(&session_id, AgentMessage::ActorStop, || replacement)
                .await
        );
        supervisor.remove_closed_mailbox(&session_id);
        assert!(supervisor.route(&session_id, AgentMessage::ActorStop).await);
        assert!(matches!(rx.try_recv(), Ok(AgentMessage::ActorStop)));
        assert!(matches!(rx.try_recv(), Ok(AgentMessage::ActorStop)));
        drop(rx);
        supervisor.remove_closed_mailbox(&session_id);
        assert_eq!(supervisor.len(), 0);
    }

    #[test]
    fn double_remove_is_safe() {
        let supervisor = make_supervisor();
        let session_id = SessionId::from("s-3");
        supervisor.remove(&session_id);
        supervisor.remove(&session_id);
    }

    #[test]
    fn register_if_absent_rejects_duplicate() {
        let supervisor = make_supervisor();
        let session_id = SessionId::from("s-dup");
        let (first, _rx) = mailbox::channel(8);
        let (second, _rx2) = mailbox::channel(8);
        supervisor
            .register_if_absent(session_id.clone(), first)
            .expect("first insert");
        let rejected = supervisor
            .register_if_absent(session_id.clone(), second)
            .expect_err("second insert is rejected");
        // The rejected sender is returned to the caller intact —
        // still usable for dispatching `ActorStop` to its actor.
        assert!(rejected.try_send(AgentMessage::ActorStop).is_ok());
        assert_eq!(supervisor.len(), 1);
    }

    #[tokio::test]
    async fn route_or_spawn_invokes_spawn_when_absent() {
        let supervisor = make_supervisor();
        let session_id = SessionId::from("s-spawn");

        let (tx, mut rx) = mailbox::channel(8);
        let spawn_calls = Arc::new(AtomicUsize::new(0));
        let spawn_calls_for_closure = Arc::clone(&spawn_calls);

        let routed = supervisor
            .route_or_spawn(&session_id, AgentMessage::ActorStop, move || {
                spawn_calls_for_closure.fetch_add(1, Ordering::SeqCst);
                tx
            })
            .await;

        assert!(routed);
        assert_eq!(spawn_calls.load(Ordering::SeqCst), 1);
        assert_eq!(supervisor.len(), 1, "spawned actor must be registered");
        assert!(matches!(rx.try_recv(), Ok(AgentMessage::ActorStop)));
    }

    #[tokio::test]
    async fn route_or_spawn_reuses_existing_actor() {
        let supervisor = make_supervisor();
        let session_id = SessionId::from("s-reuse");

        let (first, mut first_rx) = mailbox::channel(8);
        supervisor
            .register_if_absent(session_id.clone(), first)
            .expect("seed an existing actor");

        let spawn_calls = Arc::new(AtomicUsize::new(0));
        let spawn_calls_for_closure = Arc::clone(&spawn_calls);

        let routed = supervisor
            .route_or_spawn(&session_id, AgentMessage::ActorStop, move || {
                spawn_calls_for_closure.fetch_add(1, Ordering::SeqCst);
                let (rogue, _) = mailbox::channel(1);
                rogue
            })
            .await;

        assert!(routed);
        assert_eq!(
            spawn_calls.load(Ordering::SeqCst),
            0,
            "spawn closure must not run when an actor is already registered"
        );
        assert_eq!(supervisor.len(), 1);
        // Message reaches the *pre-registered* mailbox, not a freshly
        // built one.
        assert!(matches!(first_rx.try_recv(), Ok(AgentMessage::ActorStop)));
    }

    #[tokio::test]
    async fn route_or_spawn_returns_false_when_send_fails() {
        let supervisor = make_supervisor();
        let session_id = SessionId::from("s-closed");

        let routed = supervisor
            .route_or_spawn(&session_id, AgentMessage::ActorStop, || {
                // Drop the receiver immediately so the freshly built
                // sender is closed before route_or_spawn sends on it.
                let (tx, rx) = mailbox::channel(1);
                drop(rx);
                tx
            })
            .await;

        assert!(!routed, "closed mailbox must surface as routed=false");
        assert!(supervisor.is_empty());
    }

    #[test]
    fn clones_share_state() {
        let supervisor = make_supervisor();
        let clone = supervisor.clone();
        let session_id = SessionId::from("s-4");
        let (tx, _rx) = mailbox::channel(8);
        supervisor
            .register_if_absent(session_id.clone(), tx)
            .expect("first insert always succeeds");
        assert_eq!(clone.len(), 1);
        clone.remove(&session_id);
        assert_eq!(supervisor.len(), 0);
    }

    #[tokio::test]
    async fn reap_idle_shuts_down_only_registered_idle_actors() {
        use chrono::Utc;

        let session_store = Arc::new(MemorySessionStore::new());
        let folder_store = Arc::new(MemorySessionFolderStore::new());
        let sessions = SessionManager::new(session_store.clone(), folder_store);

        let user = User {
            id: "u-1".to_string(),
            name: None,
            channel: ChannelType::tui(),
        };

        // Idle session — registered with supervisor.
        let mut idle = sessions
            .create_session(user.clone(), ChannelType::tui())
            .await
            .unwrap();
        idle.last_active = Utc::now() - Duration::seconds(120);
        session_store.save(&idle).await.unwrap();

        // Idle session — *not* registered. Reaper must skip.
        let mut idle_unregistered = sessions
            .create_session(user.clone(), ChannelType::tui())
            .await
            .unwrap();
        idle_unregistered.last_active = Utc::now() - Duration::seconds(120);
        session_store.save(&idle_unregistered).await.unwrap();

        // Fresh session — registered but not idle.
        let fresh = sessions
            .create_session(user, ChannelType::tui())
            .await
            .unwrap();

        let supervisor = make_supervisor();
        let (idle_tx, mut idle_rx) = mailbox::channel(8);
        let (fresh_tx, mut fresh_rx) = mailbox::channel(8);
        supervisor
            .register_if_absent(idle.id.clone(), idle_tx)
            .expect("first insert");
        supervisor
            .register_if_absent(fresh.id.clone(), fresh_tx)
            .expect("first insert");

        let reaped = supervisor.reap_idle(&sessions, Duration::seconds(60)).await;
        assert_eq!(reaped, 1, "only the registered idle actor is reaped");

        // The idle actor received a Shutdown message.
        assert!(matches!(idle_rx.try_recv(), Ok(AgentMessage::ActorStop)));
        // The fresh actor received nothing.
        assert!(fresh_rx.try_recv().is_err());
    }

    /// A probe that reports a fixed stop cost for each listed session.
    struct StopCosts(Vec<(SessionId, ActorStopCost)>);

    impl baybo_human_ask::LivePendingAsks for StopCosts {
        fn actor_stop_cost(&self, session_id: &SessionId) -> ActorStopCost {
            self.0
                .iter()
                .find(|(id, _)| id == session_id)
                .map_or(ActorStopCost::Free, |(_, cost)| *cost)
        }
    }

    #[tokio::test]
    async fn reap_idle_ends_a_resumable_park_and_keeps_a_during_execute_one() {
        use chrono::Utc;

        let session_store = Arc::new(MemorySessionStore::new());
        let folder_store = Arc::new(MemorySessionFolderStore::new());
        let sessions = SessionManager::new(session_store.clone(), folder_store);
        let user = User {
            id: "u-1".to_string(),
            name: None,
            channel: ChannelType::tui(),
        };
        let idle_session = || {
            let sessions = &sessions;
            let session_store = &session_store;
            let user = user.clone();
            async move {
                let mut session = sessions
                    .create_session(user, ChannelType::tui())
                    .await
                    .unwrap();
                session.last_active = Utc::now() - Duration::seconds(120);
                session_store.save(&session).await.unwrap();
                session.id
            }
        };
        let resumable = idle_session().await;
        let during = idle_session().await;

        let (tx, _rx) = mpsc::channel::<AgentOutput>(8);
        let supervisor = AgentSupervisor::new(
            tx,
            Arc::new(StopCosts(vec![
                (
                    resumable.clone(),
                    ActorStopCost::ReleasesTurn { waiting_calls: 1 },
                ),
                (during.clone(), ActorStopCost::AbandonsAsks),
            ])),
            CancellationToken::new(),
            TurnRecovery::in_memory(),
        );
        let (resumable_tx, mut resumable_rx) = mailbox::channel(8);
        let (during_tx, mut during_rx) = mailbox::channel(8);
        supervisor
            .register_if_absent(resumable.clone(), resumable_tx)
            .expect("first insert");
        supervisor
            .register_if_absent(during.clone(), during_tx)
            .expect("first insert");
        let resumable_release = CancellationToken::new();
        let during_release = CancellationToken::new();
        let _resumable_turn = supervisor.track_turn(
            &resumable,
            resumable_release.clone(),
            RunningCalls::default(),
        );
        let _during_turn =
            supervisor.track_turn(&during, during_release.clone(), RunningCalls::default());

        let reaped = supervisor.reap_idle(&sessions, Duration::seconds(60)).await;
        assert_eq!(reaped, 1);
        assert!(
            resumable_release.is_cancelled(),
            "the turn parked on resumable asks is ended"
        );
        assert!(matches!(
            resumable_rx.try_recv(),
            Ok(AgentMessage::ActorStop)
        ));
        assert!(
            !during_release.is_cancelled(),
            "a non-resumable during-execute approval keeps its turn"
        );
        assert!(during_rx.try_recv().is_err(), "and its actor stays warm");
    }

    /// A probe that answers from a script, one cost per call, then `Free`.
    struct ScriptedCosts(parking_lot::Mutex<std::collections::VecDeque<ActorStopCost>>);

    impl baybo_human_ask::LivePendingAsks for ScriptedCosts {
        fn actor_stop_cost(&self, _session_id: &SessionId) -> ActorStopCost {
            self.0.lock().pop_front().unwrap_or(ActorStopCost::Free)
        }
    }

    #[tokio::test]
    async fn reap_idle_leaves_a_turn_whose_ask_was_answered_after_the_probe() {
        use chrono::Utc;

        let session_store = Arc::new(MemorySessionStore::new());
        let sessions = SessionManager::new(
            session_store.clone(),
            Arc::new(MemorySessionFolderStore::new()),
        );
        let user = User {
            id: "u-1".to_string(),
            name: None,
            channel: ChannelType::tui(),
        };
        let mut session = sessions
            .create_session(user, ChannelType::tui())
            .await
            .unwrap();
        session.last_active = Utc::now() - Duration::seconds(120);
        session_store.save(&session).await.unwrap();

        // The reaper's probe sees a parked turn; by the time it would cancel,
        // the answer has landed and the call is running again.
        let (tx, _rx) = mpsc::channel::<AgentOutput>(8);
        let supervisor = AgentSupervisor::new(
            tx,
            Arc::new(ScriptedCosts(parking_lot::Mutex::new(
                [
                    ActorStopCost::ReleasesTurn { waiting_calls: 1 },
                    ActorStopCost::Free,
                ]
                .into(),
            ))),
            CancellationToken::new(),
            TurnRecovery::in_memory(),
        );
        let (mailbox_tx, mut mailbox_rx) = mailbox::channel(8);
        supervisor
            .register_if_absent(session.id.clone(), mailbox_tx)
            .expect("first insert");
        let release = CancellationToken::new();
        let _turn = supervisor.track_turn(&session.id, release.clone(), RunningCalls::default());

        assert_eq!(
            supervisor.reap_idle(&sessions, Duration::seconds(60)).await,
            1
        );
        assert!(
            !release.is_cancelled(),
            "a turn that went back to work is not cut"
        );
        assert!(
            matches!(mailbox_rx.try_recv(), Ok(AgentMessage::ActorStop)),
            "the stop still waits for the turn to end"
        );
    }

    /// One call waits on an approval while a sibling (a foreground subagent,
    /// a slow tool) still runs: releasing the turn would cut that work.
    #[test]
    fn a_parked_turn_with_a_sibling_call_still_running_is_not_released() {
        let (tx, _rx) = mpsc::channel::<AgentOutput>(8);
        let id = SessionId::from("s");
        let supervisor = AgentSupervisor::new(
            tx,
            Arc::new(StopCosts(vec![(
                id.clone(),
                ActorStopCost::ReleasesTurn { waiting_calls: 1 },
            )])),
            CancellationToken::new(),
            TurnRecovery::in_memory(),
        );
        let running = RunningCalls::default();
        let release = CancellationToken::new();
        let _turn = supervisor.track_turn(&id, release.clone(), running.clone());

        let waiter = running.start();
        let sibling = running.start();
        assert!(!supervisor.release_parked_turn(&id));
        assert!(!release.is_cancelled());

        drop(sibling);
        assert!(
            supervisor.release_parked_turn(&id),
            "only the waiter is left"
        );
        assert!(release.is_cancelled());
        drop(waiter);
    }

    #[test]
    fn a_turn_release_is_tracked_only_while_its_guard_lives() {
        let sup = make_supervisor();
        let id = SessionId::from("s");
        let guard = sup.track_turn(&id, CancellationToken::new(), RunningCalls::default());
        assert!(sup.turn_releases.contains_key(&id));
        drop(guard);
        assert!(!sup.turn_releases.contains_key(&id));
    }

    #[test]
    fn background_subagent_tracking_adds_and_clears() {
        let sup = make_supervisor();
        let id = SessionId::from("parent");
        let c1 = SessionId::from("child-1");
        let c2 = SessionId::from("child-2");
        assert!(!sup.has_in_flight_background_jobs(&id));
        sup.note_background_job_started(
            &id,
            InFlightJob {
                handle: "bg-c1".into(),
                kind: "explorer".to_string(),
                task_summary: "find X".to_string(),
                private_summary: false,
                session: Some(c1.clone()),
                cancel_token: CancellationToken::new(),
            },
        );
        sup.note_background_job_started(
            &id,
            InFlightJob {
                handle: "bg-c2".into(),
                kind: "planner".to_string(),
                task_summary: "draft Y".to_string(),
                private_summary: false,
                session: Some(c2.clone()),
                cancel_token: CancellationToken::new(),
            },
        );
        assert!(sup.has_in_flight_background_jobs(&id));
        assert!(sup.is_background_job_in_flight(&id, &"bg-c1".into()));
        sup.note_background_job_finished(&id, &"bg-c1".into());
        assert!(
            sup.has_in_flight_background_jobs(&id),
            "still one in-flight after one finished"
        );
        assert!(!sup.is_background_job_in_flight(&id, &"bg-c1".into()));
        sup.note_background_job_finished(&id, &"bg-c2".into());
        assert!(
            !sup.has_in_flight_background_jobs(&id),
            "map must clear once every dispatch finishes"
        );
    }

    #[test]
    fn take_in_flight_drains_and_suppresses() {
        // `/stop` drains the registry; afterwards each child reads as
        // not-in-flight, so its escort suppresses the delivery. The
        // drained entries carry the child's cancel token so `/stop` can stop a
        // subagent that hasn't created its turn row yet (the pre-turn window).
        let sup = make_supervisor();
        let id = SessionId::from("parent");
        let c1 = SessionId::from("child-1");
        let c2 = SessionId::from("child-2");
        let tok1 = CancellationToken::new();
        sup.note_background_job_started(
            &id,
            InFlightJob {
                handle: "bg-c1".into(),
                kind: "explorer".to_string(),
                task_summary: "find X".to_string(),
                private_summary: false,
                session: Some(c1.clone()),
                cancel_token: tok1.clone(),
            },
        );
        sup.note_background_job_started(
            &id,
            InFlightJob {
                handle: "bg-c2".into(),
                kind: "planner".to_string(),
                task_summary: "draft Y".to_string(),
                private_summary: false,
                session: Some(c2.clone()),
                cancel_token: CancellationToken::new(),
            },
        );
        let mut taken = sup.take_in_flight_background_jobs(&id);
        taken.sort_by(|a, b| a.task_summary.cmp(&b.task_summary));
        assert_eq!(taken.len(), 2);
        assert_eq!(taken[0].task_summary, "draft Y");
        assert_eq!(taken[1].task_summary, "find X");
        // The drained entry's token is the live child handle: cancelling it
        // (what `/stop` does) trips the original token.
        assert!(!tok1.is_cancelled());
        taken[1].cancel_token.cancel();
        assert!(
            tok1.is_cancelled(),
            "/stop stops the child via its stored token"
        );
        assert!(!sup.has_in_flight_background_jobs(&id));
        assert!(!sup.is_background_job_in_flight(&id, &"bg-c1".into()));
        // A second drain is empty (idempotent), and `finished` is a no-op.
        assert!(sup.take_in_flight_background_jobs(&id).is_empty());
        sup.note_background_job_finished(&id, &"bg-c1".into());
    }

    #[test]
    fn background_subagent_finished_on_unknown_parent_is_a_noop() {
        let sup = make_supervisor();
        // Removing without a prior start must not panic — the escort's
        // `finished` is unconditional, so this edge case is reachable if the
        // spawn path bailed before registering (or `/stop` already drained).
        sup.note_background_job_finished(&SessionId::from("ghost"), &"bg-ghost".into());
        assert!(!sup.has_in_flight_background_jobs(&SessionId::from("ghost")));
    }

    #[test]
    fn cancel_in_flight_background_matches_by_advertised_handle() {
        let sup = make_supervisor();
        let parent = SessionId::from("parent");
        // The handle the agent sees (and passes to JobStop) is the registry
        // key, distinct from the session the job runs in.
        let child = SessionId::from("child-xyz");
        let tok = CancellationToken::new();
        sup.note_background_job_started(
            &parent,
            InFlightJob {
                handle: "bg-handle-1".into(),
                kind: "explorer".to_string(),
                task_summary: "find X".to_string(),
                private_summary: false,
                session: Some(child.clone()),
                cancel_token: tok.clone(),
            },
        );
        // JobStop by the advertised handle must find it.
        let removed = sup.cancel_in_flight_background(&parent, "bg-handle-1");
        assert!(removed.is_some(), "must match by advertised handle");
        assert!(tok.is_cancelled(), "the child's token is cancelled");
        assert!(!sup.has_in_flight_background_jobs(&parent));
        // An unknown handle is a no-op.
        assert!(
            sup.cancel_in_flight_background(&parent, "bg-nope")
                .is_none()
        );
    }

    #[test]
    fn list_all_in_flight_background_spans_parents() {
        let sup = make_supervisor();
        let p1 = SessionId::from("p1");
        let p2 = SessionId::from("p2");
        sup.note_background_job_started(
            &p1,
            InFlightJob {
                handle: "bg-1".into(),
                kind: "explorer".to_string(),
                task_summary: "a".to_string(),
                private_summary: false,
                session: Some(SessionId::from("c1").clone()),
                cancel_token: CancellationToken::new(),
            },
        );
        sup.note_background_job_started(
            &p1,
            InFlightJob {
                handle: "bg-2".into(),
                kind: "planner".to_string(),
                task_summary: "b".to_string(),
                private_summary: false,
                session: Some(SessionId::from("c2").clone()),
                cancel_token: CancellationToken::new(),
            },
        );
        sup.note_background_job_started(
            &p2,
            InFlightJob {
                handle: "bg-3".into(),
                kind: "reviewer".to_string(),
                task_summary: "c".to_string(),
                private_summary: false,
                session: Some(SessionId::from("c3").clone()),
                cancel_token: CancellationToken::new(),
            },
        );
        let all = sup.list_all_in_flight_background();
        assert_eq!(all.len(), 3, "collects across both parents");
        assert!(all.iter().all(|(_, job)| !job.task_summary.is_empty()));
        let mut handles: Vec<_> = all.iter().map(|(_, info)| info.handle.clone()).collect();
        handles.sort();
        assert_eq!(handles, vec!["bg-1", "bg-2", "bg-3"]);
        // Both parent ids are represented.
        assert!(all.iter().any(|(p, _)| p == &p1));
        assert!(all.iter().any(|(p, _)| p == &p2));
    }

    #[tokio::test]
    async fn reap_idle_skips_parent_with_in_flight_background_subagent() {
        use chrono::Utc;

        let session_store = Arc::new(MemorySessionStore::new());
        let folder_store = Arc::new(MemorySessionFolderStore::new());
        let sessions = SessionManager::new(session_store.clone(), folder_store);

        let user = User {
            id: "u".to_string(),
            name: None,
            channel: ChannelType::tui(),
        };
        let mut parent = sessions
            .create_session(user, ChannelType::tui())
            .await
            .unwrap();
        parent.last_active = Utc::now() - Duration::seconds(120);
        session_store.save(&parent).await.unwrap();

        let supervisor = make_supervisor();
        let (mailbox_tx, mut mailbox_rx) = mailbox::channel(8);
        supervisor
            .register_if_absent(parent.id.clone(), mailbox_tx)
            .expect("first insert");

        // Dispatch a background subagent.
        let child = SessionId::from("child");
        supervisor.note_background_job_started(
            &parent.id,
            InFlightJob {
                handle: "bg-child".into(),
                kind: "explorer".to_string(),
                task_summary: "task".to_string(),
                private_summary: false,
                session: Some(child.clone()),
                cancel_token: CancellationToken::new(),
            },
        );

        // Reaper should skip the parent.
        let reaped = supervisor.reap_idle(&sessions, Duration::seconds(60)).await;
        assert_eq!(reaped, 0, "parent must be protected while subagent runs");
        assert!(mailbox_rx.try_recv().is_err(), "no Shutdown queued");

        // Once the subagent finishes, the reaper proceeds on the next tick.
        supervisor.note_background_job_finished(&parent.id, &"bg-child".into());
        let reaped = supervisor.reap_idle(&sessions, Duration::seconds(60)).await;
        assert_eq!(reaped, 1, "parent must be reaped after subagent clears");
        assert!(matches!(mailbox_rx.try_recv(), Ok(AgentMessage::ActorStop)));
    }
}
