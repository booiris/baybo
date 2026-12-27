//! External-agent backend for subagents — see
//! `docs/external-agents.md` for the full design.
//!
//! One-shot request-response shape: each `run()` invocation drives the
//! agent through a single task and returns a stream of events
//! terminating in `FinalContent` (+ optionally `Usage` /
//! `ResumeKey`). The spawn router calls `run()` once per
//! `spawn_subagent` with `backend: external`, pipes events to the
//! parent, and stores any emitted `resume_key` on the child
//! `Session.state.subagent_backend.External.resume_key`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use baybo_llm::TokenUsage;
use baybo_model::{ChatMessage, ContentBlock, ExternalAgentKind, TOOL_RESULT_ERROR_PREFIX};
use futures::Stream;
use tokio_util::sync::CancellationToken;

pub mod claude_cli;
pub mod codex_cli;
mod probe;

pub type Result<T> = std::result::Result<T, ExternalAgentError>;

#[derive(Debug, thiserror::Error)]
pub enum ExternalAgentError {
    /// Binary not found in PATH and no explicit path configured.
    /// Split from `Config` so the CLI / status command can label
    /// "not installed" distinctly from other operator-action
    /// failures (login, broken binary, …).
    #[error("external agent: {0}")]
    NotInstalled(String),
    /// Operator must act (binary present but broken, not logged in,
    /// malformed config).
    #[error("external agent: {0}")]
    Config(String),
    /// Recoverable failure (rate limit, transient I/O).
    #[error("external agent: {0}")]
    Transient(String),
}

/// Idle (inactivity) safety timeout for an external (claude/codex)
/// subagent subprocess. Baybo subagents are bounded by `max_iterations`,
/// but an external CLI is an opaque subprocess that can wedge — so it is
/// killed only after producing NO output for this long. The timer resets
/// on every line the subprocess emits, so a long-but-active run is never
/// cut off; only a silent/hung one is. Hardcoded (not LLM-settable).
pub const EXTERNAL_SUBAGENT_TIMEOUT: Duration = Duration::from_secs(8 * 60 * 60);

#[derive(Debug, Clone)]
pub struct ExternalAgentRequest {
    pub task: String,
    pub options: baybo_model::spawn_protocol::SubagentModelOptions,
    /// Working directory for the agent's filesystem activity. Caller
    /// guarantees it exists and is writable. Each spawn gets its own
    /// dir under `<workspace_root>/work/<kind>/<dir>/`.
    pub workspace_dir: PathBuf,
    /// Opaque continuation pointer from a prior call's
    /// `ResumeKey` event. `None` on first spawn.
    pub resume_key: Option<String>,
    pub cancel: CancellationToken,
    pub timeout: Duration,
}

impl ExternalAgentRequest {
    fn apply_model_args(&self, cmd: &mut tokio::process::Command, default_model: Option<&str>) {
        if let Some(model) = self.options.model.as_deref().or(default_model) {
            cmd.arg("--model").arg(model);
        }
        if let Some(effort) = &self.options.reasoning_effort {
            cmd.arg("--effort").arg(effort);
        }
    }
}

#[derive(Debug, Clone)]
pub enum ExternalAgentEvent {
    /// Incremental assistant text. The spawn router can forward these
    /// to the parent as `AgentEvent::AnswerDelta` for live progress.
    TextDelta(String),
    /// Resume-key the parent's next spawn can pass back via
    /// `ExternalAgentRequest.resume_key`. The spawn router stores
    /// it on `Session.state.subagent_backend.External.resume_key`.
    ResumeKey(String),
    /// Token usage for cost-records / observability. Subscription-
    /// billed agents (claude code Max, codex on ChatGPT Plus) report
    /// it on the final result event.
    Usage(TokenUsage),
    /// A complete intermediate turn emitted by the external agent —
    /// the spawn router appends each one to `session_messages` so
    /// the child session's transcript mirrors the agent's own log
    /// (assistant thinking / tool_use, tool results, …). External
    /// agents bypass baybo's sandbox + approval gate, so these
    /// records describe what the external agent did, not what baybo
    /// authorised.
    ///
    /// Text and tool-result blocks are capped at `MAX_TOOL_OUTPUT_BYTES` before
    /// they are persisted (`cap_external_agent_blocks` in the spawner) — this
    /// leg does not pass through the agent loop's `cap_tool_output`, and a
    /// session row, once written, is never rewritten or deleted.
    Intermediate(ChatMessage),
    /// Terminal event — the agent has finished. Emitted exactly once,
    /// as the last item before the stream closes. The same content
    /// has already been delivered through `Intermediate` events; this
    /// duplicates it on the result channel only.
    FinalContent(Vec<ContentBlock>),
}

