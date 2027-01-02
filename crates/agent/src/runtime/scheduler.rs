//! One dispatcher per authenticated owner, under the Gateway workspace lock.
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Result, ensure};
use baybo_channels::Channel;
use baybo_model::WorkId;
use baybo_storage::sqlite::SqliteEventLog;
use baybo_super_agent::intake::Intake;
use baybo_super_agent::{
    Attempt, ExecutionRequest, GrantError, MissingTurn, Settlement, SuperAgentError, WorkSnapshot,
    WorkState,
};
use baybo_turn::{CancelReason, TurnIdle, TurnInputKind, TurnLifecycleEvent};
use chrono::{DateTime, Utc};
use parking_lot::RwLock;
use tokio::sync::{Notify, broadcast, mpsc, watch};
use tokio::task::{Id, JoinError, JoinSet};
use tokio::time::{Instant, MissedTickBehavior, timeout_at};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::agent_loop::PendingMemoryWrite;
use super::worker::Worker;
pub use super::worker::{Material, MaterialReader, WorkerConfig};
use crate::actor::super_agent_session::{SuperAgentSessionConfig, SuperAgentSessionInbox};
use crate::runtime::intake::accepted_input_reader;
use crate::{ActorSpawner, AgentSupervisor};

mod dispatcher;

const SCAN_INTERVAL: Duration = Duration::from_secs(5);
const EXIT_CHECK: Duration = Duration::from_millis(250);
// Leave room for the memory backends' ten-minute extraction requests.
const MEMORY_WRITE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

struct Shared {
    worker: Worker,
    policy_ready: watch::Receiver<bool>,
    wake: Notify,
    enabled: AtomicBool,
    pending_exits: RwLock<Vec<WorkId>>,
    shutdown: CancellationToken,
}

/// Clone for owner operations and SuperAgentSession. All operations use the scheduler's original
/// Worker, including its pending memory writes and cancellation registry.
#[derive(Clone)]
pub struct WorkControl(Arc<Shared>);

impl WorkControl {
    /// A coalescible hint after Work changes or dispatch resumes.
    pub fn wake(&self) {
        self.0.wake.notify_one();
    }

    pub fn dispatch_enabled(&self) -> bool {
        !self.0.shutdown.is_cancelled()
            && self.0.worker.config.read_material.is_some()
            && !self.dispatch_paused()
            && *self.0.policy_ready.borrow()
    }

    pub fn dispatch_paused(&self) -> bool {
        !self.0.enabled.load(Ordering::Acquire)
    }

    /// Last complete scan. A pending exit can still resolve on its own.
    pub fn pending_exits(&self) -> Vec<WorkId> {
        self.0.pending_exits.read().clone()
    }

    pub fn set_dispatch_enabled(&self, enabled: bool) {
        self.0.enabled.store(enabled, Ordering::Release);
        self.wake();
    }

    fn for_owner(&self, owner: &str) -> Result<&Worker, SuperAgentError> {
        if self.0.worker.config.owner != owner {
            return Err(SuperAgentError::Denied);
        }
        Ok(&self.0.worker)
    }

    /// Only safe state, even after loss of execution or delivery authority.
    pub async fn snapshot(&self, owner: &str, id: WorkId) -> Result<WorkSnapshot, SuperAgentError> {
        self.for_owner(owner)?
            .config
            .manager
            .owner_snapshot(id, owner)
            .await
    }

    /// An unavailable grant is retryable. Consumers must retain their cursor.
    pub async fn authorization(&self, owner: &str, id: WorkId) -> Result<(), SuperAgentError> {
        let config = &self.for_owner(owner)?.config;
        config
            .manager
            .authorized_snapshot(id, owner, &config.current_grant)
            .await?;
        Ok(())
    }

    pub async fn result(&self, owner: &str, id: WorkId) -> Result<String, SuperAgentError> {
        self.for_owner(owner)?.result(id).await
    }

