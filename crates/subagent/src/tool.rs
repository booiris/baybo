//! `spawn_subagent` builtin — typed-subagent dispatch.
//!
//! Blocking tool that:
//!
//! 1. Resolves `subagent_type` against
//!    [`crate::SubagentRegistry`].
//! 2. Packs the resolved profile name (`subagent_type`) and the parent's
//!    `prompt` brief into a [`SubagentSpawnRequest`]; the child's
//!    `ContextManager` resolves the name back to a system prompt.
//! 3. Hands the [`SubagentSpawnRequest`] to the actor-backed
//!    [`crate::SubagentSpawner`] (impl in `baybo-agent`) via a late-set
//!    slot, and returns the [`SubagentResult`] it produces — the child's
//!    terminal for a foreground spawn, or the dispatch ack for a
//!    background one.
//!
//! Registered by the runtime wiring code (not
//! [`baybo_tools::builtin::default_tools`]) because it needs the
//! runtime-owned spawner slot AND the live `SubagentRegistry` so its
//! description can enumerate available types every LLM turn.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use baybo_llm::effort::{EffortWire, ReasoningEffort};
use baybo_model::spawn_protocol::SubagentModelOptions;
use baybo_model::{
    BAYBO_BACKEND_TAG, ExternalAgentKind, LlmEntryName, PendingBackgroundResult,
    SPAWN_SUBAGENT_TOOL_NAME, SessionId, SubagentBackend, SubagentBackendKind, SubagentExitStatus,
    SubagentParentContext, SubagentResult, SubagentSpawnRequest, TrustLevel,
};
use baybo_session::SessionManager;
use baybo_tools::background::{BackgroundRequest, Job, Ran};
use baybo_tools::{Tool, ToolConcurrency, ToolContext, ToolError, ToolManifest, ToolOutput};
use futures::FutureExt;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    SpawnedSubagent, SubagentDispatchLimiter, SubagentRegistry, SubagentRun, SubagentSpawner,
};

/// Late-set handle to the actor-backed spawner. The tool is built while
/// the tool registry is assembled (before the supervisor + actor spawner
/// exist), so the runtime injects an empty slot here and fills it once the
/// spawner is constructed. Mirrors how the background-turn manager receives
/// its supervisor.
pub type SubagentSpawnerSlot = Arc<OnceLock<Arc<dyn SubagentSpawner>>>;

/// Default recursion cap. A typed subagent that itself dispatches a
/// subagent is fine (`parent → child → grandchild`), but past depth 3
/// the model is usually fan-out for its own sake. Override via the
/// constructor for deployments that need a different ceiling.
pub const DEFAULT_MAX_SUBAGENT_DEPTH: u32 = 3;

/// Default cap on concurrent subagents under a single root session.
/// Distinct from [`DEFAULT_MAX_SUBAGENT_DEPTH`]: depth bounds the
/// lineage chain, fan-out bounds breadth. Eight covers "dispatch a
/// few specialists in parallel" without letting a confused model
/// spin up a hundred siblings.
pub const DEFAULT_MAX_SUBAGENTS_PER_ROOT: u32 = 8;

/// Cycle-protection cap on the lineage walk. A corrupt chain (e.g.
/// from a buggy migration) shouldn't be allowed to spin the executor
/// forever. Pegged well above any realistic depth.
const MAX_LINEAGE_WALK_HOPS: u32 = 128;

const STATIC_DESCRIPTION: &str = r#"Spawn a child subagent — a fresh, independent agent session — for a focused, decomposable sub-task. The call blocks until its final message, which is all you get back; intermediate tool output is not surfaced.

Pick the most specific `subagent_type` from the catalogue below, falling back to `general-purpose` only when none fits. Each spawn is a fresh LLM cost stream, so use them sparingly — but when sub-tasks are independent, emit their `spawn_subagent` blocks IN ONE message so they run concurrently rather than serialising. A subagent may spawn its own, under a hard depth cap; one or two specialists per parent is the shape that pays.

Its final message reports what it INTENDED to do, not necessarily what
landed — verify a claimed change with `Read` or `git diff` before
acting on it.
"#;

/// Backstop for the parent's wait on a `spawn_subagent` call. Subagent
/// execution is no longer wall-clock-bounded — baybo subagents stop at
/// `max_iterations`, external ones at their own internal safety timeout —
/// so this exists only because the tool executor requires a `max_timeout`.
/// Pegged high enough never to fire in practice.
const TOOL_WAIT_BACKSTOP: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const USE_DEFAULT: &str = "default";

/// Raw JSON shape the LLM emits as `spawn_subagent`'s arguments.
/// `subagent_type`, `description` and `prompt` are required. Everything else is
/// optional with documented defaults.
#[derive(Debug, Clone, Deserialize)]
struct SpawnParams {
    subagent_type: String,
    /// 3-5 word task summary. Surfaced in traces for operator UI. The
    /// subagent itself does NOT see this — its brief lives in `prompt`.
    description: String,
    /// Self-contained brief the child sees as its first user message.
    prompt: String,
    /// `"baybo"` (default), `"claude"`, or `"codex"`.
    #[serde(default)]
    backend: Option<String>,
    llm: Option<String>,
    provider: Option<String>,
    #[serde(flatten)]
    options: SubagentModelOptions,
    #[serde(default)]
    resume_session_id: Option<String>,
}

/// Outcome of parameter parsing — the fully-built request, or a
/// structured error the executor surfaces as `ToolError::InvalidParams`.
#[derive(Debug)]
struct ParsedSpawn {
    request: SubagentSpawnRequest,
    /// The call's background options. The spawner never sees them: how the
    /// parent waits is `baybo_tools::background::run`'s business.
    background: BackgroundRequest,
}

/// The two subagent-admission gate inputs [`SpawnSubagentTool::lineage_gate_inputs`]
/// derives from the parent: the parent's `depth` (the depth gate compares it
/// against the nesting cap) and the `root_session_id` (the fan-out gate keys
/// on it). Only `depth` needs the lineage walk; the root is denormalized on
/// the parent row.
struct LineageGateInputs {
    depth: u32,
    root_session_id: SessionId,
}

