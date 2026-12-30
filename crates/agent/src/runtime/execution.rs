//! Authority and task ownership shared by a turn and its native children.
use std::sync::Arc;

use anyhow::{Result, ensure};
use baybo_model::{ContentBlock, Session, SessionId, SubagentBackend, TriggerSource};
use baybo_super_agent::WorkAccess;
use baybo_tools::{ApprovalDecision, ReadPolicy, Tool, ToolContext, ToolError};
use baybo_turn::TurnInput;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use super::worker::WorkClaim;

/// Ordinary turns use the default context. Only an admitted claim can supply
/// additional authority checks, a shared budget and task tracking.
#[derive(Clone, Default)]
pub struct ExecutionContext {
    claim: Option<Arc<WorkClaim>>,
}

// Tool adapters call back through process-wide ports (subagent spawn and
// job adoption). Only the invocation can lend its claim to those callbacks.
// Spawned tasks capture it explicitly before crossing the task boundary.
tokio::task_local! {
    static INVOCATION: ExecutionContext;
}

impl ExecutionContext {
    pub(super) fn from_claim(claim: Arc<WorkClaim>) -> Self {
        Self { claim: Some(claim) }
    }

    pub(crate) fn caller() -> Self {
        INVOCATION.try_with(Clone::clone).unwrap_or_default()
    }

    pub(super) async fn invoke<T>(
        &self,
        call: impl Future<Output = Result<T, ToolError>>,
    ) -> Result<T, ToolError> {
        let result = INVOCATION.scope(self.clone(), call).await;
        // The trace boundary sanitizes errors to text and loses their type.
        if matches!(result, Err(ToolError::Denied { .. })) {
            self.block();
        }
        result
    }

    pub(super) fn task_tracker(&self) -> Option<TaskTracker> {
        self.claim.as_ref().map(|claim| claim.tasks.clone())
    }

    pub(crate) fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        match self.task_tracker() {
            Some(tracker) => tracker.spawn(task),
            None => tokio::spawn(task),
        };
    }

    pub(crate) async fn run<F: Future>(&self, future: F) -> F::Output {
        match &self.claim {
            Some(claim) => claim.with_call_guard(future).await,
            None => future.await,
        }
    }

    fn owns(&self, session: &Session) -> bool {
        match &self.claim {
            Some(claim) => claim.owns(session),
            None => !session.trigger.is_worker(),
        }
    }

    fn owns_actor(&self, session: &Session) -> bool {
        self.owns(session) && (self.claim.is_none() || session.lineage.is_some())
    }

    pub(crate) async fn admit_actor(&self, session: &Session) -> Result<()> {
        ensure!(self.owns_actor(session), "actor execution scope mismatch");
        self.check().await
    }

    pub(super) fn admit_turn(&self, session: &Session, input: &TurnInput) -> Result<()> {
        ensure!(
            self.owns_actor(session)
                && !matches!(input, TurnInput::SuperAgentRun(_))
                && (self.claim.is_none() || matches!(input, TurnInput::Spawned(_))),
            "turn requires a matching execution scope"
        );
        Ok(())
    }

    pub(super) async fn admit_child(
        &self,
        parent: &Session,
        backend: &SubagentBackend,
    ) -> Result<()> {
        ensure!(self.owns(parent), "parent execution scope mismatch");
        if let Some(claim) = &self.claim {
            claim.check().await?;
            if !matches!(backend, SubagentBackend::Baybo) {
                claim.block();
                anyhow::bail!("child cannot enforce execution policy and call budget");
            }
        }
        Ok(())
    }

    pub(super) fn worker_claim(&self) -> Option<Arc<WorkClaim>> {
        self.claim.clone()
    }

    pub(super) fn cancel_token(&self) -> Option<CancellationToken> {
        self.claim.as_ref().map(|claim| claim.cancel.clone())
    }

    pub(super) async fn check(&self) -> Result<()> {
        if let Some(claim) = &self.claim {
            claim.check().await?;
        }
        Ok(())
    }

    pub(super) async fn before_iteration(&self) -> Result<()> {
        self.check().await?;
        ensure!(
            !self.claim.as_ref().is_some_and(|claim| claim.blocked()),
            "action blocked"
        );
        Ok(())
    }

    fn access(&self) -> WorkAccess {
        self.claim.as_ref().map_or(WorkAccess::Inherit, |claim| {
            claim.request.grant.agent.access
        })
    }

    pub(super) fn inherits_agent_access(&self) -> bool {
        self.access() == WorkAccess::Inherit
    }

    fn permits_tool(&self, name: &str, native_read: impl FnOnce() -> bool) -> bool {
        match self.access() {
            WorkAccess::Inherit => true,
            WorkAccess::ReadOnly => name == baybo_tools::READ_TOOL_NAME && native_read(),
            WorkAccess::MaterialsOnly | WorkAccess::Deny => false,
        }
    }

    pub(super) fn offers_tool(&self, name: &str, registry: &baybo_tools::ToolRegistry) -> bool {
        self.permits_tool(name, || {
            registry.get(name).is_some_and(|tool| tool.is_native_read())
        })
    }

    pub(super) async fn authorize_tool(
        &self,
        trigger: &TriggerSource,
        name: &str,
        tool: Option<&dyn Tool>,
    ) -> Result<(), ToolError> {
        let allowed = match &self.claim {
            Some(claim) => {
                claim.matches_trigger(trigger)
                    && self.permits_tool(name, || tool.is_some_and(|t| t.is_native_read()))
                    && self.before_iteration().await.is_ok()
            }
            None => !trigger.is_worker(),
        };
        if !allowed {
            return Err(self.deny(name));
        }
        Ok(())
    }

    fn block(&self) {
        if let Some(claim) = &self.claim {
            claim.block();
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
        if let Some(claim) = &self.claim {
            claim
                .before_tool(tool, ctx.workspace_paths.root())
                .await
                .map_err(|_| self.deny(tool.name()))?;
        }
        Ok(())
    }

    pub(super) fn virtual_reads(
        &self,
        reads: Option<Arc<dyn baybo_tools::VirtualReadResolver>>,
        session: &SessionId,
    ) -> Option<Arc<dyn baybo_tools::VirtualReadResolver>> {
        match &self.claim {
            Some(claim) => reads.and_then(|_| claim.transcript_reader(session)),
            None => reads,
        }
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

    pub(super) async fn wait_for_job_results(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<ContentBlock>> {
        match &self.claim {
            Some(claim) if claim.request.session_id == *session_id => {
                claim.wait_for_job_results().await
            }
            _ => Ok(Vec::new()),
        }
    }
}
