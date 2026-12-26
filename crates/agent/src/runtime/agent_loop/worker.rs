use super::*;
use crate::runtime::worker::Execution;

impl AgentLoop {
    pub(crate) async fn run_worker(
        &mut self,
        session: &mut Session,
        work: Arc<Execution>,
        recorder: Arc<SpanRecorder>,
        brief: Vec<ContentBlock>,
    ) -> anyhow::Result<(TurnOutput, Option<PendingMemoryWrite>)> {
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
        self.execution = ExecutionContext::claimed(work.clone());
        let inherit = self.execution.shared_context();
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
            Ok(Some(answer)) => (answer.content, answer.memory_input),
            Ok(None) => (Vec::new(), None),
            Err(_) if work.blocked() => (Vec::new(), None),
            Err(error) => return Err(error),
        };
        let output = work.validate(&content).await?;
        let mut write = None;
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
            if output.body.is_some() {
                write = self.memory_write(session, turn_id, &recorder, pending, &answer);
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