fn nonblank(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

fn model_options(
    options: SubagentModelOptions,
    backend: SubagentBackendKind,
    resuming: bool,
) -> Result<SubagentModelOptions, String> {
    let model = nonblank(options.model.as_deref());
    let effort = nonblank(options.reasoning_effort.as_deref()).filter(|s| *s != USE_DEFAULT);
    if options.fast && backend != SubagentBackendKind::External(ExternalAgentKind::Codex) {
        return Err("fast=true requires backend='codex'".into());
    }
    if options.fast && resuming {
        return Err(
            "Codex keeps the service tier on resume. Omit fast or start a new task.".into(),
        );
    }
    if matches!(backend, SubagentBackendKind::External(_))
        && model.is_some_and(|id| id.starts_with('-') || id.contains(char::is_control))
    {
        return Err("external model id cannot start with '-' or contain control characters".into());
    }
    let reasoning_effort = effort
        .map(|value| {
            let level = ReasoningEffort::parse(value)
                .ok_or_else(|| format!("unknown reasoning_effort {value:?}"))?;
            let dialect = match backend {
                SubagentBackendKind::Baybo => return Ok(level.to_string()),
                SubagentBackendKind::External(ExternalAgentKind::Claude) => EffortWire::Anthropic,
                SubagentBackendKind::External(ExternalAgentKind::Codex) => {
                    EffortWire::ProviderNative
                }
            };
            dialect
                .level_name(level)
                .map(str::to_owned)
                .map_err(|e| e.to_string())
        })
        .transpose()?;
    Ok(SubagentModelOptions {
        model: model.map(str::to_owned),
        reasoning_effort,
        fast: options.fast,
    })
}

fn parse_spawn_request(value: &Value, registry: &SubagentRegistry) -> Result<ParsedSpawn, String> {
    let p: SpawnParams = serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;

    if p.subagent_type.trim().is_empty() {
        return Err("`subagent_type` must be a non-empty string".into());
    }
    let profile = match registry.get(&p.subagent_type) {
        Some(profile) => profile,
        None => {
            let available: Vec<String> = registry
                .all_summaries_sorted()
                .into_iter()
                .map(|s| s.name)
                .collect();
            return Err(format!(
                "unknown subagent_type '{}'; available types: {}",
                p.subagent_type,
                if available.is_empty() {
                    "<none registered>".to_string()
                } else {
                    available.join(", ")
                }
            ));
        }
    };

    if p.description.trim().is_empty() {
        return Err("`description` must be a non-empty 3-5 word task summary".into());
    }
    if p.prompt.trim().is_empty() {
        return Err("`prompt` must be a non-empty self-contained brief".into());
    }

    let backend = match p.backend.as_deref().map(str::trim) {
        None | Some("") => SubagentBackend::Baybo,
        Some(t) if t == BAYBO_BACKEND_TAG => SubagentBackend::Baybo,
        Some(other) => {
            if let Some(kind) = ExternalAgentKind::parse(other) {
                SubagentBackend::External {
                    external_kind: kind,
                }
            } else {
                return Err(format!("unknown backend {other:?}"));
            }
        }
    };
    let llm = nonblank(p.llm.as_deref()).map(LlmEntryName::from);
    let provider = nonblank(p.provider.as_deref()).map(str::to_owned);
    if (llm.is_some() || provider.is_some()) && backend != SubagentBackend::Baybo {
        return Err("llm and provider select configured entries only for backend='baybo'".into());
    }
    if llm.is_some() && provider.is_some() {
        return Err("choose either llm (entry name) or provider, not both".into());
    }
    let resume_session_id = nonblank(p.resume_session_id.as_deref()).map(SessionId::from);
    let options = model_options(p.options, backend.kind(), resume_session_id.is_some())?;

    let background = BackgroundRequest::parse(value, &SPAWN_BACKGROUND)?;

    Ok(ParsedSpawn {
        request: SubagentSpawnRequest {
            subagent_type: profile.name.clone(),
            tool_allowlist: profile.tools.clone(),
            task_summary: p.description,
            prompt: p.prompt,
            model_tier: profile.default_tier,
            llm,
            provider,
            options,
            // Filled in by the tool after the lineage walk; the
            // synthesized request leaves it `None` so test fixtures
            // can build a `SubagentSpawnRequest` without knowing the
            // dispatch limiter.
            fan_out_root: None,
            backend,
            resume_session_id,
        },
        background,
    })
}

/// Construction bundle for [`SpawnSubagentTool`]. The number of
/// required deps crossed the "two or three" threshold once the
/// fan-out cap landed; per the workspace style guide a sibling
/// config struct makes every required value show up by name at the
/// call site.
pub struct SpawnSubagentToolConfig {
    pub spawner: SubagentSpawnerSlot,
    pub registry: Arc<SubagentRegistry>,
    pub sessions: Arc<SessionManager>,
    pub dispatch_limiter: Arc<dyn SubagentDispatchLimiter>,
    pub max_depth: u32,
    pub max_subagents_per_root: u32,
}

pub struct SpawnSubagentTool {
    spawner: SubagentSpawnerSlot,
    registry: Arc<SubagentRegistry>,
    sessions: Arc<SessionManager>,
    dispatch_limiter: Arc<dyn SubagentDispatchLimiter>,
    max_depth: u32,
    max_subagents_per_root: u32,
    /// Cache of the rendered `description()` string keyed by
    /// `SubagentRegistry::version()`. The LLM sees this catalogue
    /// every turn but the registry only mutates at boot / on
    /// `reload`, so a per-turn rebuild is wasted. Holds an
    /// `Arc<String>` so reads clone a pointer, not the body.
    description_cache: parking_lot::Mutex<Option<(u64, Arc<String>)>>,
}

impl SpawnSubagentTool {
    pub fn from_config(config: SpawnSubagentToolConfig) -> Self {
        let SpawnSubagentToolConfig {
            spawner,
            registry,
            sessions,
            dispatch_limiter,
            max_depth,
            max_subagents_per_root,
        } = config;
        Self {
            spawner,
            registry,
            sessions,
            dispatch_limiter,
            max_depth,
            max_subagents_per_root,
            description_cache: parking_lot::Mutex::new(None),
        }
    }

    /// Walk the parent's lineage chain, returning the number of
    /// ancestors above it AND the root session id. `0` ⇒ parent is a
    /// root session (root_id == parent_id). A corrupt chain that
    /// exceeds [`MAX_LINEAGE_WALK_HOPS`] surfaces as
    /// `ToolError::Execution` so the LLM sees a clean failure
    /// instead of hanging the executor.
    async fn lineage_gate_inputs(
        &self,
        parent_session_id: &SessionId,
    ) -> baybo_tools::Result<LineageGateInputs> {
        let parent = self
            .sessions
            .get(parent_session_id)
            .await
            .map_err(|e| ToolError::Execution(format!("load session for depth check: {e}")))?
            .ok_or_else(|| {
                ToolError::Execution(format!(
                    "lineage walk hit unknown session '{parent_session_id}' — store inconsistency"
                ))
            })?;
        // `Session.root_session_id` is denormalized at create-time, so
        // the root can be read off the parent row without traversing
        // the chain. Depth still needs the walk.
        let root_session_id = parent.root_session_id.clone();
        let mut current_id = parent_session_id.clone();
        let mut depth: u32 = 0;
        let mut current = Some(parent);
        for _ in 0..MAX_LINEAGE_WALK_HOPS {
            let session = match current.take() {
                Some(s) => s,
                None => self
                    .sessions
                    .get(&current_id)
                    .await
                    .map_err(|e| {
                        ToolError::Execution(format!("load session for depth check: {e}"))
                    })?
                    .ok_or_else(|| {
                        ToolError::Execution(format!(
                            "lineage walk hit unknown session '{current_id}' — store inconsistency"
                        ))
                    })?,
            };
            let Some(parent_link) = session.lineage else {
                return Ok(LineageGateInputs {
                    depth,
                    root_session_id,
                });
            };
            depth = depth.saturating_add(1);
            current_id = parent_link.parent_session_id;
        }
        Err(ToolError::Execution(format!(
            "lineage walk exceeded {MAX_LINEAGE_WALK_HOPS} hops starting at '{parent_session_id}'; possible cycle"
        )))
    }

    /// Return the rendered description (static body + dynamic
    /// catalogue) for the LLM. Cached against the registry's
    /// `version()`; the rebuild only fires on `register` /
    /// `register_builtins` / `reload` / `remove`. The shared
    /// `Arc<String>` is cheap to clone for read-only consumers
    /// (`description()` clones the body once at the trait boundary,
    /// which the tool registry serialises into the per-turn `tools`
    /// payload).
    fn cached_description(&self) -> Arc<String> {
        let registry_version = self.registry.version();
        let mut cache = self.description_cache.lock();
        if let Some((cached_version, body)) = &*cache
            && *cached_version == registry_version
        {
            return Arc::clone(body);
        }
        let mut out = String::with_capacity(STATIC_DESCRIPTION.len() + 256);
        out.push_str(STATIC_DESCRIPTION);
        out.push_str(&self.render_type_catalogue());
        let body = Arc::new(out);
        *cache = Some((registry_version, Arc::clone(&body)));
        body
    }

    /// Render the dynamic "available types" tail appended to the
    /// static description every LLM turn. Pulled out so unit tests can
    /// assert on the exact shape without spinning up the full tool.
    fn render_type_catalogue(&self) -> String {
        let mut out = String::from("\n# Available subagent_type values\n\n");
        let summaries = self.registry.all_summaries_sorted();
        if summaries.is_empty() {
            out.push_str(
                "(none registered — `spawn_subagent` cannot be called until the workspace's `agents/` directory contains at least one profile, or `register_builtins` has run.)\n",
            );
            return out;
        }
        for s in summaries {
            out.push_str("- **");
            out.push_str(&s.name);
            out.push_str("**");
            if let Some(tier) = s.default_tier {
                out.push_str(" (default tier: ");
                out.push_str(tier.as_str());
                out.push(')');
            }
            out.push_str(" — ");
            // Description is multi-line in literal blocks; indent
            // continuation lines so the bullet stays readable.
            let mut first = true;
            for line in catalogue_blurb(&s.description).lines() {
                if first {
                    first = false;
                } else {
                    out.push_str("\n  ");
                }
                out.push_str(line);
            }
            out.push('\n');
        }
        out
    }
}

/// Longest profile blurb the catalogue will carry. The catalogue rides every
/// call of every session and grows a bullet per file in `agents/`, so without
/// a ceiling a single verbose profile taxes the whole deployment forever. The
/// blurb only has to answer "when do I pick this one?"; the profile's full
/// contract is its own system prompt, which the child reads and the parent
/// never needs.
const MAX_CATALOGUE_BLURB_CHARS: usize = 240;

/// Ellipsis appended to a blurb cut at [`MAX_CATALOGUE_BLURB_CHARS`], so a
/// truncated line reads as truncated rather than as a sentence that trails off.
const BLURB_ELLIPSIS: &str = "…";

/// One profile's catalogue line, held to [`MAX_CATALOGUE_BLURB_CHARS`].
///
/// A description that fits is used whole. One that does not falls back to its
/// first sentence, because these lines all read "what I am. When to pick me
/// over X", and a cut that lands mid-clause takes the second half — the only
/// half that answers the question the catalogue exists to answer. A first
/// sentence that is itself too long is cut on a char boundary (descriptions
/// are author-written and routinely non-ASCII), preferring the last word break
/// in the final quarter so the cut lands between words when one is near enough.
fn catalogue_blurb(description: &str) -> std::borrow::Cow<'_, str> {
    if description.chars().count() <= MAX_CATALOGUE_BLURB_CHARS {
        return std::borrow::Cow::Borrowed(description);
    }
    // Only past the budget, and only here: the renderer indents a multi-line
    // blurb's continuation lines, and a sentence break can straddle a newline.
    let flat = description.replace('\n', " ");
    let sentence = match flat.split_once(". ") {
        Some((first, _)) => format!("{first}."),
        None => flat.to_string(),
    };
    if sentence.chars().count() <= MAX_CATALOGUE_BLURB_CHARS {
        return std::borrow::Cow::Owned(sentence);
    }
    let hard = sentence
        .char_indices()
        .nth(MAX_CATALOGUE_BLURB_CHARS)
        .map_or(sentence.len(), |(i, _)| i);
    let head = &sentence[..hard];
    let keep = head
        .rfind(char::is_whitespace)
        .filter(|i| *i * 4 >= hard * 3)
        .unwrap_or(hard);
    std::borrow::Cow::Owned(format!("{}{BLURB_ELLIPSIS}", head[..keep].trim_end()))
}