pub type ExternalAgentStream = Pin<Box<dyn Stream<Item = Result<ExternalAgentEvent>> + Send>>;

/// Stamp a failed external tool result with the same prefix the in-process
/// loop uses, so one reader recognises failures from every producer.
///
/// The external legs cannot carry the outcome any other way: `ContentBlock::
/// ToolResult` has no error flag, and `ToolResultMeta` is reserved for
/// baybo-audited calls (read/write fingerprints, approval decisions) that an
/// opaque CLI never produces. Rows are never rewritten, so an unmarked
/// failure is permanently indistinguishable from success.
pub(crate) fn mark_tool_error(content: String, is_error: bool) -> String {
    if !is_error {
        return content;
    }
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return format!("{TOOL_RESULT_ERROR_PREFIX} (no output)");
    }
    if trimmed.starts_with(TOOL_RESULT_ERROR_PREFIX) {
        return content;
    }
    format!("{TOOL_RESULT_ERROR_PREFIX} {content}")
}

#[async_trait]
pub trait ExternalAgent: Send + Sync {
    fn kind(&self) -> ExternalAgentKind;

    async fn run(&self, request: ExternalAgentRequest) -> Result<ExternalAgentStream>;
}

#[derive(Default)]
pub struct ExternalAgentRegistry {
    agents: HashMap<ExternalAgentKind, Arc<dyn ExternalAgent>>,
}

impl ExternalAgentRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, agent: Arc<dyn ExternalAgent>) {
        self.agents.insert(agent.kind(), agent);
    }

    pub fn get(&self, kind: ExternalAgentKind) -> Option<Arc<dyn ExternalAgent>> {
        self.agents.get(&kind).cloned()
    }

    pub fn registered(&self) -> Vec<ExternalAgentKind> {
        self.agents.keys().copied().collect()
    }
}