    /// Stop bypasses the delivery pool. Reserve part of the caller's budget
    /// for reading the durable outcome even when cancellation cannot drain.
    pub async fn stop(&self, owner: &str, id: WorkId, budget: Duration) -> Result<WorkSnapshot> {
        let worker = self.for_owner(owner)?;
        let deadline = Instant::now() + budget;
        let result = timeout_at(deadline - budget / 4, worker.stop(id, budget / 2)).await;
        self.wake();
        if let Ok(Err(error)) = &result
            && matches!(
                error.downcast_ref::<SuperAgentError>(),
                Some(SuperAgentError::Denied)
            )
        {
            return Err(SuperAgentError::Denied.into());
        }
        let snapshot = timeout_at(deadline, self.snapshot(owner, id)).await??;
        match result {
            Ok(Ok(None | Some(TurnIdle::Exited))) => {}
            _ if snapshot.state == WorkState::Cancelled => {}
            _ if matches!(snapshot.state, WorkState::Stopping { .. }) => {
                warn!(work_id = %id, "Work stop committed, exit unconfirmed");
            }
            other => {
                other??;
            }
        }
        Ok(snapshot)
    }
}

/// The Gateway owns this handle. Dropping it also aborts the child JoinSet.
pub struct RunningScheduler {
    pub control: WorkControl,
    tasks: JoinSet<()>,
}

impl RunningScheduler {
    pub async fn shutdown(mut self, deadline: Instant) {
        self.control.0.shutdown.cancel();
        loop {
            match timeout_at(deadline, self.tasks.join_next()).await {
                Ok(Some(Ok(()))) => {}
                Ok(Some(Err(_))) => warn!("owner Work task exited unexpectedly"),
                Ok(None) => break,
                Err(_) => {
                    warn!("Work shutdown deadline reached, preserving unfinished claims");
                    break;
                }
            }
        }
    }
}

impl Drop for RunningScheduler {
    fn drop(&mut self) {
        self.control.0.shutdown.cancel();
    }
}

pub struct WorkScheduler {
    worker: Worker,
    interval: Duration,
}

impl WorkScheduler {
    pub fn new(config: WorkerConfig) -> Self {
        Self {
            worker: Worker::from_config(config),
            interval: SCAN_INTERVAL,
        }
    }

    pub fn with_scan_interval(mut self, interval: Duration) -> Self {
        self.interval = interval.max(Duration::from_millis(1));
        self
    }

    /// Start after process, Turn and pending-ask recovery. Subscription must
    /// precede even the first scan: a recovered delivery may finish immediately.
    pub fn start(self, shutdown: &CancellationToken) -> RunningScheduler {
        self.start_after_policy_sync(shutdown, watch::channel(true).1)
    }

    /// Readiness also covers result reads, recovery and already-admitted claims.
    /// Stops must remain available even when the initial sync fails.
    pub fn start_after_policy_sync(
        self,
        shutdown: &CancellationToken,
        policy_ready: watch::Receiver<bool>,
    ) -> RunningScheduler {
        self.bind(shutdown, policy_ready).start(None)
    }

    /// Bind result and stop access before any recovery or dispatch can begin.
    pub fn bind(
        mut self,
        shutdown: &CancellationToken,
        policy_ready: watch::Receiver<bool>,
    ) -> BoundScheduler {
        let ready = policy_ready.clone();
        let current = self.worker.config.current_grant;
        self.worker.config.current_grant = Arc::new(move |id| {
            if !*ready.borrow() {
                return Err(GrantError::Unavailable);
            }
            current(id)
        });
        let control = WorkControl(Arc::new(Shared {
            worker: self.worker,
            policy_ready,
            wake: Notify::new(),
            enabled: AtomicBool::new(true),
            pending_exits: RwLock::default(),
            shutdown: shutdown.child_token(),
        }));
        BoundScheduler {
            control,
            interval: self.interval,
        }
    }
}

pub struct BoundScheduler {
    control: WorkControl,
    interval: Duration,
}

impl BoundScheduler {
    pub fn control(&self) -> WorkControl {
        self.control.clone()
    }