/// How to brief a subagent.
///
/// Lives on the parameter rather than in [`STATIC_DESCRIPTION`] because it is
/// only actionable once the model has decided to spawn one — as prose in the
/// always-on description it was ~170 tokens charged on every call of every
/// session, including the overwhelming majority that never dispatch anything.
const PROMPT_FIELD_DESCRIPTION: &str = r#"Self-contained brief the subagent sees as its first user message. It has NOT seen this conversation, so brief it like a teammate who just sat down: goal in a sentence or two, then the facts. Include exact paths and line numbers (`crate/foo.rs:123`) rather than making it re-find what you already located. If the task is a fix, say what to change — pushing the synthesis back onto it ("based on your findings, decide what to do") gives away the point of dispatching one. Ask for short output if you want it."#;

/// A child can be handed over before it has produced anything, so a spawn can
/// start detached — alone or as a merged cohort — as well as convert after
/// its foreground wait.
const SPAWN_BACKGROUND: baybo_tools::background::BackgroundSupport =
    baybo_tools::background::BackgroundSupport {
        start_detached: true,
    };

/// `registered` is the live profile list, so the model gets the legal names as
/// an `enum` rather than a prose pointer at the catalogue in the description.
/// An empty registry would serialize as `"enum": []`, which admits no value at
/// all, so the bare string stands in until a profile registers.
fn parameters_schema(registered: &[String]) -> Value {
    let subagent_type = if registered.is_empty() {
        json!({ "type": "string" })
    } else {
        json!({ "type": "string", "enum": registered })
    };
    let efforts = std::iter::once(USE_DEFAULT)
        .chain(ReasoningEffort::ALL.map(ReasoningEffort::as_str))
        .collect::<Vec<_>>();
    let schema = json!({
        "type": "object",
        "required": ["subagent_type", "description", "prompt"],
        "properties": {
            "subagent_type": subagent_type,
            "description": {
                "type": "string",
                "description": "Short (3-5 word) task summary. Trace/UI display only — does NOT seed the subagent's context."
            },
            "prompt": {
                "type": "string",
                "description": PROMPT_FIELD_DESCRIPTION
            },
            "llm": {
                "type": "string",
                "description": "Baybo only. Optional exact baybo.json entry name (llm[].name). Leave provider empty when set."
            },
            "provider": {
                "type": "string",
                "description": "Baybo only. Optional provider name. Use llm instead if multiple entries match."
            },
            "model": {
                "type": "string",
                "description": "Configured model ID or external CLI model alias. With Baybo, specify provider or llm if ambiguous. Leave all three empty for profile defaults."
            },
            "reasoning_effort": {
                "type": "string",
                "enum": efforts,
                "description": "Thinking level supported by the model. Use default to keep the configured level. Claude requires low or higher."
            },
            "fast": {
                "type": "boolean",
                "description": "Request Fast service on a NEW codex task only. May use more quota. Use false otherwise. Resumes keep their existing service tier."
            },
            "backend": {
                "type": "string",
                "enum": ["baybo", "claude", "codex"],
                "description": "Who runs it. 'baybo' (default) is an in-process agent with the configured LLMs, tools and skills. 'claude' and 'codex' hand the whole task to that CLI instead — one-shot, own tool loop, permissions bypassed — for heavy autonomous work. A backend whose CLI is not installed fails with a clear error."
            },
            "resume_session_id": {
                "type": "string",
                "description": "Continue a prior subagent instead of starting one: a child_session_id from a 'subagent_session_id: ...' tail on THIS parent session. Any other id is rejected. The prompt is appended to that child's context."
            }
        }
    });
    baybo_tools::background::declare_options(schema, &SPAWN_BACKGROUND)
}

#[async_trait]
impl Tool for SpawnSubagentTool {
    fn name(&self) -> &str {
        SPAWN_SUBAGENT_TOOL_NAME
    }

    fn description(&self) -> String {
        (*self.cached_description()).clone()
    }

    fn background_support(&self) -> Option<baybo_tools::background::BackgroundSupport> {
        Some(SPAWN_BACKGROUND)
    }

    fn parameters_schema(&self) -> Value {
        let registered: Vec<String> = self
            .registry
            .all_summaries_sorted()
            .into_iter()
            .map(|s| s.name)
            .collect();
        parameters_schema(&registered)
    }

    fn max_timeout(&self) -> Duration {
        TOOL_WAIT_BACKSTOP
    }

    /// Independent of the per-response tool pool: a foreground spawn
    /// blocks on its child for the child's whole lifetime, so holding a
    /// shared permit would serialize the parent's fan-out. Concurrency
    /// is bounded out-of-band by the `SubagentDispatchLimiter` (per-root
    /// fan-out cap), not the loop's permit pool.
    fn concurrency(&self) -> ToolConcurrency {
        ToolConcurrency::Independent
    }

    fn progress_label(&self, params: &Value) -> Option<String> {
        let kind = params.get("subagent_type").and_then(Value::as_str)?;
        let summary = params
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let label = if summary.is_empty() {
            kind.to_string()
        } else {
            format!("{kind}: {summary}")
        };
        baybo_tools::progress::preview_arg(&label)
    }

    async fn execute(&self, params: Value, ctx: &ToolContext) -> baybo_tools::Result<ToolOutput> {
        let ParsedSpawn {
            request,
            background,
        } = parse_spawn_request(&params, &self.registry).map_err(ToolError::InvalidParams)?;
        let run_time = baybo_tools::background::requested_run_time(&params, &background, ctx)
            .map_err(ToolError::InvalidParams)?;

        let LineageGateInputs {
            depth,
            root_session_id,
        } = self.lineage_gate_inputs(&ctx.session_id).await?;
        if depth >= self.max_depth {
            return Err(ToolError::SubagentDepthExceeded {
                current_depth: depth,
                cap: self.max_depth,
            });
        }

        // Reserve a fan-out slot under the root BEFORE shipping the
        // envelope. Failure paths below release it; on the happy
        // path the spawner releases it when the child's run ends.
        if let Err(current_count) = self
            .dispatch_limiter
            .try_reserve(&root_session_id, self.max_subagents_per_root)
        {
            return Err(ToolError::SubagentFanoutExceeded {
                current_count,
                cap: self.max_subagents_per_root,
            });
        }

        let parent = SubagentParentContext {
            session_id: ctx.session_id.clone(),
            turn_id: ctx.turn_id,
            span_id: ctx.span_id,
            cancel_token: ctx.cancellation_token.clone(),
            background_eligible: ctx.can_hand_over_background(),
        };
        let mut request = request;
        request.fan_out_root = Some(root_session_id.clone());
        let subagent_type = request.subagent_type.clone();
        let task_summary = request.task_summary.clone();
        let run = match self.spawner.get() {
            // The spawner reserves nothing and releases the fan-out slot when
            // the child's run ends (or at once when it fails to start). The
            // tool reserved above; only the not-yet-wired case below needs the
            // tool to release, since `spawn` is never reached.
            Some(spawner) => match spawner.spawn(parent, request).await {
                SpawnedSubagent::Running(run) => run,
                SpawnedSubagent::Failed(result) => return Ok(render_result(&result, ctx)),
            },
            None => {
                self.dispatch_limiter.release(&root_session_id);
                return Ok(render_result(
                    &SubagentResult::failed("subagent spawner not wired"),
                    ctx,
                ));
            }
        };

        let child_session_id = run.child_session_id.clone();
        let job = subagent_job(run, subagent_type.clone(), task_summary);
        let result = match baybo_tools::background::run(ctx, &background, run_time, job).await {
            Ran::Finished(result) => result,
            Ran::Cancelled(_) => SubagentResult {
                child_session_id,
                final_content: None,
                status: SubagentExitStatus::Cancelled,
            },
            // NOT `Timeout`: the child was working, it just ran past the wait
            // the parent was willing to hold for.
            Ran::TimedOut(_) => SubagentResult {
                child_session_id,
                final_content: None,
                status: SubagentExitStatus::ForegroundWaitElapsed,
            },
            // A dispatch notice, not a final result: the child is still
            // running, so it carries no resume tail; the delivered result
            // surfaces the id later.
            Ran::Backgrounded(backgrounded) => {
                return Ok(ToolOutput::Text(baybo_tools::background::ack(
                    &backgrounded,
                    &[
                        format!("subagent_type: {subagent_type}"),
                        format!("child_session: {child_session_id}"),
                    ],
                )));
            }
        };
        Ok(render_result(&result, ctx))
    }
}

