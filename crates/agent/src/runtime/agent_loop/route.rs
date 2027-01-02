use super::*;
use baybo_super_agent::intake::route;
use futures::future::BoxFuture;
use std::time::Duration;

const ROUTE_TIMEOUT: Duration = Duration::from_secs(12);

pub(crate) struct RouteRequest {
    pub context: route::Context,
    pub attempt: u8,
    pub shutdown: CancellationToken,
}

struct RouteCall {
    client: Arc<BillableLlm>,
    security: Arc<SecurityGateway>,
    session_id: baybo_model::SessionId,
    user_id: String,
    request: ChatRequest,
    route: RouteRequest,
    cancel: CancellationToken,
}

impl AgentLoop {
    pub(crate) fn owner_route(
        &mut self,
        session: &Session,
        turns: Arc<TurnLifecycle>,
        recorder: Arc<SpanRecorder>,
        cancel: CancellationToken,
        route: RouteRequest,
    ) -> BoxFuture<'static, anyhow::Result<Option<TurnSpec>>> {
        self.refresh_active_llm();
        let bound = self.context_manager.session_id() == &session.id;
        let mut call = RouteCall {
            client: self.llm_client.clone(),
            security: self.security_gateway.clone(),
            session_id: session.id.clone(),
            user_id: session.user.id.clone(),
            request: ChatRequest {
                reasoning_effort: self.initial_effort.clone(),
                ..Default::default()
            },
            route,
            cancel,
        };
        Box::pin(async move {
            anyhow::ensure!(bound, "route context mismatch");
            let (input, payload) = call.route.context.request(call.route.attempt)?;
            let id = route::turn_id(input.echo.source.id, input.attempt);
            let spec = TurnSpec {
                session_id: call.session_id.clone(),
                origin: baybo_model::TriggerKind::SuperAgentSession,
                parent_turn_id: None,
                input: TurnInput::SuperAgentRoute(input.clone()),
            };
            call.request.messages = vec![
                ChatMessage::system(vec![ContentBlock::Text(route::INSTRUCTIONS.into())]),
                ChatMessage::user(vec![ContentBlock::Text(payload)]),
            ];
            let mut admitted = false;
            let run =
                scope::with_turn_id(&turns, id, call.cancel.clone(), spec.clone(), |turn_id| {
                    admitted = true;
                    async move { Ok((call.run(&recorder, turn_id, &input).await?, ())) }
                })
                .await;
            // Only the insert winner can attest to local exit after a failed terminal write.
            match run {
                Err(_) if admitted => Ok(Some(spec)),
                other => other.map(|_| None),
            }
        })
    }
}

impl RouteCall {
    async fn run(
        &self,
        recorder: &SpanRecorder,
        turn_id: TurnId,
        input: &baybo_turn::SuperAgentRouteInput,
    ) -> anyhow::Result<TurnOutput> {
        let model = self.client.model_info();
        let begin = LlmCallBegin {
            model_id: model.id.clone(),
            provider: model.provider.clone(),
            reasoning_effort: self
                .client
                .effective_effort(self.request.reasoning_effort.as_deref()),
            input_messages: baybo_trace::LlmCallInputs::Inline(vec![]),
            temperature: None,
            tools: None,
        };
        let cancellation = Some((&self.cancel, baybo_turn::CancelReason::ParentCancelled));
        scope::with_step(
            recorder,
            turn_id,
            StepKind::LlmIteration,
            cancellation,
            |step| async move {
                let output = scope::with_llm_span(
                    recorder,
                    &step,
                    turn_id,
                    begin,
                    cancellation,
                    |span| async move {
                        let llm = self.client.bind(Attribution {
                            user_id: self.user_id.clone(),
                            session_id: self.session_id.clone(),
                            turn_id,
                            span_id: span.span_id,
                            reason: baybo_llm::CallReason::Chat,
                        });
                        let mut usage = LlmCallResult::default();
                        let result = bounded(
                            &self.cancel,
                            &self.route.shutdown,
                            self.call(llm, &mut usage, input),
                        )
                        .await;
                        (usage, result)
                    },
                )
                .await?;
                Ok((LifecycleOutcome::Ok, output))
            },
        )
        .await
    }

    async fn call(
        &self,
        llm: BoundBilledLlm,
        usage: &mut LlmCallResult,
        input: &baybo_turn::SuperAgentRouteInput,
    ) -> anyhow::Result<TurnOutput> {
        let mut response = llm
            .chat(&self.request)
            .await
            .map_err(|_| anyhow::anyhow!("route model unavailable"))?
            .response;
        usage.input_tokens = response.usage.input_tokens;
        usage.output_tokens = response.usage.output_tokens;
        usage.cached_input_tokens = response.usage.cached_input_tokens;
        usage.cache_creation_input_tokens = response.usage.cache_creation_input_tokens;
        anyhow::ensure!(response.tool_calls.is_empty(), "route cannot call tools");
        self.security
            .sanitize_llm_response(&mut response)
            .await
            .map_err(|_| anyhow::anyhow!("route response rejected"))?;
        let mut plan = self.route.context.propose(&response.content);
        if let Some(text) = plan.reply_mut() {
            *text = self
                .security
                .sanitize_answer_text(text)
                .await
                .map_err(|_| anyhow::anyhow!("route response rejected"))?;
        }
        Ok(plan.output(input)?)
    }
}

async fn bounded<T>(
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
    call: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => anyhow::bail!("route cancelled"),
        _ = shutdown.cancelled() => {
            cancel.cancel();
            anyhow::bail!("route interrupted")
        },
        result = tokio::time::timeout(ROUTE_TIMEOUT, call) => {
            result.map_err(|_| anyhow::anyhow!("route timed out"))?
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::pending;

    #[tokio::test(start_paused = true)]
    async fn model_deadline_fails_the_attempt_and_shutdown_cancels_it() {
        let cancel = CancellationToken::new();
        let shutdown = CancellationToken::new();
        let start = tokio::time::Instant::now();
        assert!(bounded::<()>(&cancel, &shutdown, pending()).await.is_err());
        assert_eq!(start.elapsed(), ROUTE_TIMEOUT);
        assert!(!cancel.is_cancelled());
        shutdown.cancel();
        assert!(bounded::<()>(&cancel, &shutdown, pending()).await.is_err());
        assert!(cancel.is_cancelled());
        assert_eq!(start.elapsed(), ROUTE_TIMEOUT);
    }
}
