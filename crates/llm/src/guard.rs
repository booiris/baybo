//! Pre-call guard wrapper for [`LlmCompletion`].
//!
//! [`BillableLlm`] runs an injected closure before each
//! `chat` / `chat_stream` call and short-circuits with
//! [`LlmError::GuardRejected`] if the closure says no. The closure
//! captures whatever caller-side state it needs (cost budgets, rate
//! limits, kill switches) so this crate never grows knowledge of
//! sessions, turns, or spans.
//!
//! Wrap the raw client once at startup and hand the resulting
//! `Arc<BillableLlm>` to every consumer (the agent loop *and* any
//! in-process summarizer / retriever / probe). The handle is sealed
//! — `BillableLlm` deliberately does *not* implement `LlmCompletion`,
//! so `Arc<BillableLlm>` cannot be unsizing-coerced back to
//! `Arc<dyn LlmCompletion>`. The only public way to mint one is
//! [`BillableLlm::new`], which requires a guard. Production
//! constructors (`AgentLoop`, `ToolRegistry`, etc.) take
//! `Arc<BillableLlm>` directly so the type alone refuses a raw client.

use std::sync::Arc;

use baybo_model::MicroUsd;
use futures::future::BoxFuture;

use crate::billed::{Attribution, BoundBilledLlm, CostHooks, LlmCostRecorder};
use crate::{ChatRequest, LlmCompletion, LlmError, LlmResponse, LlmStream, ModelInfo, TokenUsage};

/// Closure invoked before every guarded LLM call. Returns `Err` to
/// reject the call before the provider is contacted.
pub type LlmCallGuard = Arc<dyn Fn() -> Result<(), LlmError> + Send + Sync>;

pub enum CallReservation {
    Reserved,
    WaitForPolicy,
}

/// Wait without spending a call. Only reserve one after the global cost gate passes.
#[derive(Clone)]
pub struct AttemptGuard {
    pub wait: Arc<dyn Fn() -> BoxFuture<'static, Result<(), LlmError>> + Send + Sync>,
    pub reserve: Arc<dyn Fn() -> Result<CallReservation, LlmError> + Send + Sync>,
}

tokio::task_local! {
    static ATTEMPT_GUARD: AttemptGuard;
}

/// Apply an additional shared call budget to all billed clients in this
/// execution, including fallback, compression and tool-side calls.
pub async fn with_call_guard<F: Future>(guard: AttemptGuard, future: F) -> F::Output {
    ATTEMPT_GUARD.scope(guard, future).await
}

/// Sealed LLM client handle. Holding one is type-level proof that an
/// [`LlmCallGuard`] runs before every call and a cost recorder runs
/// after it. The handle itself is attribution-free and shared across all
/// sessions; [`BillableLlm::bind`] pins an [`Attribution`] to produce a
/// [`BoundBilledLlm`], which is the path that actually reaches a
/// provider with recording attached.
pub struct BillableLlm {
    inner: Arc<dyn LlmCompletion>,
    guard: LlmCallGuard,
    attempt: Option<AttemptGuard>,
    recorder: LlmCostRecorder,
}

impl BillableLlm {
    /// Wrap `inner` with `guard` and return the sealed handle.
    /// Returns `Arc<Self>` directly because every realistic consumer
    /// wants cheap clones, and constructing the `Arc` here keeps the
    /// caller from accidentally building a non-shared `BillableLlm`
    /// they then can't fan out.
    pub fn new(inner: Arc<dyn LlmCompletion>, billing: CostHooks) -> Arc<Self> {
        Arc::new(Self {
            inner,
            guard: billing.guard,
            attempt: None,
            recorder: billing.record,
        })
    }

    /// Test-only construction with pass-through billing (admit every
    /// call, record nothing). Use sparingly — every call site is a place
    /// where the gate intentionally doesn't fire (CLI probes, gateway
    /// fixtures, unit tests). Gated behind `cfg(any(test,
    /// feature = "test-support"))` so a release build can never reach it
    /// accidentally.
    #[cfg(any(test, feature = "test-support"))]
    pub fn passthrough(inner: Arc<dyn LlmCompletion>) -> Arc<Self> {
        Self::new(inner, CostHooks::passthrough())
    }

    /// Pin an [`Attribution`] to this client, yielding the
    /// [`BoundBilledLlm`] that performs gate → call → record. Cheap
    /// (an `Arc` clone); bind once per context (per turn, per tool call,
    /// or once at startup for a system component).
    pub fn bind(self: &Arc<Self>, attribution: Attribution) -> BoundBilledLlm {
        // A tool may move its bound client into a new Tokio task. Keep the
        // attempt ceiling on that client even after it leaves this scope.
        let client = match ATTEMPT_GUARD.try_with(Clone::clone) {
            Ok(attempt) => Arc::new(Self {
                inner: self.inner.clone(),
                guard: self.guard.clone(),
                attempt: Some(attempt),
                recorder: self.recorder.clone(),
            }),
            Err(_) => Arc::clone(self),
        };
        BoundBilledLlm::new(client, attribution)
    }