/// A subagent's result as the parent's tool call returns it: its textual
/// report — raw media never crosses the boundary — plus the resume-id tail
/// that lets the parent continue the child.
fn render_result(result: &SubagentResult, ctx: &ToolContext) -> ToolOutput {
    ToolOutput::Text(
        result.to_tool_result_text(
            &ctx.workspace_paths
                .session_log_file(result.child_session_id.as_ref()),
        ),
    )
}

/// The child's run as a background-capable [`Job`].
fn subagent_job(
    run: SubagentRun,
    subagent_type: String,
    task_summary: String,
) -> Job<SubagentResult> {
    let handle = baybo_model::BackgroundHandle::new();
    let SubagentRun {
        child_session_id,
        cancel,
        terminal,
    } = run;
    let into_result = {
        let handle = handle.clone();
        let subagent_type = subagent_type.clone();
        let task_summary = task_summary.clone();
        Box::new(move |result: SubagentResult| {
            futures::future::ready(PendingBackgroundResult::subagent(
                handle,
                subagent_type,
                task_summary,
                result.child_session_id.clone(),
                result.result_text(),
                result.status.clone(),
            ))
            .boxed()
        }) as Box<dyn FnOnce(SubagentResult) -> _ + Send>
    };
    Job {
        handle,
        kind: subagent_type,
        summary: task_summary,
        session: Some(child_session_id),
        cancel,
        terminal,
        into_result,
    }
}

