//! Authority and task ownership shared by a turn and its native children.
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Result, ensure};
use baybo_llm::{
    LlmError,
    guard::{AttemptGuard, CallReservation},
};
use baybo_model::{
    ContentBlock, PendingBackgroundResult, Session, SessionId, SubagentBackend, TriggerSource,
};
use baybo_process::ProcessScope;
use baybo_store::StoredMessage;
use baybo_super_agent::{
    CurrentGrant, ExecutionRequest, GrantDenial, GrantError, GrantResult, SuperAgentManager,
    WorkAccess, check_current,
};
use baybo_tools::background::DispatchRecord;
use baybo_tools::{
    ApprovalDecision, READ_TOOL_NAME, ReadPolicy, Tool, ToolContext, ToolError, ToolRegistry,
    VirtualReadResolver,
};
use baybo_turn::{TurnCancellationGuard, TurnInput};
use baybo_workspace::WorkspacePaths;
use parking_lot::Mutex;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use super::background_jobs::job_result_blocks;
use super::virtual_read::{SessionTranscript, SessionTranscriptReader};
use super::worker::WorkerConfig;
use crate::{SecurityGateway, SessionManager};

pub(super) const POLICY_POLL: Duration = Duration::from_millis(100);

/// Ordinary turns have no additional constraints. A Worker and its native
/// descendants share the same cancellation, call budget and task tracker.
#[derive(Clone, Default)]
pub struct ExecutionContext {
    work: Option<Arc<WorkExecution>>,
}

struct WorkExecution {
    request: ExecutionRequest,
    manager: SuperAgentManager,
    current_grant: CurrentGrant,
    denial: OnceLock<GrantDenial>,
    sessions: Arc<SessionManager>,
    security: Arc<SecurityGateway>,
    cancel: CancellationToken,
    tasks: TaskTracker,
    processes: ProcessScope,
    job_results: Mutex<Vec<PendingBackgroundResult>>,
    remaining_calls: AtomicU32,
    blocked: AtomicBool,
}

impl WorkExecution {
    fn authorization(&self) -> GrantResult<()> {
        if let Some(reason) = self.denial.get() {
            return Err(GrantError::Denied(*reason));
        }
        let access = check_current(
            &self.request.grant,
            self.request.work_id,
            &self.current_grant,
        );
        if let Err(GrantError::Denied(reason)) = access {
            self.revoke(reason);
        }
        access
    }

    fn revoke(&self, reason: GrantDenial) {
        let _ = self.denial.set(reason);
        self.cancel.cancel();
    }

    async fn wait_for_policy(&self) -> Result<()> {
        loop {
            ensure!(!self.cancel.is_cancelled(), "worker cancelled");
            match self.authorization() {
                Ok(()) => return Ok(()),
                Err(GrantError::Unavailable) => tokio::select! {
                    _ = self.cancel.cancelled() => anyhow::bail!("worker cancelled"),
                    _ = tokio::time::sleep(POLICY_POLL) => {}
                },
                Err(error) => return Err(error.into()),
            }
        }
    }

    async fn check(&self) -> Result<()> {
        self.wait_for_policy().await?;
        self.manager.check_running(&self.request).await?;
        self.wait_for_policy().await
    }

    fn block(&self) {
        self.blocked.store(true, Ordering::Release);
    }

    fn reserve_call(&self) -> Result<CallReservation, LlmError> {
        match self.authorization() {
            Ok(()) => {}
            Err(GrantError::Unavailable) => return Ok(CallReservation::WaitForPolicy),
            Err(GrantError::Denied(_)) => {
                return Err(LlmError::GuardRejected("Work no longer authorized".into()));
            }
        }
        if self.cancel.is_cancelled() {
            return Err(LlmError::GuardRejected("Work cancelled".into()));
        }
        self.remaining_calls
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
            .map(|_| CallReservation::Reserved)
            .map_err(|_| {
                self.block();
                LlmError::GuardRejected("Work call budget exhausted".into())
            })
    }
}

// The process-wide subagent and job ports capture the caller during tool
// invocation. Tokio task locals do not automatically follow a spawn.
tokio::task_local! {
    static INVOCATION: ExecutionContext;
}

