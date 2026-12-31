use super::*;
use crate::runtime::worker::WorkClaim;

impl AgentLoop {
    pub(in crate::runtime) async fn run_worker(
        &mut self,
        session: &mut Session,
        claim: &WorkClaim<'_>,
        recorder: Arc<SpanRecorder>,
        brief: Vec<ContentBlock>,
    ) -> anyhow::Result<(TurnOutput, Option<PendingMemoryWrite>)> {
        let request = claim.request;
        let cancel = claim.execution.admit_worker(session)?;
        anyhow::ensure!(
            self.context_manager.session_id() == &request.session_id,
            "worker context mismatch"
        );
        let agent = &request.grant.agent;
        anyhow::ensure!(
            self.context_manager
                .matches_binding(&agent.workspace, &agent.profile, &agent.channel),
            "worker context binding mismatch"
        );
        self.execution = claim.execution.clone();
        let inherits_access = self.execution.inherits_agent_access();
        self.execution.check().await?;
        if !inherits_access {
            self.context_manager.restrict_to_materials();
        }
        self.restore_transcript_from_store().await;
        self.refresh_active_llm();
        self.execution.check().await?;
        self.context_manager
            .ensure_seeded_with_instructions(Some(claim.instructions()))
            .await?;
        self.context_manager
            .append(&ChatMessage::user(brief.clone()))
            .await?;
        let turn_id = request.attempt.turn_id;
        let cancellation = TurnCancellation {
            tokens: TurnTokens {
                turn: cancel,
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
                inherits_access.then_some(brief),
                TurnInputKind::SuperAgentRun,
                None,
            )
            .await;
        let (content, memory_input) = match result {
            Ok(Some(answer)) => (answer.content, answer.memory_input),
            Ok(None) => (Vec::new(), None),
            Err(_) if self.execution.blocked() => (Vec::new(), None),
            Err(error) => return Err(error),
        };
        let output = claim.validate_proposal(&content).await?;
        let mut write = None;
        if let Some(output) = &output {
            let text = match &output.body {
                Some(body) => body.clone(),
                None => serde_json::to_string(&output.report.outcome)?,
            };
            let answer = vec![ContentBlock::Text(text)];
            self.execution.check().await?;
            self.context_manager
                .append(&ChatMessage::assistant(answer.clone()))
                .await?;
            if matches!(
                output.report.outcome,
                baybo_super_agent::Outcome::Ready { .. }
            ) {
                write = self.memory_write(session, turn_id, &recorder, memory_input, &answer);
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