pub fn make(config: SpawnSubagentToolConfig) -> (Arc<dyn Tool>, ToolManifest) {
    let tool = SpawnSubagentTool::from_config(config);
    let manifest = ToolManifest {
        name: tool.name().to_string(),
        description: tool.description(),
        trust_level: TrustLevel::Trusted,
        parameters_schema: tool.parameters_schema(),
        capabilities: vec![],
        channels: Vec::new(),
    };
    (Arc::new(tool), manifest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SubagentRegistry, unbounded_limiter};
    use baybo_model::{
        ChannelType, Lineage, LineageKind, Session, SessionId, SubagentExitStatus, User,
    };
    use baybo_model::{ModelTier, OnTimeout};
    use baybo_session::SessionStore;
    use baybo_session::test_support::{MemorySessionFolderStore, MemorySessionStore};
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    const TEST_PARENT_SESSION: &str = "parent-sess";

    fn ctx() -> ToolContext {
        ctx_with_session(TEST_PARENT_SESSION)
    }

    fn ctx_with_session(session_id: &str) -> ToolContext {
        ToolContext {
            session_id: session_id.into(),
            user: User {
                id: "u".into(),
                name: None,
                channel: ChannelType::tui(),
            },
            timeout: Duration::from_secs(5),
            workspace_root: PathBuf::from("/tmp"),
            workspace_paths: baybo_workspace::WorkspacePaths::new("/tmp"),
            ..ToolContext::for_test()
        }
    }

    fn registry_with_builtins() -> Arc<SubagentRegistry> {
        let r = SubagentRegistry::new();
        r.register_builtins();
        Arc::new(r)
    }

    /// Build an in-memory `SessionManager` seeded with a single root
    /// session at `TEST_PARENT_SESSION`. The tests that don't care
    /// about lineage call this; the depth tests build a longer chain
    /// directly against the underlying store.
    async fn sessions_with_root() -> Arc<SessionManager> {
        let store = Arc::new(MemorySessionStore::new());
        let folder_store = Arc::new(MemorySessionFolderStore::new());
        let manager = Arc::new(SessionManager::new(store.clone(), folder_store));
        let user = User {
            id: "u".into(),
            name: None,
            channel: ChannelType::tui(),
        };
        let session = manager
            .create_session(user, ChannelType::tui())
            .await
            .unwrap();
        // Override the auto-generated id so ctx() lines up.
        let mut renamed = session;
        renamed.id = SessionId::from(TEST_PARENT_SESSION);
        renamed.root_session_id = renamed.id.clone();
        store.save(&renamed).await.unwrap();
        manager
    }

    /// Persist a child session whose lineage points at `parent_id`.
    /// Returns the child's id so callers can chain further levels.
    async fn save_child_session(
        sessions: &SessionManager,
        child_id: &str,
        parent_id: &str,
    ) -> SessionId {
        let parent = sessions
            .get(&SessionId::from(parent_id))
            .await
            .unwrap()
            .expect("parent must exist before linking child");
        let child = Session {
            id: SessionId::from(child_id),
            user: parent.user.clone(),
            channel: ChannelType::from("subagent"),
            created_at: chrono::Utc::now(),
            last_active: chrono::Utc::now(),
            state: Default::default(),
            root_session_id: parent.root_session_id.clone(),
            trigger: parent.trigger.clone(),
            lineage: Some(Lineage {
                parent_session_id: parent.id.clone(),
                parent_turn_id: baybo_model::TurnId::default(),
                parent_span_id: None,
                kind: LineageKind::Subagent,
            }),
            hidden: false,
            pinned: false,
            archived: false,
            folder_id: None,
            title: None,
        };
        sessions.store().save(&child).await.unwrap();
        SessionId::from(child_id)
    }

    /// Build an empty in-memory `SessionManager` for tests that
    /// reach `execute()` but don't care about lineage depth. Returns
    /// a manager with no sessions persisted — the depth check will
    /// fall through to "parent session unknown" unless the test
    /// pre-saves a root.
    fn empty_session_manager() -> Arc<SessionManager> {
        Arc::new(SessionManager::new(
            Arc::new(MemorySessionStore::new()),
            Arc::new(MemorySessionFolderStore::new()),
        ))
    }

    /// Convenience constructor used by every test that doesn't care
    /// about depth or fan-out — pre-seeds a root session at
    /// `TEST_PARENT_SESSION` and instantiates the tool with the
    /// defaults plus an `UnboundedDispatchLimiter` so test runs can't
    /// trip the fan-out cap.
    async fn tool_with_default(spawner: SubagentSpawnerSlot) -> SpawnSubagentTool {
        SpawnSubagentTool::from_config(SpawnSubagentToolConfig {
            spawner,
            registry: registry_with_builtins(),
            sessions: sessions_with_root().await,
            dispatch_limiter: unbounded_limiter(),
            max_depth: DEFAULT_MAX_SUBAGENT_DEPTH,
            max_subagents_per_root: DEFAULT_MAX_SUBAGENTS_PER_ROOT,
        })
    }

    /// Shared bridge for tests that DO care about a specific dispatch
    /// limiter / max_depth / max fan-out — every other knob falls
    /// back to the same defaults `tool_with_default` uses.
    async fn tool_with(
        spawner: SubagentSpawnerSlot,
        sessions: Arc<SessionManager>,
        dispatch_limiter: Arc<dyn SubagentDispatchLimiter>,
        max_depth: u32,
        max_subagents_per_root: u32,
    ) -> SpawnSubagentTool {
        SpawnSubagentTool::from_config(SpawnSubagentToolConfig {
            spawner,
            registry: registry_with_builtins(),
            sessions,
            dispatch_limiter,
            max_depth,
            max_subagents_per_root,
        })
    }

    type CapturedSpawn =
        Arc<parking_lot::Mutex<Option<(SubagentSpawnRequest, SubagentParentContext)>>>;

    /// Stand-in for the actor-backed spawner: records the (request, parent
    /// session id) it was handed and returns a run that finishes at once with
    /// a canned result.
    struct FakeSubagentSpawner {
        response: SubagentResult,
        captured: CapturedSpawn,
    }

    #[async_trait]
    impl SubagentSpawner for FakeSubagentSpawner {
        async fn spawn(
            &self,
            parent: SubagentParentContext,
            request: SubagentSpawnRequest,
        ) -> SpawnedSubagent {
            *self.captured.lock() = Some((request, parent));
            let response = self.response.clone();
            SpawnedSubagent::Running(SubagentRun {
                child_session_id: response.child_session_id.clone(),
                cancel: tokio_util::sync::CancellationToken::new(),
                terminal: futures::future::ready(response).boxed(),
            })
        }
    }

    /// A slot pre-filled with a fake spawner, plus the capture handle a test
    /// reads after `execute` to assert what reached the spawner.
    fn fake_spawner(response: SubagentResult) -> (SubagentSpawnerSlot, CapturedSpawn) {
        let captured: CapturedSpawn = Arc::new(parking_lot::Mutex::new(None));
        let slot: SubagentSpawnerSlot = Arc::new(OnceLock::new());
        let _ = slot.set(Arc::new(FakeSubagentSpawner {
            response,
            captured: Arc::clone(&captured),
        }));
        (slot, captured)
    }

    /// A slot that was never filled — models the tool being called before
    /// the runtime wired the spawner.
    fn unwired_spawner() -> SubagentSpawnerSlot {
        Arc::new(OnceLock::new())
    }

    #[tokio::test]
    async fn forwards_resolved_profile_and_brief_to_channel() {
        let (spawner, captured) = fake_spawner(SubagentResult {
            child_session_id: baybo_model::SessionId::from("child-1"),
            final_content: Some(vec![baybo_model::ContentBlock::Text("done".into())]),
            status: SubagentExitStatus::Completed,
        });

        let tool = tool_with_default(spawner).await;
        let out = tool
            .execute(
                json!({
                    "subagent_type": "general-purpose",
                    "description": "look up X",
                    "prompt": "Investigate X and report what you find.",
                    "llm": " work ",
                    "model": " primary-v2 ",
                    "reasoning_effort": " HIGH ",
                }),
                &ctx(),
            )
            .await
            .unwrap();
        match out {
            ToolOutput::Text(s) => {
                assert!(s.contains("done"), "got: {s}");
                assert!(
                    s.contains("[subagent_session_id: child-1]"),
                    "missing resume-id tail: {s}",
                );
            }
            _ => panic!("expected Text output"),
        }
        let (req, parent) = captured.lock().take().expect("spawner saw a request");
        assert_eq!(req.subagent_type, "general-purpose");
        assert_eq!(req.task_summary, "look up X");
        assert_eq!(req.prompt, "Investigate X and report what you find.");
        assert_eq!(req.llm.unwrap(), "work");
        assert_eq!(req.options.model.as_deref(), Some("primary-v2"));
        assert_eq!(req.options.reasoning_effort.as_deref(), Some("high"));
        assert!(!req.options.fast);
        assert!(
            matches!(&req.backend, SubagentBackend::Baybo),
            "default backend should be Baybo, got {:?}",
            req.backend
        );
        assert_eq!(parent.session_id.as_ref(), "parent-sess");
    }

    #[tokio::test]
    async fn unknown_subagent_type_returns_helpful_error() {
        let tool = tool_with_default(unwired_spawner()).await;
        let err = tool
            .execute(
                json!({
                    "subagent_type": "ghost",
                    "description": "x",
                    "prompt": "x",
                }),
                &ctx(),
            )
            .await
            .expect_err("ghost type must error");
        match err {
            ToolError::InvalidParams(msg) => {
                assert!(msg.contains("ghost"));
                assert!(msg.contains("general-purpose"));
            }
            other => panic!("expected InvalidParams, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn missing_required_fields_surface_as_tool_error() {
        let tool = tool_with_default(unwired_spawner()).await;

        let cases = [
            json!({"description": "x", "prompt": "x"}), // missing subagent_type
            json!({"subagent_type": "general-purpose", "prompt": "x"}), // missing description
            json!({"subagent_type": "general-purpose", "description": "x"}), // missing prompt
        ];
        for case in cases {
            let err = tool
                .execute(case.clone(), &ctx())
                .await
                .expect_err("missing required field must error");
            assert!(matches!(err, ToolError::InvalidParams(_)));
        }
    }

    #[tokio::test]
    async fn background_flag_hands_the_child_to_the_background() {
        // `background: true` in a session that can run background work: the
        // tool hands the child's run to the background sink at once and
        // answers with the dispatch notice naming the child — it does not
        // wait for the child.
        #[derive(Default)]
        struct RecordingSink(parking_lot::Mutex<Vec<baybo_tools::background::DetachedJob>>);
        #[async_trait]
        impl baybo_tools::background::BackgroundJobSink for RecordingSink {
            async fn adopt(&self, job: baybo_tools::background::DetachedJob) {
                self.0.lock().push(job);
            }
        }

        let (spawner, captured) = fake_spawner(SubagentResult {
            child_session_id: baybo_model::SessionId::from("child"),
            final_content: Some(vec![baybo_model::ContentBlock::Text("done".into())]),
            status: SubagentExitStatus::Completed,
        });
        let tool = tool_with_default(spawner).await;
        let sink = Arc::new(RecordingSink::default());
        let mut ctx = ctx();
        ctx.background_jobs = Some(Arc::clone(&sink) as _);
        let out = tool
            .execute(
                json!({
                    "subagent_type": "general-purpose",
                    "description": "x",
                    "prompt": "x",
                    "background": true,
                }),
                &ctx,
            )
            .await
            .unwrap();
        let ToolOutput::Text(text) = out else {
            panic!("expected Text, got {out:?}");
        };
        assert!(text.starts_with("[started in the background]"), "{text}");
        assert!(text.contains("- child_session: child"), "{text}");
        let jobs = sink.0.lock();
        assert_eq!(jobs.len(), 1, "the child went to the background");
        assert_eq!(jobs[0].kind, "general-purpose");
        assert_eq!(jobs[0].session, Some(baybo_model::SessionId::from("child")));
        assert!(text.contains(jobs[0].handle.as_str()), "{text}");
        let (_, parent) = captured.lock().take().expect("spawner saw a request");
        assert!(
            parent.background_eligible,
            "the spawner is told it may anchor the child past the turn"
        );
    }

    #[tokio::test]
    async fn images_in_result_are_dropped_text_only() {
        // A subagent hands its parent a textual report, never raw media:
        // even if its final_content carries an image, the parent boundary
        // surfaces text only.
        let (spawner, _captured) = fake_spawner(SubagentResult {
            child_session_id: baybo_model::SessionId::from("child"),
            final_content: Some(vec![
                baybo_model::ContentBlock::Text("here's what I found".into()),
                baybo_model::ContentBlock::Image {
                    blob: baybo_model::BlobRef {
                        blob_id: "b-1".into(),
                    },
                    mime_type: "image/png".into(),
                    filename: None,
                    width: None,
                    height: None,
                },
            ]),
            status: SubagentExitStatus::Completed,
        });
        let tool = tool_with_default(spawner).await;
        let out = tool
            .execute(
                json!({
                    "subagent_type": "general-purpose",
                    "description": "x",
                    "prompt": "x",
                }),
                &ctx(),
            )
            .await
            .unwrap();
        match out {
            ToolOutput::Text(s) => assert!(s.starts_with("here's what I found"), "got: {s}"),
            other => panic!("expected Text (images dropped at the parent boundary), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn text_only_result_stays_as_text_variant() {
        let (spawner, _captured) = fake_spawner(SubagentResult {
            child_session_id: baybo_model::SessionId::from("child"),
            final_content: Some(vec![baybo_model::ContentBlock::Text("just text".into())]),
            status: SubagentExitStatus::Completed,
        });
        let tool = tool_with_default(spawner).await;
        let out = tool
            .execute(
                json!({
                    "subagent_type": "general-purpose",
                    "description": "x",
                    "prompt": "x",
                }),
                &ctx(),
            )
            .await
            .unwrap();
        match out {
            ToolOutput::Text(s) => assert!(s.starts_with("just text"), "got: {s}"),
            other => panic!("expected Text, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn unwired_spawner_renders_failed_result() {
        // The slot is never filled (the tool was called before the runtime
        // wired the spawner) — the spawn surfaces as a failed result, not a
        // panic or a hang.
        let tool = tool_with_default(unwired_spawner()).await;
        let out = tool
            .execute(
                json!({
                    "subagent_type": "general-purpose",
                    "description": "x",
                    "prompt": "x",
                }),
                &ctx(),
            )
            .await
            .unwrap();
        match out {
            ToolOutput::Text(s) => assert!(s.contains("subagent spawner not wired"), "got: {s}"),
            _ => panic!("expected Text output"),
        }
    }

    #[tokio::test]
    async fn lineage_depth_at_cap_rejects_spawn() {
        let sessions = sessions_with_root().await;
        // Build a chain: parent → c1 → c2 → c3.  Depth of c3 is 3.
        save_child_session(&sessions, "c1", TEST_PARENT_SESSION).await;
        save_child_session(&sessions, "c2", "c1").await;
        save_child_session(&sessions, "c3", "c2").await;

        let tool = tool_with(
            unwired_spawner(),
            sessions,
            unbounded_limiter(),
            /* max_depth */ 3,
            DEFAULT_MAX_SUBAGENTS_PER_ROOT,
        )
        .await;
        let err = tool
            .execute(
                json!({
                    "subagent_type": "general-purpose",
                    "description": "x",
                    "prompt": "x",
                }),
                &ctx_with_session("c3"),
            )
            .await
            .expect_err("at-cap parent must be rejected");
        match err {
            ToolError::SubagentDepthExceeded { current_depth, cap } => {
                assert_eq!(current_depth, 3);
                assert_eq!(cap, 3);
            }
            other => panic!("expected SubagentDepthExceeded, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn lineage_depth_below_cap_is_accepted() {
        let (spawner, _captured) = fake_spawner(SubagentResult {
            child_session_id: baybo_model::SessionId::from("grandchild"),
            final_content: Some(vec![baybo_model::ContentBlock::Text("done".into())]),
            status: SubagentExitStatus::Completed,
        });
        let sessions = sessions_with_root().await;
        save_child_session(&sessions, "c1", TEST_PARENT_SESSION).await;
        // Spawning from c1 with cap=3 must succeed (depth 1 < 3).
        let tool = tool_with(
            spawner,
            sessions,
            unbounded_limiter(),
            /* max_depth */ 3,
            DEFAULT_MAX_SUBAGENTS_PER_ROOT,
        )
        .await;
        let out = tool
            .execute(
                json!({
                    "subagent_type": "general-purpose",
                    "description": "x",
                    "prompt": "x",
                }),
                &ctx_with_session("c1"),
            )
            .await
            .unwrap();
        match out {
            ToolOutput::Text(s) => assert!(s.starts_with("done"), "got: {s}"),
            _ => panic!("expected Text output"),
        }
    }

    #[tokio::test]
    async fn unknown_parent_session_surfaces_as_execution_error() {
        let tool = tool_with(
            unwired_spawner(),
            empty_session_manager(),
            unbounded_limiter(),
            DEFAULT_MAX_SUBAGENT_DEPTH,
            DEFAULT_MAX_SUBAGENTS_PER_ROOT,
        )
        .await;
        let err = tool
            .execute(
                json!({
                    "subagent_type": "general-purpose",
                    "description": "x",
                    "prompt": "x",
                }),
                &ctx_with_session("not-persisted"),
            )
            .await
            .expect_err("unknown parent must surface as execution error");
        assert!(matches!(err, ToolError::Execution(_)));
    }

    #[test]
    fn a_short_blurb_is_passed_through_untouched() {
        let short = "Use for X. Do NOT use for Y.";
        assert_eq!(catalogue_blurb(short), short);
        assert!(matches!(
            catalogue_blurb(short),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    #[test]
    fn a_long_blurb_is_cut_on_a_word_and_marked() {
        let long = "word ".repeat(200);
        let cut = catalogue_blurb(&long);
        assert!(
            cut.chars().count() <= MAX_CATALOGUE_BLURB_CHARS + 1,
            "{cut}"
        );
        assert!(cut.ends_with(BLURB_ELLIPSIS), "{cut}");
        assert!(cut.starts_with("word word"), "{cut}");
    }

    /// Profile descriptions are author-written prose and routinely non-ASCII,
    /// so the cut has to be a char boundary or rendering the catalogue panics.
    #[test]
    fn a_long_multibyte_blurb_does_not_split_a_char() {
        let long = "用于分析仓库结构".repeat(60);
        let cut = catalogue_blurb(&long);
        assert!(
            cut.chars().count() <= MAX_CATALOGUE_BLURB_CHARS + 1,
            "{cut}"
        );
        assert!(cut.ends_with(BLURB_ELLIPSIS), "{cut}");
    }

    /// The catalogue is what the parent picks from, so the line each profile
    /// gets must be the part that distinguishes it. All four built-ins used to
    /// be cut at the character budget exactly where their "pick this over X"
    /// clause began, which is the one thing the catalogue is for.
    #[test]
    fn every_builtin_s_catalogue_line_survives_the_budget_intact() {
        for profile in crate::builtin::all() {
            let line = catalogue_blurb(&profile.description);
            assert!(
                !line.ends_with(BLURB_ELLIPSIS),
                "{}'s catalogue line is cut: {line}",
                profile.name
            );
            assert!(
                line.to_lowercase().contains("pick"),
                "{}'s line must say when to pick it over its neighbours: {line}",
                profile.name
            );
        }
    }

    /// An over-budget description loses its tail at a sentence boundary, not
    /// mid-clause — the half that says when to pick it survives or nothing does.
    #[test]
    fn an_overlong_description_is_cut_at_a_sentence_not_mid_clause() {
        let long = format!(
            "Finds things{}. Pick it when you want finding.",
            ".".repeat(300)
        );
        let cut = catalogue_blurb(&long);
        assert!(cut.ends_with(BLURB_ELLIPSIS), "{cut}");

        let sentence = format!(
            "Finds {}things. Pick it when you want finding.",
            "many ".repeat(40)
        );
        assert_eq!(
            catalogue_blurb(&sentence),
            format!("Finds {}things.", "many ".repeat(40))
        );
    }

    /// The catalogue in the description names the profiles; the schema has to
    /// constrain them too, or a wrong name is only caught at execution.
    #[test]
    fn subagent_type_enumerates_the_registered_profiles() {
        let tool = SpawnSubagentTool::from_config(SpawnSubagentToolConfig {
            spawner: unwired_spawner(),
            registry: registry_with_builtins(),
            sessions: empty_session_manager(),
            dispatch_limiter: unbounded_limiter(),
            max_depth: DEFAULT_MAX_SUBAGENT_DEPTH,
            max_subagents_per_root: DEFAULT_MAX_SUBAGENTS_PER_ROOT,
        });
        let schema = tool.parameters_schema();
        let names = schema["properties"]["subagent_type"]["enum"]
            .as_array()
            .expect("subagent_type carries an enum");
        assert_eq!(
            names.iter().filter_map(Value::as_str).collect::<Vec<_>>(),
            ["explorer", "general-purpose", "planner", "reviewer"],
            "enum mirrors the sorted catalogue"
        );
    }

    /// Serializing an empty registry as `"enum": []` would admit no value at
    /// all, making the tool uncallable rather than merely unconstrained.
    #[test]
    fn subagent_type_stays_a_bare_string_with_no_profiles_registered() {
        let schema = parameters_schema(&[]);
        let field = &schema["properties"]["subagent_type"];
        assert_eq!(field["type"], "string");
        assert!(field.get("enum").is_none(), "no empty enum: {field}");
    }

    #[test]
    fn description_appends_type_catalogue() {
        let tool = SpawnSubagentTool::from_config(SpawnSubagentToolConfig {
            spawner: unwired_spawner(),
            registry: registry_with_builtins(),
            sessions: empty_session_manager(),
            dispatch_limiter: unbounded_limiter(),
            max_depth: DEFAULT_MAX_SUBAGENT_DEPTH,
            max_subagents_per_root: DEFAULT_MAX_SUBAGENTS_PER_ROOT,
        });
        let desc = tool.description();
        assert!(desc.starts_with(STATIC_DESCRIPTION));
        assert!(desc.contains("# Available subagent_type values"));
        // Every built-in profile must appear in the catalogue so the
        // parent LLM has a stable enum of names to pick from.
        for expected in ["general-purpose", "explorer", "planner", "reviewer"] {
            assert!(
                desc.contains(expected),
                "catalogue missing built-in `{expected}` — full text:\n{desc}"
            );
        }
        // Tier hints surface so the LLM can read the default tier
        // without guessing.
        assert!(desc.contains("(default tier: lite)"));
        assert!(desc.contains("(default tier: deep)"));
        // Sorted by name: explorer < general-purpose < planner < reviewer.
        let pos = |needle: &str| desc.find(needle).expect("present");
        let p_explorer = pos("- **explorer**");
        let p_general = pos("- **general-purpose**");
        let p_planner = pos("- **planner**");
        let p_reviewer = pos("- **reviewer**");
        assert!(
            p_explorer < p_general && p_general < p_planner && p_planner < p_reviewer,
            "catalogue must be sorted alphabetically"
        );
    }

    /// Limiter that records every reserve / release event so tests
    /// can assert on the dispatcher's bookkeeping.
    #[derive(Default)]
    struct RecordingLimiter {
        events: parking_lot::Mutex<Vec<&'static str>>,
        reserved: parking_lot::Mutex<u32>,
        deny_after: u32,
    }

    impl RecordingLimiter {
        fn new(deny_after: u32) -> Self {
            Self {
                events: parking_lot::Mutex::new(Vec::new()),
                reserved: parking_lot::Mutex::new(0),
                deny_after,
            }
        }
        fn events(&self) -> Vec<&'static str> {
            self.events.lock().clone()
        }
    }

    impl SubagentDispatchLimiter for RecordingLimiter {
        fn try_reserve(
            &self,
            _root_session_id: &baybo_model::SessionId,
            _cap: u32,
        ) -> Result<(), u32> {
            let mut held = self.reserved.lock();
            if *held >= self.deny_after {
                self.events.lock().push("deny");
                return Err(*held);
            }
            *held += 1;
            self.events.lock().push("reserve");
            Ok(())
        }
        fn release(&self, _root_session_id: &baybo_model::SessionId) {
            let mut held = self.reserved.lock();
            *held = held.saturating_sub(1);
            self.events.lock().push("release");
        }
        fn in_flight(&self, _root_session_id: &baybo_model::SessionId) -> u32 {
            *self.reserved.lock()
        }
    }

    #[tokio::test]
    async fn fan_out_cap_rejects_with_helpful_error() {
        let limiter = Arc::new(RecordingLimiter::new(/* deny_after */ 0));
        let tool = tool_with(
            unwired_spawner(),
            sessions_with_root().await,
            limiter.clone() as Arc<dyn SubagentDispatchLimiter>,
            DEFAULT_MAX_SUBAGENT_DEPTH,
            /* max_subagents_per_root */ 4,
        )
        .await;
        let err = tool
            .execute(
                json!({
                    "subagent_type": "general-purpose",
                    "description": "x",
                    "prompt": "x",
                }),
                &ctx(),
            )
            .await
            .expect_err("limiter must reject when over cap");
        match err {
            ToolError::SubagentFanoutExceeded { current_count, cap } => {
                assert_eq!(current_count, 0);
                assert_eq!(cap, 4);
            }
            other => panic!("expected SubagentFanoutExceeded, got {other:?}"),
        }
        // Tool must not have leaked a reservation: only the deny was
        // recorded; no matching release happened.
        assert_eq!(limiter.events(), vec!["deny"]);
    }

    #[tokio::test]
    async fn unwired_spawner_after_reserve_releases_slot() {
        let limiter = Arc::new(RecordingLimiter::new(/* deny_after */ 8));
        let tool = tool_with(
            unwired_spawner(),
            sessions_with_root().await,
            limiter.clone() as Arc<dyn SubagentDispatchLimiter>,
            DEFAULT_MAX_SUBAGENT_DEPTH,
            8,
        )
        .await;
        let _ = tool
            .execute(
                json!({
                    "subagent_type": "general-purpose",
                    "description": "x",
                    "prompt": "x",
                }),
                &ctx(),
            )
            .await
            .unwrap();
        // Reserve happened, then the spawner was missing (slot empty). The
        // tool's fallback must release the slot itself — `spawn` was never
        // reached, so nothing else will release.
        assert_eq!(limiter.events(), vec!["reserve", "release"]);
    }

    /// The profile's list rides the spawn request, because the spawner has
    /// the child's session row and the tool has the profile. If it stopped
    /// riding, the child would silently get every tool again.
    #[test]
    fn parse_spawn_request_carries_the_profile_s_tool_list() {
        let reg = registry_with_builtins();
        let ask = |t: &str| {
            parse_spawn_request(
                &json!({"subagent_type": t, "description": "d", "prompt": "p"}),
                &reg,
            )
            .unwrap()
            .request
            .tool_allowlist
        };

        let explorer = ask("explorer").expect("explorer names its tools");
        assert!(explorer.iter().any(|t| t == "Read"));
        assert!(
            !explorer.iter().any(|t| t == "Edit"),
            "explorer is read-only: {explorer:?}"
        );
        assert_eq!(
            ask("general-purpose"),
            None,
            "a profile that names none leaves the child unrestricted"
        );
    }

    #[test]
    fn model_options_are_optional_and_flat_on_the_wire() {
        let reg = registry_with_builtins();
        let parsed = parse_spawn_request(
            &json!({
                "subagent_type": "planner", "description": "plan", "prompt": "plan",
                "llm": " ", "provider": "", "model": "",
                "reasoning_effort": "default", "fast": false,
            }),
            &reg,
        )
        .unwrap();
        let request = parsed.request;
        assert_eq!(request.model_tier, Some(ModelTier::Deep));
        assert_eq!(request.options, SubagentModelOptions::default());
        let wire = serde_json::to_value(&request).unwrap();
        for key in [
            "llm",
            "provider",
            "model",
            "reasoning_effort",
            "fast",
            "options",
        ] {
            assert!(wire.get(key).is_none(), "{wire}");
        }
        let legacy: SubagentSpawnRequest = serde_json::from_value(wire).unwrap();
        assert_eq!(legacy.options, request.options);

        let schema = parameters_schema(&[]);
        let props = &schema["properties"];
        assert!(props.get("model_tier").is_none());
        assert_eq!(props["fast"]["type"], "boolean");
        for key in ["llm", "provider", "model", "reasoning_effort"] {
            assert_eq!(props[key]["type"], "string");
        }
        let levels = props["reasoning_effort"]["enum"].as_array().unwrap();
        assert!(levels.contains(&json!("default")));
        for level in ReasoningEffort::ALL {
            assert!(levels.contains(&json!(level.as_str())));
        }
    }

    #[test]
    fn codex_fast_only_applies_to_new_threads() {
        let reg = registry_with_builtins();
        let mut args = json!({
            "subagent_type": "general-purpose", "description": "test", "prompt": "test",
            "backend": "codex", "model": "gpt-test", "reasoning_effort": "off", "fast": true,
        });
        let request = parse_spawn_request(&args, &reg).unwrap().request;
        assert_eq!(request.options.reasoning_effort.as_deref(), Some("none"));
        let wire = serde_json::to_value(&request).unwrap();
        assert_eq!(wire["model"], "gpt-test");
        assert_eq!(wire["fast"], true);
        args["resume_session_id"] = json!("child");
        assert!(
            parse_spawn_request(&args, &reg)
                .unwrap_err()
                .contains("resume")
        );
        args["fast"] = json!(false);
        assert!(parse_spawn_request(&args, &reg).is_ok());
    }

    #[test]
    fn incompatible_model_options_fail_before_dispatch() {
        let reg = registry_with_builtins();
        for mut args in [
            json!({"backend": "claude", "fast": true}),
            json!({"backend": "baybo", "fast": true}),
            json!({"backend": "claude", "reasoning_effort": "minimal"}),
            json!({"backend": "codex", "reasoning_effort": "typo"}),
            json!({"backend": "codex", "model": "--profile"}),
            json!({"backend": "claude", "model": "alias\0x"}),
            json!({"backend": "codex", "llm": "work"}),
            json!({"backend": "claude", "provider": "anthropic"}),
            json!({"llm": "work", "provider": "openai"}),
            json!({"fast": "true"}),
        ] {
            args["subagent_type"] = json!("general-purpose");
            args["description"] = json!("test");
            args["prompt"] = json!("test");
            assert!(parse_spawn_request(&args, &reg).is_err(), "{args}");
        }
    }

    #[test]
    fn parse_spawn_request_backend_claude() {
        let reg = registry_with_builtins();
        let v = json!({
            "subagent_type": "general-purpose",
            "description": "investigate",
            "prompt": "investigate",
            "backend": "claude",
            "model": "sonnet",
            "reasoning_effort": "xhigh",
        });
        let req = parse_spawn_request(&v, &reg).unwrap().request;
        assert_eq!(req.options.model.as_deref(), Some("sonnet"));
        assert_eq!(req.options.reasoning_effort.as_deref(), Some("xhigh"));
        assert_eq!(
            req.backend,
            SubagentBackend::External {
                external_kind: ExternalAgentKind::Claude,
            }
        );
    }

    #[test]
    fn parse_spawn_request_unknown_backend_rejected() {
        let reg = registry_with_builtins();
        let v = json!({
            "subagent_type": "general-purpose",
            "description": "x",
            "prompt": "x",
            "backend": "nope",
        });
        assert!(parse_spawn_request(&v, &reg).is_err());
    }

    /// A card's run loses all three background knobs, and only those. The
    /// negative half matters as much: `subagent_type`, `prompt` and the rest
    /// still do their job there, so trimming by hand would be a slow leak.
    #[test]
    fn a_card_s_run_loses_the_background_knobs_and_nothing_else() {
        use baybo_model::{IssueTrigger, TriggerSource};

        let tool = SpawnSubagentTool::from_config(SpawnSubagentToolConfig {
            spawner: unwired_spawner(),
            registry: registry_with_builtins(),
            sessions: empty_session_manager(),
            dispatch_limiter: unbounded_limiter(),
            max_depth: DEFAULT_MAX_SUBAGENT_DEPTH,
            max_subagents_per_root: DEFAULT_MAX_SUBAGENTS_PER_ROOT,
        });
        let manifest = baybo_tools::ToolManifest {
            name: SPAWN_SUBAGENT_TOOL_NAME.to_string(),
            description: tool.description(),
            trust_level: baybo_model::TrustLevel::Trusted,
            parameters_schema: tool.parameters_schema(),
            capabilities: Vec::new(),
            channels: Vec::new(),
        };
        let mut registry = baybo_tools::registry::ToolRegistry::new();
        registry.register(Arc::new(tool) as Arc<dyn Tool>, manifest);
        let offered = |trigger: &TriggerSource, background_eligible: bool| {
            registry
                .tool_definitions_for_session(
                    &baybo_model::ChannelType::owner(),
                    baybo_tools::ToolSchemaContext {
                        trigger,
                        background_eligible,
                    },
                    None,
                )
                .into_iter()
                .find(|d| d.name == SPAWN_SUBAGENT_TOOL_NAME)
                .expect("spawn_subagent is offered")
                .parameters_schema
        };
        let names = |t: &TriggerSource| {
            let schema = offered(t, t.can_host_background_jobs());
            let mut v: Vec<String> = schema["properties"]
                .as_object()
                .expect("an object schema")
                .keys()
                .cloned()
                .collect();
            v.sort();
            v
        };
        let nested = offered(&TriggerSource::User, false);
        for knob in ["background", "on_timeout", "group"] {
            assert!(nested["properties"].get(knob).is_none());
        }
        assert!(nested["properties"].get("prompt").is_some());
        let chat = names(&TriggerSource::User);
        let run = names(&TriggerSource::Issue(IssueTrigger {
            project_id: baybo_model::ProjectId::generate(),
            issue_id: baybo_model::IssueId::generate(),
            number: 1,
        }));
        assert!(!chat.is_empty(), "the schema must have properties at all");

        let missing: Vec<&String> = chat.iter().filter(|p| !run.contains(p)).collect();
        assert_eq!(
            missing,
            vec!["background", "group", "on_timeout"],
            "exactly the knobs that only choose how to background"
        );
        for required in ["subagent_type", "description", "prompt"] {
            assert!(
                run.contains(&required.to_string()),
                "{required} must survive: {run:?}"
            );
        }
    }

    /// Withholding a knob from the schema must not narrow what the executor
    /// accepts. A model that learned `background` elsewhere — from another
    /// session's prefix, from a skill, from its own transcript before a
    /// compaction — still gets its call parsed and run, exactly as before.
    #[test]
    fn a_withheld_knob_sent_anyway_still_parses_and_behaves() {
        let reg = registry_with_builtins();
        let bare = parse_spawn_request(
            &json!({"subagent_type": "general-purpose", "description": "x", "prompt": "x"}),
            &reg,
        )
        .unwrap()
        .background;
        assert_eq!(bare, BackgroundRequest::Wait(OnTimeout::Background));

        let sent = parse_spawn_request(
            &json!({
                "subagent_type": "general-purpose",
                "description": "x",
                "prompt": "x",
                "background": true,
                "on_timeout": "kill",
                "group": "batch",
            }),
            &reg,
        )
        .unwrap()
        .background;
        assert_eq!(
            sent,
            BackgroundRequest::Detach {
                group: baybo_model::BackgroundGroupName::parse("batch")
            },
            "still honoured at the door"
        );
        // `background::run` is where an ineligible turn ignores all three; the
        // parser stays a parser.
    }

    #[test]
    fn parse_spawn_request_on_timeout_defaults_to_background() {
        let reg = registry_with_builtins();
        let v = json!({
            "subagent_type": "general-purpose",
            "description": "x",
            "prompt": "x",
        });
        let req = parse_spawn_request(&v, &reg).unwrap().background;
        assert_eq!(req, BackgroundRequest::Wait(OnTimeout::Background));
    }

    #[test]
    fn parse_spawn_request_on_timeout_kill() {
        let reg = registry_with_builtins();
        let v = json!({
            "subagent_type": "general-purpose",
            "description": "x",
            "prompt": "x",
            "on_timeout": "kill",
        });
        let req = parse_spawn_request(&v, &reg).unwrap().background;
        assert_eq!(req, BackgroundRequest::Wait(OnTimeout::Kill));
    }

    #[test]
    fn parse_spawn_request_unknown_on_timeout_rejected() {
        let reg = registry_with_builtins();
        let v = json!({
            "subagent_type": "general-purpose",
            "description": "x",
            "prompt": "x",
            "on_timeout": "explode",
        });
        assert!(parse_spawn_request(&v, &reg).is_err());
    }

    #[test]
    fn parse_spawn_request_group_forces_background() {
        let reg = registry_with_builtins();
        let v = json!({
            "subagent_type": "general-purpose",
            "description": "x",
            "prompt": "x",
            "group": "research",
        });
        let req = parse_spawn_request(&v, &reg).unwrap().background;
        assert_eq!(
            req,
            BackgroundRequest::Detach {
                group: baybo_model::BackgroundGroupName::parse("research")
            },
            "a grouped subagent must run in the background"
        );
    }

    #[test]
    fn parse_spawn_request_blank_group_is_none() {
        let reg = registry_with_builtins();
        let v = json!({
            "subagent_type": "general-purpose",
            "description": "x",
            "prompt": "x",
            "group": "   ",
        });
        let req = parse_spawn_request(&v, &reg).unwrap().background;
        assert_eq!(
            req,
            BackgroundRequest::default(),
            "blank group must not force background"
        );
    }

    #[test]
    fn parse_spawn_request_with_resume_session_id() {
        let reg = registry_with_builtins();
        let v = json!({
            "subagent_type": "general-purpose",
            "description": "follow-up",
            "prompt": "follow-up",
            "resume_session_id": "child-abc",
        });
        let req = parse_spawn_request(&v, &reg).unwrap().request;
        assert_eq!(
            req.resume_session_id.as_ref().map(|s| s.as_ref()),
            Some("child-abc"),
        );
    }

    #[test]
    fn description_handles_empty_registry() {
        let tool = SpawnSubagentTool::from_config(SpawnSubagentToolConfig {
            spawner: unwired_spawner(),
            registry: Arc::new(SubagentRegistry::new()),
            sessions: empty_session_manager(),
            dispatch_limiter: unbounded_limiter(),
            max_depth: DEFAULT_MAX_SUBAGENT_DEPTH,
            max_subagents_per_root: DEFAULT_MAX_SUBAGENTS_PER_ROOT,
        });
        let desc = tool.description();
        assert!(desc.contains("none registered"));
    }

    #[test]
    fn only_the_profile_supplies_a_tier() {
        let registry = registry_with_builtins();
        let v = json!({
            "subagent_type": "planner",
            "description": "plan work",
            "prompt": "Make a plan.",
            "model_tier": "lite",
            "reasoning_effort": "high",
        });
        let parsed = parse_spawn_request(&v, &registry).expect("valid request");
        assert_eq!(parsed.request.model_tier, Some(ModelTier::Deep));
        assert_eq!(
            parsed.request.options.reasoning_effort.as_deref(),
            Some("high")
        );
    }
}