impl ExecutionContext {
    pub(super) fn for_worker(
        config: &WorkerConfig,
        request: &ExecutionRequest,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            work: Some(Arc::new(WorkExecution {
                request: request.clone(),
                manager: config.manager.clone(),
                current_grant: config.current_grant.clone(),
                denial: OnceLock::new(),
                sessions: config.sessions.clone(),
                security: config.security.clone(),
                cancel,
                tasks: TaskTracker::new(),
                processes: ProcessScope::default(),
                job_results: Mutex::default(),
                remaining_calls: AtomicU32::new(request.call_limit.get()),
                blocked: AtomicBool::new(false),
            })),
        }
    }

    pub(crate) fn caller() -> Self {
        INVOCATION.try_with(Clone::clone).unwrap_or_default()
    }

    pub(super) async fn invoke<T>(
        &self,
        call: impl Future<Output = Result<T, ToolError>>,
    ) -> Result<T, ToolError> {
        let invocation = INVOCATION.scope(self.clone(), call);
        let result = match &self.work {
            Some(work) => work.processes.clone().run(invocation).await,
            None => invocation.await,
        };
        // The trace boundary sanitizes errors to text and loses their type.
        if matches!(result, Err(ToolError::Denied { .. })) {
            self.block();
        }
        result
    }

    pub(super) fn background_dispatch(&self) -> DispatchRecord {
        DispatchRecord::new(self.work.as_ref().map(|work| work.tasks.clone()))
    }

    pub(crate) fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        match &self.work {
            Some(work) => work.tasks.spawn(work.processes.clone().run(task)),
            None => tokio::spawn(task),
        };
    }

    // The owning Turn must stay live until even cancelled children have exited.
    pub(super) fn release_after_tasks(&self, reservation: TurnCancellationGuard) {
        let Some(work) = &self.work else { return };
        work.tasks.close();
        if !work.tasks.is_empty() || !work.processes.exited() {
            work.cancel.cancel();
            let tasks = work.tasks.clone();
            let processes = work.processes.clone();
            let work_id = work.request.work_id;
            let turn_id = work.request.attempt.turn_id;
            tokio::spawn(async move {
                tasks.wait().await;
                if !processes.exited() {
                    tracing::warn!(%work_id, %turn_id, "Work process exit unconfirmed, retaining capacity");
                    while !processes.exited() {
                        tokio::time::sleep(POLICY_POLL).await;
                    }
                }
                drop(reservation);
            });
        }
    }

    pub(super) fn owns_claim(&self, request: &ExecutionRequest) -> bool {
        self.work
            .as_ref()
            .is_some_and(|work| work.request == *request)
    }

    pub(crate) async fn with_call_guard<F: Future>(&self, future: F) -> F::Output {
        let Some(work) = self.work.clone() else {
            return future.await;
        };
        let policy = work.clone();
        let guard = AttemptGuard {
            wait: Arc::new(move || {
                let policy = policy.clone();
                Box::pin(async move {
                    policy
                        .wait_for_policy()
                        .await
                        .map_err(|_| LlmError::GuardRejected("Work no longer authorized".into()))
                })
            }),
            reserve: Arc::new(move || work.reserve_call()),
        };
        baybo_llm::guard::with_call_guard(guard, future).await
    }

    pub(super) fn denial(&self) -> Option<GrantDenial> {
        self.work.as_ref()?.denial.get().copied()
    }

    pub(super) fn revoke(&self, reason: GrantDenial) {
        if let Some(work) = &self.work {
            work.revoke(reason);
        }
    }

    pub(super) async fn while_authorized<F: Future>(&self, future: F) -> Result<F::Output> {
        let Some(work) = &self.work else {
            return Ok(future.await);
        };
        // A deferred memory write runs after Work settlement, so it needs the
        // live grant without requiring the attempt to still be Running.
        let body = self.with_call_guard(future);
        tokio::pin!(body);
        let mut tick = tokio::time::interval(POLICY_POLL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            work.wait_for_policy().await?;
            tokio::select! {
                biased;
                _ = work.cancel.cancelled() => anyhow::bail!("worker cancelled"),
                result = &mut body => return Ok(result),
                _ = tick.tick() => {}
            }
        }
    }

    fn matches_trigger(&self, trigger: &TriggerSource) -> bool {
        trigger.work_id() == self.work.as_ref().map(|work| work.request.work_id)
    }

    fn owns(&self, session: &Session) -> bool {
        self.matches_trigger(&session.trigger)
            && self.work.as_ref().is_none_or(|work| {
                session.root_session_id == work.request.session_id
                    && session.user.id == work.request.grant.agent.owner
            })
    }

    pub(super) fn admit_worker(&self, session: &Session) -> Result<CancellationToken> {
        let Some(work) = &self.work else {
            anyhow::bail!("missing worker execution");
        };
        ensure!(
            self.owns(session)
                && session.lineage.is_none()
                && session.id == work.request.session_id,
            "worker context mismatch"
        );
        Ok(work.cancel.clone())
    }

    fn owns_actor(&self, session: &Session) -> bool {
        self.owns(session) && (self.work.is_none() || session.lineage.is_some())
    }

    pub(crate) async fn admit_actor(&self, session: &Session) -> Result<()> {
        ensure!(self.owns_actor(session), "actor execution scope mismatch");
        self.check().await
    }

    pub(super) fn admit_turn(&self, session: &Session, input: &TurnInput) -> Result<()> {
        ensure!(
            self.owns_actor(session)
                && !matches!(
                    input,
                    TurnInput::SuperAgentRun(_) | TurnInput::SuperAgentRoute(_)
                )
                && (self.work.is_none() || matches!(input, TurnInput::Spawned(_))),
            "turn requires a matching execution scope"
        );
        Ok(())
    }

    pub(super) async fn admit_child(
        &self,
        parent: &Session,
        backend: &SubagentBackend,
        default_anchor: impl FnOnce() -> CancellationToken,
    ) -> Result<CancellationToken> {
        ensure!(self.owns(parent), "parent execution scope mismatch");
        let Some(work) = &self.work else {
            return Ok(default_anchor());
        };
        work.check().await?;
        if !matches!(backend, SubagentBackend::Baybo) {
            work.block();
            anyhow::bail!("child cannot enforce execution policy and call budget");
        }
        Ok(work.cancel.clone())
    }

    pub(super) async fn check(&self) -> Result<()> {
        if let Some(work) = &self.work {
            work.check().await?;
        }
        Ok(())
    }

    pub(super) async fn before_iteration(&self) -> Result<()> {
        self.check().await?;
        ensure!(!self.blocked(), "action blocked");
        Ok(())
    }

    fn access(&self) -> WorkAccess {
        self.work
            .as_ref()
            .map_or(WorkAccess::Inherit, |work| work.request.grant.agent.access)
    }

    pub(super) fn inherits_agent_access(&self) -> bool {
        self.access() == WorkAccess::Inherit
    }

    fn permits_tool(&self, name: &str, native_read: impl FnOnce() -> bool) -> bool {
        match self.access() {
            WorkAccess::Inherit => true,
            WorkAccess::ReadOnly => name == READ_TOOL_NAME && native_read(),
            WorkAccess::MaterialsOnly | WorkAccess::Deny => false,
        }
    }

    pub(super) fn offers_tool(&self, name: &str, registry: &ToolRegistry) -> bool {
        self.permits_tool(name, || {
            registry.get(name).is_some_and(|tool| tool.is_native_read())
        })
    }

    pub(super) async fn wait_for_tool(
        &self,
        registry: &ToolRegistry,
        name: &str,
        turn: &CancellationToken,
    ) -> Result<()> {
        if let Some(work) = &self.work
            && self.inherits_agent_access()
            && name.contains('/')
        {
            loop {
                work.wait_for_policy().await?;
                if !registry.mcp_offline(name).await {
                    break;
                }
                tokio::select! {
                    _ = turn.cancelled() => anyhow::bail!("turn cancelled"),
                    _ = work.cancel.cancelled() => anyhow::bail!("worker cancelled"),
                    _ = tokio::time::sleep(POLICY_POLL) => {}
                }
            }
        }
        Ok(())
    }

    pub(super) async fn authorize_tool(
        &self,
        trigger: &TriggerSource,
        name: &str,
        tool: Option<&dyn Tool>,
    ) -> Result<(), ToolError> {
        if !self.matches_trigger(trigger)
            || !self.permits_tool(name, || tool.is_some_and(|t| t.is_native_read()))
            || self.before_iteration().await.is_err()
        {
            return Err(self.deny(name));
        }
        Ok(())
    }

    pub(super) fn blocked(&self) -> bool {
        self.work
            .as_ref()
            .is_some_and(|work| work.blocked.load(Ordering::Acquire))
    }

    fn block(&self) {
        if let Some(work) = &self.work {
            work.block();
        }
    }

    fn deny(&self, name: &str) -> ToolError {
        self.block();
        ToolError::Denied {
            tool: name.into(),
            reason: "tool outside active execution scope".into(),
        }
    }

    pub(super) async fn before_execute(
        &self,
        tool: &dyn Tool,
        ctx: &ToolContext,
    ) -> Result<(), ToolError> {
        let Some(work) = &self.work else {
            return Ok(());
        };
        let deny = |_| self.deny(tool.name());
        if work.request.grant.agent.workspace != ctx.workspace_paths.root() {
            return Err(self.deny(tool.name()));
        }
        work.check().await.map_err(deny)?;
        if !tool.is_native_read() {
            work.manager
                .begin_effect(&work.request)
                .await
                .map_err(|_| self.deny(tool.name()))?;
            work.check().await.map_err(deny)?;
        }
        Ok(())
    }

    pub(super) fn virtual_reads(
        &self,
        reads: Option<Arc<dyn VirtualReadResolver>>,
        session: &SessionId,
    ) -> Option<Arc<dyn VirtualReadResolver>> {
        let Some(work) = &self.work else { return reads };
        if reads.is_none() || !self.inherits_agent_access() {
            return None;
        }
        Some(Arc::new(SessionTranscriptReader::new(
            Arc::new(WorkerTranscript {
                work: work.clone(),
                session: session.clone(),
            }),
            WorkspacePaths::new(&work.request.grant.agent.workspace),
        )))
    }

    pub(super) fn read_policy(&self) -> ReadPolicy {
        if self.inherits_agent_access() {
            ReadPolicy::Standard
        } else {
            ReadPolicy::WorkDirOnly
        }
    }

    pub(super) fn record_approval(&self, decision: Option<ApprovalDecision>) {
        if decision == Some(ApprovalDecision::Deny) {
            self.block();
        }
    }

    pub(super) fn collects_job_results(&self) -> bool {
        self.work.is_some()
    }

    pub(super) async fn wait_for_job_stop(&self, shutdown: &CancellationToken) {
        match &self.work {
            Some(work) => tokio::select! {
                _ = work.cancel.cancelled() => {},
                _ = shutdown.cancelled() => {},
            },
            None => shutdown.cancelled().await,
        }
    }

    pub(super) fn finish_job(&self, result: Option<PendingBackgroundResult>) {
        if let Some(work) = &self.work {
            match result {
                Some(result) => work.job_results.lock().push(result),
                None => work.block(),
            }
        }
    }

    pub(super) async fn wait_for_job_results(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<ContentBlock>> {
        let Some(work) = &self.work else {
            return Ok(Vec::new());
        };
        // A child is itself counted by the tracker and must never join it.
        if work.request.session_id != *session_id
            || (work.tasks.is_empty() && work.job_results.lock().is_empty())
        {
            return Ok(Vec::new());
        }
        work.tasks.close();
        work.tasks.wait().await;
        work.tasks.reopen();
        work.check().await?;
        let results = std::mem::take(&mut *work.job_results.lock());
        job_result_blocks(&work.security, results).await
    }
}

struct WorkerTranscript {
    work: Arc<WorkExecution>,
    session: SessionId,
}

#[async_trait::async_trait]
impl SessionTranscript for WorkerTranscript {
    async fn transcript_from(
        &self,
        session_id: &SessionId,
        from_ordinal: i64,
    ) -> Result<Vec<StoredMessage>> {
        ensure!(*session_id == self.session, "no such session transcript");
        self.work.check().await?;
        let request = &self.work.request;
        Ok(self
            .work
            .sessions
            .worker_transcript_from(
                session_id,
                &request.session_id,
                request.work_id,
                &request.grant.agent.owner,
                from_ordinal,
            )
            .await?)
    }
}
