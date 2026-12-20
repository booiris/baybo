use super::*;
use crate::runtime::worker::Execution;
use baybo_super_agent::WorkAccess;
use futures::future::BoxFuture;

impl AgentLoop {
    pub(crate) async fn run_worker(
        &mut self,
        session: &mut Session,
        work: &Execution,
        recorder: Arc<SpanRecorder>,
        brief: Vec<ContentBlock>,
    ) -> anyhow::Result<(TurnOutput, Option<BoxFuture<'static, ()>>)> {
        let request = &work.request;
        anyhow::ensure!(
            self.context_manager.session_id() == &request.session_id && work.owns(session),
            "worker context mismatch"
        );
        if let Some(agent) = &request.grant.agent {
            anyhow::ensure!(
                self.context_manager.matches_binding(
                    &agent.workspace,
                    &agent.profile,
                    &agent.channel
                ),
                "worker context binding mismatch"
            );
        }
        let inherit = request.grant.access() == WorkAccess::Inherit;
        work.check().await?;
        if !inherit {
            self.context_manager.restrict_to_materials();
        }
        // Legacy contexts had no durable authority for a cached transcript.
        if request.grant.agent.is_some() {
            self.restore_transcript_from_store().await;
        }
        self.refresh_active_llm();
        work.check().await?;
        self.context_manager.ensure_seeded().await?;
        self.context_manager
            .append(&ChatMessage::user(brief.clone()))
            .await?;
        let turn_id = request.attempt.turn_id;
        let cancellation = TurnCancellation {
            tokens: TurnTokens {
                turn: work.cancel.clone(),
                release: CancellationToken::new(),
            },
            observed: OnceLock::new(),
        };
        let result = self
            .run_inner(
                session,
                &recorder,
                turn_id,
                None,
                &cancellation,
                None,
                inherit.then_some(brief),
                TurnInputKind::SuperAgentRun,
                None,
            )
            .await;
        let (content, pending) = match result {
            Ok((outgoing, pending)) => (outgoing.content, pending),
            Err(_) if work.blocked() => (Vec::new(), None),
            Err(error) => return Err(error),
        };
        let output = work.validate(&content).await?;
        let mut write: Option<BoxFuture<'static, ()>> = None;
        if let Some(output) = &output {
            let text = match &output.body {
                Some(body) => body.clone(),
                None => serde_json::to_string(&output.report.outcome)?,
            };
            let answer = vec![ContentBlock::Text(text)];
            work.check().await?;
            self.context_manager
                .append(&ChatMessage::assistant(answer.clone()))
                .await?;
            if let Some(pending) = pending
                && output.body.is_some()
                && let Some(memory) = self.memory.clone()
            {
                let scope = MemoryScope {
                    user_id: session.user.id.clone(),
                    session_id: session.id.clone(),
                    turn_id,
                    agent_id: session.state.agent_id_or_builtin(),
                };
                write = Some(Box::pin(Self::turn_complete_write(
                    memory,
                    scope,
                    recorder,
                    pending.user_input,
                    answer,
                )));
            }
        }
        Ok((
            TurnOutput::Structured {
                value: serde_json::to_value(output)?,
            },
            write,
        ))
    }
}