    /// Run the injected cost recorder. `pub(crate)` so only
    /// [`BoundBilledLlm`] can invoke it — recording is never a
    /// caller-visible step, it rides on the bound call.
    pub(crate) fn record(
        &self,
        attribution: &Attribution,
        model_id: &str,
        reasoning_effort: Option<&str>,
        usage: &TokenUsage,
    ) -> MicroUsd {
        (self.recorder)(attribution, model_id, reasoning_effort, usage)
    }

    async fn admit(&self) -> Result<(), LlmError> {
        let Some(guard) = &self.attempt else {
            return (self.guard)();
        };
        loop {
            (guard.wait)().await?;
            (self.guard)()?;
            match (guard.reserve)()? {
                CallReservation::Reserved => return Ok(()),
                CallReservation::WaitForPolicy => tokio::task::yield_now().await,
            }
        }
    }

    /// `pub(crate)` on purpose: the only way to reach a provider from
    /// outside this crate is [`BillableLlm::bind`] → [`BoundBilledLlm`],
    /// which runs the recorder after the call. Exposing a bare `chat`
    /// again would reopen the unbilled-spend hole this design closes.
    pub(crate) async fn chat(&self, request: &ChatRequest) -> crate::Result<LlmResponse> {
        self.admit().await?;
        self.inner.chat(request).await
    }

    pub(crate) async fn chat_stream(&self, request: &ChatRequest) -> crate::Result<LlmStream> {
        self.admit().await?;
        self.inner.chat_stream(request).await
    }

    pub fn model_info(&self) -> &ModelInfo {
        self.inner.model_info()
    }

    /// The effort the wrapped client will actually apply, given a
    /// per-request override. Describes the outgoing request, so it resolves
    /// before the call and lands on both the cost row and the `LlmCall`
    /// span's begin payload.
    pub fn effective_effort(&self, requested: Option<&str>) -> Option<String> {
        self.inner.effective_effort(requested)
    }

    /// Whether the wrapped client would hand `block` to the model as a
    /// picture — see [`crate::LlmClient::delivers_image_block`].
    pub fn delivers_image_block(&self, block: &baybo_model::ContentBlock) -> bool {
        self.inner.delivers_image_block(block)
    }

    /// Whether the wrapped client sends audio or its text stub — see
    /// [`crate::LlmClient::audio_delivery`].
    pub fn audio_delivery(&self) -> crate::AudioDelivery {
        self.inner.audio_delivery()
    }

