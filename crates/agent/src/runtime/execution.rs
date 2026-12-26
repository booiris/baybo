//! Authority and task ownership shared by a turn and its native children.
use std::sync::Arc;

use anyhow::{Result, ensure};
use baybo_model::{
    ChatMessage, ContentBlock, Role, Session, SessionId, SubagentBackend, TriggerSource,
};
use baybo_super_agent::WorkAccess;
use baybo_tools::{ApprovalDecision, ReadScope, Tool, ToolContext, ToolError};
use baybo_trace::SpanRecorder;
use baybo_turn::TurnInput;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use super::worker::Execution;

/// Ordinary turns use the default context. Only an admitted claim can supply
/// additional authority checks, a shared budget and a task owner.
#[derive(Clone, Default)]
pub struct ExecutionContext {
    claim: Option<Arc<Execution>>,
}

// Tool adapters call back through process-wide ports (subagent spawn and
// job adoption). Only the invocation can lend its owner to those callbacks.
// Spawned tasks capture it explicitly before crossing the task boundary.
tokio::task_local! {
    static INVOCATION: ExecutionContext;
}

impl ExecutionContext {
    pub(super) fn claimed(claim: Arc<Execution>) -> Self {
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

    pub(super) fn tracker(&self) -> Option<TaskTracker> {
        self.claim.as_ref().map(|owner| owner.tasks.clone())
    }

    pub(crate) fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        match self.tracker() {
            Some(tracker) => tracker.spawn(task),
            None => tokio::spawn(task),
        };
    }

    pub(crate) async fn run<F: Future>(&self, future: F) -> F::Output {
        match &self.claim {
            Some(owner) => owner.scope(future).await,
            None => future.await,
        }
    }

    fn owns(&self, session: &Session) -> bool {
        match &self.claim {
            Some(owner) => owner.owns(session),
            None => !session.trigger.is_worker(),
        }
    }

    fn owns_actor(&self, session: &Session) -> bool {
        self.owns(session) && (self.claim.is_none() || session.lineage.is_some())
    }

    pub(crate) async fn admit_actor(
        &self,
        session: &Session,
        recorder: &mut Arc<SpanRecorder>,
    ) -> Result<()> {
        ensure!(self.owns_actor(session), "actor execution scope mismatch");
        if let Some(owner) = &self.claim {
            owner.check().await?;
            *recorder = Arc::new(recorder.metadata_only());
        }
        Ok(())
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
        if let Some(owner) = &self.claim {
            owner.check().await?;
            if !matches!(backend, SubagentBackend::Baybo) {
                owner.block();
                anyhow::bail!("child cannot enforce execution policy and call budget");
            }
        }
        Ok(())
    }

    pub(super) fn job_delivery(&self) -> super::background_jobs::JobDelivery {
        use super::background_jobs::JobDelivery;
        match &self.claim {
            Some(owner) => {
                let owner = owner.clone();
                JobDelivery::InTurn {
                    cancel: owner.cancel.clone(),
                    finish: Box::new(move |result| match result {
                        Some(pending) => owner.results.lock().push(pending),
                        None => owner.block(),
                    }),
                }
            }
            None => JobDelivery::Notify,
        }
    }

    pub(super) fn cancel_token(&self) -> Option<CancellationToken> {
        self.claim.as_ref().map(|owner| owner.cancel.clone())
    }

    pub(super) async fn check(&self) -> Result<()> {
        if let Some(owner) = &self.claim {
            owner.check().await?;
        }
        Ok(())
    }

    pub(super) async fn before_iteration(&self) -> Result<()> {
        self.check().await?;
        ensure!(
            !self.claim.as_ref().is_some_and(|owner| owner.blocked()),
            "action blocked"
        );
        Ok(())
    }

    fn access(&self) -> WorkAccess {
        self.claim
            .as_ref()
            .map_or(WorkAccess::Inherit, |owner| owner.request.grant.access())
    }

    pub(super) fn shared_context(&self) -> bool {
        self.access() == WorkAccess::Inherit
    }

    fn permits_tool(&self, name: &str, native_read: impl FnOnce() -> bool) -> bool {
        match self.access() {
            WorkAccess::Inherit => true,
            WorkAccess::ReadOnly => name == baybo_tools::READ_TOOL_NAME && native_read(),
            WorkAccess::MaterialsOnly | WorkAccess::Deny => false,
        }
    }

    pub(super) fn offers(&self, name: &str, registry: &baybo_tools::ToolRegistry) -> bool {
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
            Some(owner) => {
                owner.matches(trigger)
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
        if let Some(owner) = &self.claim {
            owner.block();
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
        if let Some(owner) = &self.claim {
            owner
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
            Some(owner) => reads.and_then(|_| owner.transcript_reader(session)),
            None => reads,
        }
    }

    pub(super) fn read_scope(&self) -> ReadScope {
        if self.shared_context() {
            ReadScope::Session
        } else {
            ReadScope::WorkspaceFiles
        }
    }

    pub(super) fn record_approval(&self, decision: Option<ApprovalDecision>) {
        if decision == Some(ApprovalDecision::Deny) {
            self.block();
        }
    }

    fn root(&self, session: &SessionId) -> Option<&Execution> {
        self.claim
            .as_deref()
            .filter(|owner| owner.request.session_id == *session)
    }

    pub(super) async fn prepare_request(
        &self,
        session: &SessionId,
        messages: &mut Vec<ChatMessage>,
    ) -> Result<()> {
        self.check().await?;
        if let Some(owner) = self.root(session) {
            let instructions = ContentBlock::Text(owner.instructions()?);
            if let Some(system) = messages.first_mut().filter(|m| m.role == Role::System) {
                system.content.push(instructions);
            } else {
                messages.insert(0, ChatMessage::system(vec![instructions]));
            }
        }
        Ok(())
    }

    pub(super) async fn pending_results(&self, session: &SessionId) -> Result<Vec<ContentBlock>> {
        match self.root(session) {
            Some(owner) => owner.drain().await,
            None => Ok(Vec::new()),
        }
    }
}