    /// Bind the inbox to the same owner, policy and result reader as execution.
    pub async fn subscribe_session(
        &self,
        events: &SqliteEventLog,
        intake: &Intake,
        supervisor: AgentSupervisor,
        spawn: ActorSpawner,
        channel: Arc<Channel>,
    ) -> Result<SuperAgentSessionInbox> {
        let config = &self.control.0.worker.config;
        ensure!(
            intake.owner() == config.owner && intake.scope() == config.manager.delivery_scope(),
            "intake and scheduler owner binding mismatch"
        );
        let super_agent_session_id = intake.super_agent_session_id().clone();
        let results = self.control();
        let replies = self.control();
        let routes = intake.clone();
        let inbox = SuperAgentSessionInbox::subscribe(
            events,
            SuperAgentSessionConfig {
                super_agent_session_id: super_agent_session_id.clone(),
                owner: config.owner.clone(),
                sessions: config.sessions.clone(),
                manager: config.manager.clone(),
                current_grant: config.current_grant.clone(),
                read_reply: Arc::new(move |decision| {
                    let control = replies.clone();
                    let intake = routes.clone();
                    Box::pin(async move {
                        use baybo_super_agent::intake::route::{self, Reply};
                        let turns = control.0.worker.config.turns();
                        match intake.decided_reply(&decision, turns).await? {
                            Reply::Text(text) => Ok(text),
                            Reply::Stop(id) => {
                                let snapshot = control
                                    .stop(intake.owner(), id, dispatcher::STOP_BUDGET)
                                    .await?;
                                Ok(route::stopped(&snapshot.state)?)
                            }
                        }
                    })
                }),
                read_result: Arc::new(move |owner, id| {
                    let control = results.clone();
                    Box::pin(async move { control.result(owner, id).await })
                }),
                supervisor,
                spawn,
                channel,
            },
            accepted_input_reader(intake.clone()),
        )?;
        config
            .sessions
            .get_or_create_super_agent_session(&super_agent_session_id, &config.owner)
            .await?;
        Ok(inbox)
    }

    pub fn start_owner(self, inbox: SuperAgentSessionInbox, intake: Intake) -> RunningScheduler {
        let driver =
            dispatcher::Dispatcher::new(self.control(), inbox.clone(), intake, self.interval);
        let mut scheduler = self.start(Some(inbox));
        scheduler.tasks.spawn(driver.run());
        scheduler
    }

    /// Register the reply push receiver before starting the inbox's first page.
    pub fn start(self, inbox: Option<SuperAgentSessionInbox>) -> RunningScheduler {
        let Self { control, interval } = self;
        let config = &control.0.worker.config;
        let events = config.turns().subscribe_lifecycle_events();
        let limit = config.manager.active_limit().get() as usize;
        let (memory, writes) = mpsc::channel(limit);
        let driver = Driver {
            control: control.clone(),
            memory,
            tasks: JoinSet::new(),
            pending: HashMap::new(),
            limit,
        };
        let mut tasks = JoinSet::new();
        tasks.spawn(run_memory_writes(writes, limit));
        if let Some(inbox) = inbox {
            let manager = config.manager.clone();
            let shutdown = control.0.shutdown.clone();
            tasks.spawn(async move {
                inbox.run(manager.session_wake(), interval, shutdown).await;
            });
        }
        tasks.spawn(driver.run(events, interval));
        RunningScheduler { control, tasks }
    }
}