    /// Issue a minimal chat request to verify provider connectivity
    /// and auth. Mirrors the previous `LlmClient::probe()` so the
    /// `baybo llm probe` / `baybo doctor` paths still have a cheap
    /// one-token check, but routed through the gate so the same
    /// budget / kill-switch policies apply.
    pub async fn probe(&self) -> crate::Result<crate::ProbeReport> {
        let req = ChatRequest {
            messages: vec![baybo_model::ChatMessage::agent_context(vec![
                baybo_model::ContentBlock::Text("ping".to_string()),
            ])],
            temperature: Some(0.0),
            tools: vec![],
            reasoning_effort: None,
            // Keep probes out of live session cache buckets.
            prompt_cache_key: Some(crate::PROBE_PROMPT_CACHE_KEY.to_string()),
            ..Default::default()
        };
        let start = std::time::Instant::now();
        let response = self.chat(&req).await?;
        let info = self.inner.model_info();
        Ok(crate::ProbeReport {
            provider: info.provider.clone(),
            model: info.id.clone(),
            latency_ms: start.elapsed().as_millis() as u64,
            tokens: response.usage,
            thinking_chars: response.thinking.as_ref().map(|s| s.chars().count()),
            thinking_preview: response
                .thinking
                .as_ref()
                .map(|s| s.lines().next().unwrap_or("").chars().take(120).collect()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ModelPricing, TokenUsage};
    use async_trait::async_trait;
    use parking_lot::Mutex;
    use tokio::sync::Notify;

    fn make_info() -> ModelInfo {
        ModelInfo {
            id: "test-model".into(),
            provider: "test-provider".into(),
            context_window: 100_000,
            supports_tools: false,
            supports_vision: false,
            pricing: ModelPricing::default(),
        }
    }

    fn make_response() -> LlmResponse {
        LlmResponse {
            content: "ok".into(),
            content_blocks: vec![],
            tool_calls: vec![],
            usage: TokenUsage::default(),
            thinking: None,
        }
    }

    /// Counting fake: records how many times each method was invoked
    /// so tests can assert the inner client wasn't called when the
    /// guard rejected.
    struct CountingLlm {
        info: ModelInfo,
        chats: Mutex<u32>,
    }

    impl CountingLlm {
        fn new() -> Self {
            Self {
                info: make_info(),
                chats: Mutex::new(0),
            }
        }
        fn chat_count(&self) -> u32 {
            *self.chats.lock()
        }
    }

    #[async_trait]
    impl LlmCompletion for CountingLlm {
        async fn chat(&self, _: &ChatRequest) -> crate::Result<LlmResponse> {
            *self.chats.lock() += 1;
            Ok(make_response())
        }
        async fn chat_stream(&self, _: &ChatRequest) -> crate::Result<LlmStream> {
            *self.chats.lock() += 1;
            Ok(LlmStream::from_events(vec![]))
        }
        fn model_info(&self) -> &ModelInfo {
            &self.info
        }
        fn effective_effort(&self, _requested: Option<&str>) -> Option<String> {
            None
        }
    }

    fn empty_request() -> ChatRequest {
        ChatRequest {
            messages: vec![],
            temperature: None,
            tools: vec![],
            reasoning_effort: None,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn bound_attempt_waits_for_readiness_and_checks_cost_before_reserving() {
        let inner = Arc::new(CountingLlm::new());
        let gate = Arc::new(Notify::new());
        let ready = gate.clone();
        let attempt = AttemptGuard {
            wait: Arc::new(move || {
                let ready = ready.clone();
                Box::pin(async move {
                    ready.notified().await;
                    Ok(())
                })
            }),
            reserve: Arc::new(|| panic!("rejected cost cannot consume an attempt call")),
        };
        let cost: LlmCallGuard = Arc::new(|| Err(LlmError::GuardRejected("cost".into())));
        let client = BillableLlm::new(inner.clone(), CostHooks::unrecorded(cost));
        let bound =
            with_call_guard(attempt, async { client.bind(Attribution::system("test")) }).await;
        let request = empty_request();
        let call = bound.chat(&request);
        tokio::pin!(call);
        assert!(futures::poll!(&mut call).is_pending());
        gate.notify_one();
        assert!(matches!(call.await, Err(LlmError::GuardRejected(_))));
        assert_eq!(inner.chat_count(), 0);
    }

    #[tokio::test]
    async fn guard_pass_delegates_to_inner() {
        let inner = Arc::new(CountingLlm::new());
        let guard: LlmCallGuard = Arc::new(|| Ok(()));
        let guarded = BillableLlm::new(inner.clone(), CostHooks::unrecorded(guard));

        guarded.chat(&empty_request()).await.unwrap();
        assert_eq!(inner.chat_count(), 1);
    }

    #[tokio::test]
    async fn guard_reject_short_circuits_chat() {
        let inner = Arc::new(CountingLlm::new());
        let guard: LlmCallGuard = Arc::new(|| Err(LlmError::GuardRejected("over budget".into())));
        let guarded = BillableLlm::new(inner.clone(), CostHooks::unrecorded(guard));

        let err = guarded.chat(&empty_request()).await.unwrap_err();
        assert!(matches!(err, LlmError::GuardRejected(ref m) if m == "over budget"));
        assert_eq!(inner.chat_count(), 0, "inner client must not be called");
    }

    #[tokio::test]
    async fn guard_reject_short_circuits_chat_stream() {
        let inner = Arc::new(CountingLlm::new());
        let guard: LlmCallGuard = Arc::new(|| Err(LlmError::GuardRejected("over budget".into())));
        let guarded = BillableLlm::new(inner.clone(), CostHooks::unrecorded(guard));

        match guarded.chat_stream(&empty_request()).await {
            Err(LlmError::GuardRejected(m)) => assert_eq!(m, "over budget"),
            Err(other) => panic!("unexpected error variant: {other:?}"),
            Ok(_) => panic!("expected guard rejection, got Ok"),
        }
        assert_eq!(inner.chat_count(), 0);
    }

    #[tokio::test]
    async fn model_info_passes_through() {
        let inner = Arc::new(CountingLlm::new());
        let guard: LlmCallGuard = Arc::new(|| Ok(()));
        let guarded = BillableLlm::new(inner.clone(), CostHooks::unrecorded(guard));

        assert_eq!(guarded.model_info().id, "test-model");
        assert_eq!(inner.chat_count(), 0);
    }
}