/// Probe + register every entry marked `enabled = true` — which is
/// every kind by default, so in practice this registers whichever of
/// `claude` / `codex` is actually installed on the host. Disabled
/// kinds are skipped silently; a missing binary logs `debug!` and a
/// present-but-broken one logs `warn!`, neither blocking boot.
/// Adding a new `ExternalAgentKind` only requires extending the inner
/// match here — boot paths just pass through their per-kind config
/// (see `baybo_config::ExternalAgentsConfig::boot_entries`).
///
/// Tuple form `(kind, enabled, binary_path)` is the lingua franca
/// between this crate and `baybo-config` since the two don't depend on
/// each other.
pub async fn build_registry<'a, I>(
    process_manager: Arc<baybo_process::ProcessManager>,
    entries: I,
    proxy: Option<baybo_security::http::ProxySettings>,
) -> ExternalAgentRegistry
where
    I: IntoIterator<Item = (ExternalAgentKind, bool, Option<&'a str>)>,
{
    let mut registry = ExternalAgentRegistry::new();
    for (kind, enabled, binary_path) in entries {
        if !enabled {
            tracing::debug!(
                kind = kind.as_str(),
                "external agent disabled in config; not probing",
            );
            continue;
        }
        let result: Result<Arc<dyn ExternalAgent>> = match kind {
            ExternalAgentKind::Claude => claude_cli::ClaudeCliAgent::probe_and_build(
                Arc::clone(&process_manager),
                binary_path,
                proxy.clone(),
            )
            .await
            .map(|a| a as Arc<dyn ExternalAgent>),
            ExternalAgentKind::Codex => codex_cli::CodexCliAgent::probe_and_build(
                Arc::clone(&process_manager),
                binary_path,
                proxy.clone(),
            )
            .await
            .map(|a| a as Arc<dyn ExternalAgent>),
        };
        match result {
            Ok(agent) => {
                tracing::debug!(kind = kind.as_str(), "external agent registered");
                registry.register(agent);
            }
            // Enabled-by-default means every boot probes every kind, so
            // a bare "this host doesn't have that CLI" is the ordinary
            // case on most machines, not a misconfiguration to shout
            // about. A configured `binary_path` that has gone stale is
            // the opposite — the operator pointed at something and it
            // moved — and shares the same error variant, so it keeps
            // the warning.
            Err(ExternalAgentError::NotInstalled(reason)) if binary_path.is_none() => {
                tracing::debug!(
                    kind = kind.as_str(),
                    reason = %reason,
                    "external agent binary not found on PATH; not registered",
                );
            }
            Err(e) => {
                tracing::warn!(
                    kind = kind.as_str(),
                    error = %e,
                    "external agent enabled but probe failed; spawn_subagent(backend: <kind>) calls for this kind will fail until resolved",
                );
            }
        }
    }
    registry
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;

    struct StaticAgent {
        kind: ExternalAgentKind,
    }

    #[async_trait]
    impl ExternalAgent for StaticAgent {
        fn kind(&self) -> ExternalAgentKind {
            self.kind
        }
        async fn run(&self, _request: ExternalAgentRequest) -> Result<ExternalAgentStream> {
            Ok(Box::pin(stream::iter(vec![Ok(
                ExternalAgentEvent::FinalContent(vec![ContentBlock::Text("ok".into())]),
            )])))
        }
    }

    #[test]
    fn mark_tool_error_marks_only_failures_and_never_twice() {
        assert_eq!(mark_tool_error("ok".into(), false), "ok");
        assert_eq!(mark_tool_error("boom".into(), true), "Error: boom");
        // A CLI whose own output already leads with the prefix must not end up
        // with `Error: Error: …`.
        assert_eq!(
            mark_tool_error("Error: boom".into(), true),
            "Error: boom",
            "already-marked content must not be double-prefixed"
        );
        // An empty failure is the case that most needs a marker: without one
        // the row is blank and reads as a silent success.
        assert_eq!(mark_tool_error(String::new(), true), "Error: (no output)");
        assert_eq!(mark_tool_error("  \n ".into(), true), "Error: (no output)");
    }

    #[test]
    fn registry_register_and_lookup_round_trip() {
        let mut reg = ExternalAgentRegistry::new();
        reg.register(Arc::new(StaticAgent {
            kind: ExternalAgentKind::Claude,
        }));
        assert!(reg.get(ExternalAgentKind::Claude).is_some());
        assert_eq!(reg.registered(), vec![ExternalAgentKind::Claude]);
    }

    #[tokio::test]
    async fn registered_agent_run_emits_final_content() {
        use futures::StreamExt;
        let mut reg = ExternalAgentRegistry::new();
        reg.register(Arc::new(StaticAgent {
            kind: ExternalAgentKind::Claude,
        }));
        let agent = reg.get(ExternalAgentKind::Claude).unwrap();
        let mut stream = agent
            .run(ExternalAgentRequest {
                task: "hi".into(),
                options: Default::default(),
                workspace_dir: PathBuf::from("/tmp"),
                resume_key: None,
                cancel: CancellationToken::new(),
                timeout: Duration::from_secs(5),
            })
            .await
            .unwrap();
        let event = stream.next().await.unwrap().unwrap();
        match event {
            ExternalAgentEvent::FinalContent(blocks) => {
                assert_eq!(blocks.len(), 1);
                match &blocks[0] {
                    ContentBlock::Text(t) => assert_eq!(t, "ok"),
                    other => panic!("unexpected block: {other:?}"),
                }
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }
}