async fn run_memory_writes(mut writes: mpsc::Receiver<(WorkId, PendingMemoryWrite)>, limit: usize) {
    let mut tasks = JoinSet::new();
    let mut closed = false;
    while !closed || !tasks.is_empty() {
        tokio::select! {
            Some(result) = tasks.join_next() => {
                if result.is_err() {
                    warn!("Work memory write exited unexpectedly");
                }
            }
            write = writes.recv(), if !closed && tasks.len() < limit => {
                let Some((id, write)) = write else {
                    closed = true;
                    continue;
                };
                tasks.spawn(async move {
                    if tokio::time::timeout(MEMORY_WRITE_TIMEOUT, write).await.is_err() {
                        warn!(work_id = %id, "Work memory write timed out");
                    }
                });
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Action {
    Deliver,
    Fence(CancelReason),
    Settle,
    Stop,
}

struct Driver {
    control: WorkControl,
    memory: mpsc::Sender<(WorkId, PendingMemoryWrite)>,
    tasks: JoinSet<bool>,
    pending: HashMap<Id, (WorkId, Action)>,
    limit: usize,
}

impl Driver {
    async fn run(
        mut self,
        mut events: broadcast::Receiver<TurnLifecycleEvent>,
        interval: Duration,
    ) {
        let shared = self.control.0.clone();
        let mut ready = shared.policy_ready.clone();
        let mut watching = true;
        let mut tick = tokio::time::interval(interval);
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut startup = true;
        loop {
            tokio::select! {
                biased;
                _ = shared.shutdown.cancelled() => break,
                result = ready.changed(), if watching => {
                    watching = result.is_ok();
                    if watching && *ready.borrow() {
                        shared.worker.config.manager.session_wake().notify_one();
                    }
                }
                Some(result) = self.tasks.join_next_with_id(), if !self.tasks.is_empty() => {
                    if !self.finished(result) { continue; }
                }
                _ = shared.wake.notified() => {}
                _ = tick.tick() => {}
                event = events.recv() => match event {
                    Ok(e) if e.kind == TurnInputKind::SuperAgentRun && e.phase.terminal_status().is_some() => {}
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(missed)) => {
                        warn!(missed, "Work scheduler missed Turn events, reconciling");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            while let Some(result) = self.tasks.try_join_next_with_id() {
                self.finished(result);
            }
            match self.scan(startup).await {
                Ok(()) if startup => {
                    startup = false;
                    self.control.wake();
                }
                Err(_) => warn!("Work candidate scan failed, will retry"),
                _ => {}
            }
        }
        while let Some(result) = self.tasks.join_next_with_id().await {
            self.finished(result);
        }
    }

    fn finished(&mut self, result: Result<(Id, bool), JoinError>) -> bool {
        match result {
            Ok((key, progress)) => {
                self.pending.remove(&key);
                progress
            }
            Err(error) => {
                if let Some((id, action)) = self.pending.remove(&error.id()) {
                    warn!(work_id = %id, ?action, "Work task exited unexpectedly");
                }
                true
            }
        }
    }

    async fn scan(&mut self, startup: bool) -> Result<()> {
        let start = Instant::now();
        let now = Utc::now();
        let shared = self.control.0.clone();
        let manager = &shared.worker.config.manager;
        let mut after = None;
        let mut oldest = None;
        let mut outstanding = 0;
        let mut pending_exits = Vec::new();
        loop {
            let page = manager.candidates(now, after).await?;
            let Some(last) = page.last() else { break };
            after = Some(*last);
            for id in page {
                if shared.shutdown.is_cancelled() {
                    return Ok(());
                }
                let Ok(snapshot) = manager.snapshot(id).await else {
                    warn!(work_id = %id, "Work snapshot unavailable");
                    continue;
                };
                if let WorkState::Queued { retry_at } = snapshot.state {
                    if oldest.is_none_or(|(due, _)| retry_at < due) {
                        oldest = Some((retry_at, id));
                    }
                } else {
                    outstanding += 1;
                }
                if self
                    .reconcile(id, snapshot.state, now, startup, &mut pending_exits)
                    .await
                    .is_err()
                {
                    warn!(work_id = %id, "Work reconciliation failed, retaining durable state");
                }
            }
        }
        *shared.pending_exits.write() = pending_exits;
        if let Some((due, id)) = oldest {
            debug!(work_id = %id, overdue_ms = (now - due).num_milliseconds(), "oldest due Work");
        }
        if startup || outstanding > 0 {
            debug!(
                startup,
                outstanding,
                elapsed_ms = start.elapsed().as_millis(),
                "Work recovery scan"
            );
        }
        Ok(())
    }

    fn busy(&self, id: WorkId, action: Action) -> bool {
        // A concurrent stop must be able to reach a blocked delivery. It has
        // its own bounded lane; settlement cannot be queued behind inference.
        self.pending
            .values()
            .any(|&(other, op)| other == id && (op == Action::Stop) == (action == Action::Stop))
            || self
                .pending
                .values()
                .filter(|(_, op)| *op == action)
                .count()
                >= self.limit
    }

    async fn reconcile(
        &mut self,
        id: WorkId,
        state: WorkState,
        now: DateTime<Utc>,
        startup: bool,
        pending_exits: &mut Vec<WorkId>,
    ) -> Result<()> {
        let shared = self.control.0.clone();
        let config = &shared.worker.config;
        let dispatch =
            !startup && self.control.dispatch_enabled() && !self.busy(id, Action::Deliver);
        match state {
            WorkState::Queued { retry_at } if !startup && retry_at <= now => {
                if let Some(request) = config
                    .manager
                    .reconcile_queued(id, &config.owner, &config.current_grant, dispatch)
                    .await?
                {
                    self.execute(request, Action::Deliver);
                }
            }
            WorkState::Running { active } => {
                let turn_id = active.turn_id;
                let delivering = self.pending.values().any(|p| *p == (id, Action::Deliver));
                if config.turns().is_execution_tracked(&turn_id) {
                    if !delivering {
                        pending_exits.push(id);
                    }
                    debug!(work_id = %id, %turn_id, "Work execution still tracked");
                } else if let Some(turn) = config.turns().get(&turn_id).await? {
                    if !delivering && !turn.is_terminal() {
                        pending_exits.push(id);
                    }
                    if !self.busy(id, Action::Settle) {
                        let request = config.manager.running_request(id).await?;
                        self.execute(request, Action::Settle);
                    }
                } else if !self.busy(id, Action::Settle) {
                    if !config.turns().list_children(&turn_id).await?.is_empty() {
                        pending_exits.push(id);
                        warn!(work_id = %id, %turn_id, "missing Work root has persisted children");
                        return Ok(());
                    }
                    let (request, evidence) = config.manager.recovery_claim(id).await?;
                    if request.attempt != active || config.turns().is_execution_tracked(&turn_id) {
                        return Ok(());
                    }
                    match shared.worker.authorization(&request) {
                        Err(GrantError::Denied(reason)) => {
                            self.execute(request, Action::Fence(reason.into()))
                        }
                        _ if evidence == MissingTurn::UncertainEffects => {
                            self.execute(request, Action::Fence(CancelReason::SystemCrash))
                        }
                        Ok(()) if dispatch => self.execute(request, Action::Deliver),
                        Ok(()) | Err(GrantError::Unavailable) => {}
                    }
                }
            }
            WorkState::Stopping { active } => {
                pending_exits.push(id);
                if !self.busy(id, Action::Stop) {
                    self.stop(id, active);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn execute(&mut self, request: ExecutionRequest, action: Action) {
        let id = request.work_id;
        let control = self.control.clone();
        let memory = self.memory.clone();
        let task = self.tasks.spawn(async move {
            let worker = &control.0.worker;
            let turn_id = request.attempt.turn_id;
            if let Action::Fence(reason) = action {
                if worker.fence(&request, reason).await.is_err() {
                    warn!(work_id = %id, %turn_id, "Work recovery fence failed");
                    return false;
                }
            } else if action == Action::Deliver {
                if !control.dispatch_enabled() {
                    return false;
                }
                if worker.deliver(&request).await.is_err() {
                    warn!(work_id = %id, %turn_id, "Work delivery failed, checking original Turn");
                }
            }
            match worker.settle_deferred(&request, EXIT_CHECK).await {
                Ok(Some((settlement, write))) => {
                    if let Some(write) = write
                        && memory.try_send((id, write)).is_err()
                    {
                        warn!(work_id = %id, "Work memory queue unavailable, skipping best-effort write");
                    }
                    info!(work_id = %id, %turn_id, ?settlement, "Work settled");
                    matches!(settlement, Settlement::Applied(_))
                }
                Ok(None) => {
                    debug!(work_id = %id, %turn_id, "Work awaiting Turn, exit or policy");
                    false
                }
                Err(_) => {
                    warn!(work_id = %id, %turn_id, "Work settlement failed");
                    false
                }
            }
        });
        self.pending.insert(task.id(), (id, action));
    }

    fn stop(&mut self, id: WorkId, active: Attempt) {
        let shared = self.control.0.clone();
        let task = self.tasks.spawn(async move {
            match shared.worker.stop(id, EXIT_CHECK).await {
                Ok(Some(TurnIdle::Exited)) => true,
                Ok(None) => false,
                _ => {
                    warn!(work_id = %id, turn_id = %active.turn_id, "Work stop awaiting exit");
                    false
                }
            }
        });
        self.pending.insert(task.id(), (id, Action::Stop));
    }
}
