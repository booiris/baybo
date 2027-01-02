# agent - Assembly Layer and Execution Engine

## Overview

The `agent` crate is Baybo's top-level assembly layer, connecting all other modules into an executable engine.

Core responsibilities:

- **Message dispatch**: Actor model, one Actor per session for isolation
- **Agent main loop**: LLM calls, tool/skill execution, reply generation
- **Business logic managers**: `SessionManager` (in `baybo-session`), `TurnLifecycle` (in `baybo-turn`), `SpanRecorder` (in `baybo-trace`), the `Memory` trait (in `baybo-memory`), `CostManager` (in `baybo-cost`), `SecretVault` (in `baybo-security`), `SecurityGateway` — all domain managers live in their respective domain crates now; `agent` assembles them. `SecurityGateway` stays here because it is a cross-cutting interception facade tied to the execution path
- **Long-running execution**: cron scheduling, background notifications
- **Unified observability**: `SpanRecorder` (in `baybo-trace`, Step / Span / SpanEvent) and `TurnLifecycle` (in `baybo-turn`, Turn state machine)
- **Cost management**: `CostManager` (in `baybo-cost`) records LLM-call cost and gates spend; agent constructs it and threads it through the loop
- **Runtime logic**: error recovery, timeout control

It does not own low-level storage or backend implementation — it consumes every `*Store` trait from the `baybo-store` ports crate through dependency injection, and the sqlite impls (`baybo-storage`) are wired in at assembly time. Domain managers and rich types come from their respective crates (`session`, `model`, `trace`, `security`, `turn`, `cron`); the agent calls `TurnLifecycle` for Turn operations. Activity projection and interruption use lightweight Turn queries. Only `baybo-turn` interprets Turn storage payloads. Each manager defines its own error type for business-level failures (e.g. `TurnLifecycle` defines errors for invalid state transitions).

## Source Layout

`src/` is split along two axes — per-turn execution and per-session actor orchestration — plus the cross-cutting policy / process-level infrastructure that lives outside either bucket:

```
agent/src/
├── lib.rs
├── security.rs               # SecurityGateway (cross-cutting interception facade)
├── service.rs                # ShutdownSignal, TaskTracker (process-level)
├── recovery.rs               # startup + actor-panic recovery
├── external_agent/           # claude / codex CLI subagents + version probe
├── runtime/                  # per-turn execution core
│   ├── agent_loop.rs         # AgentLoop, AgentLoopConfig
│   ├── execution.rs          # execution context shared with native children and Jobs
│   ├── worker.rs             # claim delivery, owned tasks and result recovery
│   ├── tool_executor.rs      # ToolExecutor + approval gate; wires virtual-file providers into ToolContext
│   ├── virtual_read.rs       # SessionTranscriptReader: VirtualReadResolver serving the transcript (ReadTool consults it)
│   ├── compression.rs        # compaction LLM call: step/span, cost, retry
│   ├── billed_chat.rs        # cost-aware LLM call wrapper
│   ├── error_recovery.rs     # retry / degrade policy
│   ├── progress_ledger.rs    # per-turn progress monitor; file churn + repeated tool failures
│   ├── sandbox.rs            # SandboxAdapter glue for tool exec
│   ├── scope.rs              # with_turn / with_turn_id / with_step / with_span / LLM span guards
│   ├── llm_pool.rs           # per-provider LlmClient pool
│   ├── background_jobs.rs    # backgrounded-Bash sink + detached escort
│   ├── progress_observer.rs  # out-of-band status emitter for long turns
│   ├── subagent_spawner.rs   # out-of-band subagent-spawn ingress
│   └── title.rs              # conversation-title pass
└── actor/                    # per-session actor + orchestration
    ├── mod.rs                # AgentActor + AgentMessage
    ├── background_notification.rs # durable background-result delivery pipeline
    ├── mailbox.rs            # bounded priority mailbox
    ├── runner.rs             # tokio task boundary + actor panic recovery
    ├── supervisor.rs         # AgentSupervisor + idle reaper
    ├── subagent.rs           # subagent wait routine
    ├── router/               # ingress dispatch (cron / user / output; subagent-spawn ingress lives in runtime/subagent_spawner.rs)
    └── state/                # DurableActorState + VolatileResources
```

For backwards compatibility, `lib.rs` re-exports the submodules at the crate root (`baybo_agent::agent_loop`, `baybo_agent::supervisor`, etc.), so consumers don't see the directory split unless they want to.

## Design Decisions

### Actor isolation model

One Actor per session: natural serialization within a session (no context races), natural concurrency across sessions. All control messages (timeout, cron) route to the same actor.

### Main execution path (AgentLoop)

1. System-prompt assembly lives in [`baybo_context::prompts::soul`](context.md) (`assemble` reads the bound agent's resolved persona files — flat for global/legacy agents, below `personas/project/` for newly created project agents, and `personas/baybo/` for the built-in and for an unbound session — plus the shared `personas/USER.md` and the `<memory>` index, and frames them with TOP/TAIL hints). `ContextManager` owns the whole system-prompt lifecycle: `ensure_seeded()` resolves the prompt (`resolve_system_prompt` — a subagent profile looked up by name in the registry, else the bound agent's own persona files, else a fallback), seeds the leading `System` row, and appends the skill reminder. The input appends on `SettledTranscript` and the fresh-session `AgentLoop::append_spawned_prompt` seed the context before writing their rows.
   A seeded row is durable, so it long outlives the deploy that wrote it. Two seams correct that, both owned by `ContextManager` and both described in [context.md](context.md#the-system-prompts-lifecycle): `reconcile_system_prompt()` runs **before every main LLM call** (step 4 below) and appends the parts that have changed on disk, and the reseed-after-compaction rewrites the row itself. So a mid-session persona edit reaches the model on the next call as a delta, and stops being a delta at the next compaction.
2. Append the current user message durably through Context, then mirror it into
   the live window. A transcript write failure aborts the turn before the first
   LLM call; the same fail-fast rule applies to assistant, tool-result,
   interjection, recall, cron, notification, and subagent rows.
3. Skill selection (`ContextManager::invocable_skill_summaries()`): `SkillRegistry::summaries_for(skill_scope())` — the compiled-in builtins that scope may see (all of them for the built-in and for an unbound session, only `UNIVERSAL_SKILLS` for any other agent) layered with the bound agent's own `personas/<id>/skills/`, so per-agent scoping is the *first* filter — then `agent_invocable && trust_level != Untrusted && allows_channel(session.channel)`. This set backs the seed-time skill reminder and the post-compaction trailer; the per-turn `/command` candidate list is deliberately a *different* set (`slash_skill_summaries`: `command.is_some() && !Untrusted && channel-admitted`, independent of `agent_invocable`) so slash-only skills stay user-invocable without being advertised to the model. Skills may appear in both sets: the builtin `deck` is model-invocable for ordinary-language card requests and retains `/deck` as an explicit shortcut. Risk assessment fires later, inside `SkillTool` at invocation time (see `crates/skills/src/tools.rs`), not during selection — except an explicit user `/command`, which `ContextManager::expand_slash_command` treats as authorized and injects directly. The skill reminder is seeded once by `ensure_seeded` (and re-inserted after each compaction), not rebroadcast per turn.
4. Loop: `reconcile_system_prompt()` → `maybe_compress()` → build `ChatRequest` → call `LlmClient` → parse response → dispatch tool execution. The reconcile sits ahead of the compression gate for the same reason the task-checklist refresh does: whatever it appends rides this request, so the gate has to see its tokens.
5. Emit `OutgoingMessage` and persist Turn, Trace, and Cost state

### Turn execution and redelivery

Ordinary chat, cron and native subagent turns use `runtime::scope::with_turn`
or `with_turn_reporting_cancel`, which allocate fresh IDs. An external
subagent uses the same `TurnLifecycle::begin_fresh` admission path and
retains its own timeout and parent cancellation reasons.

For a preallocated ID, call
`baybo_agent::runtime::scope::with_turn_id(&lifecycle, id, token, spec, body)`.
Supply a `baybo_turn::TurnSpec` and keep all execution side effects inside
`body`. It receives the ID and returns `anyhow::Result<(TurnOutput, T)>`.
The ordinary and explicit paths share cancellation checks and settlement.
The guard stays live until the body and terminal write have unwound.

- `TurnRun::Executed(value)` returns the local value only after the
  completion write wins.
- `TurnRun::Active(turn)` returns an existing `Pending`, `InProgress` or
  `Stuck` row. The owner may already have crashed. Reconcile by ID.
- `TurnRun::Terminal(turn)` returns an existing completion, failure or
  cancellation. Only a completed turn carries a final output.
- Identity conflicts, admission errors, cancelled executions and body
  failures return errors. A caller can downcast to `TurnError` for an
  identity conflict. Check the exact ID before deciding what happened
  after a lost response.

Both redelivery outcomes skip the closure, leave the owner's token intact
and emit no lifecycle events. The dispatcher owns authorization and the
durable stop decision.
Use [cancellation and exit confirmation](turn.md#cancellation-and-exit-confirmation)
before releasing an execution slot. Chat `/stop` logs an unconfirmed exit
and retains its bounded best-effort control-event anchoring behavior.

### Execution context

Each `AgentLoop` holds an [`ExecutionContext`](../../crates/agent/src/runtime/execution.rs).
The default preserves the session's existing policy. A Work root and its
native children share one execution context. Clones share the frozen
request, live authorization checks, call budget, denial state, cancellation
and task tracker. The context checks entry to the root, actor and Turn,
filters offered tools, and checks the resolved adapter before execution.
It supplies the [read policy](tools.md#work-restrictions), transcript
reader and background dispatch record for each tool call.
`ToolExecutor::execute` takes the context explicitly. Direct ordinary callers
can pass `&ExecutionContext::default()`. That context cannot run a Work session.

The subagent spawner and background job sink are shared across sessions.
Their callbacks capture the calling context during the tool invocation.
The supervisor passes it to the child runner before hydration because a
Tokio task-local value does not follow `spawn`. A child actor is itself
tracked. Only the root can wait for the batch and drain its job results,
so a child can run its own tool loop without waiting for itself.

`run_inner` returns answer blocks and optional memory input. The caller
commits the assistant row, using the ordinary reply for Chat and the
validated report content for Work. Exhausting iterations produces no
assistant row. Both paths prepare the same deferred memory write.
Chat starts it after Turn completion wins the cancellation race.
Work holds it until the corresponding Work reaches Done. The scheduler
then hands the write to its [bounded memory queue](super-agent.md#gateway-scheduling)
so a slow backend cannot occupy a delivery slot.

### Native Worker

The [Work scheduler](../../crates/agent/src/runtime/scheduler.rs) keeps one
Worker and a bounded set of tasks per owner. The [Gateway](bootstrap.md#owner-work)
passes in the same factory, security gateway, session manager and Turn
lifecycle used for cold actors. `WorkerConfig::recovery` supplies both
the lifecycle and single-Turn recovery. The Worker stays private. Assembly imports
`WorkerConfig`, `MaterialReader` and `Material` from `runtime::scheduler`.
The owner API and session inbox use `WorkControl` for status, bounded stops,
authorization checks and restricted results. Acceptance signals only the inbox.
The caller that commits an assignment can wake the scheduler.
The Gateway binds the Worker before recovery starts.
`BoundScheduler::subscribe_session` supplies the session with the Worker's
owner, manager, policy and result operation. The inbox runs independently
of the delivery pool under the scheduler's shutdown token.
These operations and settlement remain available even when
`WorkerConfig::read_material` is absent. See
[scheduling and recovery](super-agent.md#gateway-scheduling)
for the delivery, settlement and pause rules.

During a temporary policy outage the execution context waits in place.
It rechecks while waiting on materials and before model, tool and child
execution. Waiting spends no [model call](llm.md#attempt-budgets).
Explicit revocation or expiry cancels the execution and the terminal Turn
preserves the reason for settlement. A pending memory write runs only after a winning
completion and remains subject to live authority.

The insert winner keeps the admitted execution context until terminal
settlement or confirmed stop. If a delivery panics or loses a terminal
write, the scheduler can compare that identity with the logged claim
and persisted Turn. A root guard covers owned tasks and managed process
groups through cleanup. The Worker checks persisted descendants before
recovering a single open Turn. An unknown owner, mismatched claim or
unconfirmed exit retains capacity. The last scan's pending exit checks
are available through `WorkControl::pending_exits`.

If the global startup sweep fails to decode an open Turn, `TurnRecovery`
falls back to strict reads per live session. Unreadable sessions keep their
reservations. Recovery continues for sessions that can be verified.

[Worker](../../crates/agent/src/runtime/worker.rs) admits a [frozen request](super-agent.md#native-execution-and-step-06-handoff)
through `with_turn_id`. Only the insert winner creates a `WorkClaim`.
The claim borrows the dispatch configuration and request, opens the root
session, resolves materials, supplies the root instructions and validates the
proposal. It owns the Turn reservation through the terminal write so cleanup
cannot reclassify a provider failure as cancellation. Dropping the claim
hands the reservation to the execution context until any remaining tasks
have exited. Children, jobs and the deferred memory hook receive only the
execution context. The [Worker entry point](../../crates/agent/src/runtime/agent_loop/worker.rs) calls
the same `AgentLoop::run_inner` as Chat. This preserves model resolution,
recovery, iteration limits, compaction and the ordinary ToolExecutor.
The root has no Chat mailbox. Chat cannot open it or submit a Worker input.
The TurnState projector checks the stored session through
[`lookup_for_chat`](session.md#worker-sessions) before broadcasting. This
also covers native children whose Turn kind is `Spawned`. The projector
skips unbound Turns and failed lookups because it cannot verify a destination.
Chat `/stop` bypasses ordinary session creation and can reach active Turns
and background jobs directly. The router checks [`ensure_chat_control`](session.md#worker-sessions) before
touching either or writing control events. For a running Work,
[`WorkControl::stop`](super-agent.md#native-execution-and-step-06-handoff)
records `Stopping` before cancellation. Both stop and settlement wait for
the [whole Turn tree](turn.md) to drain before releasing the execution slot.

[`baybo_agent::runtime::intake::owner_material_reader`](super-agent.md#runtime-wiring-for-step-06)
adapts the scoped intake to `WorkerConfig.read_material`. It returns no text for
foreign, revoked, missing or inconsistent input, verification or unsupported
project references. A temporary policy failure during the read pauses
the current attempt and repeats the scoped read after policy recovery.
Cancellation and frozen expiry still apply. The Worker re-applies inbound sanitization.
The [runtime adapters](../../crates/agent/src/runtime/intake.rs) also expose
[`baybo_agent::runtime::intake::accepted_input_reader`](super-agent.md#session-consumer-for-step-07b)
for the owner's own messages. It reads a committed acceptance before
assignment and after execution authorization expires.

The brief contains verification evidence first, then the goal, ordered
inputs and any granted project summary. Read the verification answer once
even if it also belongs to the batch. The Agent's context window and
compaction policy apply to the brief. Restore the Work's own history and
read tracker for each new claim. Seed the requested deliverable and
[proposal format](super-agent.md#native-execution-and-step-06-handoff)
in the root system message so trace replay and the model see the same
instructions across compaction. The runtime binds identifiers from the
claim. The final assistant row contains the validated, sanitized answer,
specific question or typed outcome. NeedInput ends this Turn. For a validated
body the loop can prepare a deferred memory write. Only `Worker::settle` runs
it after `Applied(Completed)` and a live authorization check. Questions and
superseded drafts never reach memory.
SuperAgentSession delivery, titles, push and progress narration stay separate.

The [execution context](#execution-context) rechecks authority at
material and context boundaries, model binding and invocation, execution of
the resolved tool, result persistence and retrieval. During execution,
`check_running` checks the current Work row against the admitted claim.
The immutable input batch stays in memory through these checks. Revocation interrupts
ongoing work. The additional LLM guard follows the bound client into tool
tasks. Native children enter the same scope. Every provider call still
passes the ordinary CostManager gate, including retries and compression.
The root and its native children use the ordinary [Trace](trace.md)
recorder, including model inputs, outputs, tool calls, errors and usage.
Operators can inspect attempts before settlement. Publishing a completed
answer to SuperAgentSession and automatic memory writes require a winning result.
Questions and failure notices follow their own settlement decisions.

- **Inherit** uses the supplied Agent's registry, skills, memory, channel,
  approval policy and sandbox. Only a winning settlement can send the
  validated answer to the automatic memory hook. The unattended Human Ask policy denies required approvals.
  A denied approval or Work operation blocks the attempt. A model cannot
  turn that denial into a successful report.
- **ReadOnly** offers the native Read adapter alone. After ToolInvoke
  resolution the executor checks the concrete adapter. It opens regular
  files relative to the workspace work directory with descriptor-relative
  traversal and no symlink following. Virtual reads, Bash, MCP, writes and
  delegation are unavailable under this ceiling.
- **MaterialsOnly** allows the authorized brief and private history.
  Both restricted modes omit persona files, skills, shared memory and
  deferred discovery during seed, reload and compaction. **Deny** prevents admission.

Native subagents retain their normal profiles, lineage and fan-out limits.
An opaque external CLI cannot enforce the shared model budget and is refused.
Jobs stay in the supervisor registry for JobList and JobStop. The root waits
for the batch's jobs and children after tool execution. It adds sanitized
outcomes to the same Turn before the next model call. A slow job delays
that call. The batch can run in parallel and the model sees the results
before spending its remaining budget on a final proposal.
Cancellation reaches the child actor and detached command. A retained Turn
guard keeps exit unconfirmed through cleanup even when the root future is
dropped. A failed write, child or command also affects
[retry eligibility](super-agent.md#decisions-and-recovery).

### SpanRecorder lock strategy

`SpanRecorder` exposes short-lived `begin_step`/`end_step` and `begin_span`/`end_span` (closed with a `LifecycleOutcome`). `AgentLoop` and `ToolExecutor` must never hold locks while waiting for LLM calls or tool execution.

Tool spans use `with_span`: `ToolExecutor` closes the span during execution with
its result — either a `ToolCallOutput::Persisted` pointer keyed on the call's
begin-time `tool_use_id`, or a smaller inline copy. Errors close immediately with
`SpanFinalize::Empty`. The pointer resolves on read against the `ToolResult` row
`AgentLoop` appends afterward.

### ToolExecutor responsibility

ToolExecutor: lookup tool → validate trust/capability → create trace nodes and `ToolContext` → prepare tool arguments → compute and re-mask the pre-execute ask → consult approval gate → execute with the same arguments → sanitize output → write results. It does **not** decide whether a tool should be called — that's `AgentLoop`.

`ToolExecutor` holds an `Arc<SecurityGateway>`. Tool invocation is the one legitimate plaintext boundary for arguments: the pre-reveal `params` is what flows into `SpanKind::ToolCall`'s `ToolCallBegin.params` and the approval preview (placeholder form), while execution and pre-execution approval share a copy prepared according to the pinned tool’s `reveal_secret_params` declaration. Returned approval data is re-masked using the original input placeholders and scanned before reaching the UI, ledger or session cache. After execution the returned `ToolOutput` is run through `sanitize_tool_output` so any tool-echoed secret is re-minted and vaulted before it enters the trace, the next LLM call, or memory. Errors are passed through `sanitize_error` before the error bubbles into `with_span`, which closes the span as `Failed { reason }`.

### Sandbox scope per call

For a tool declaring `ExecCommand`, `ToolExecutor` builds a fresh
`SandboxAdapter` (`runtime/sandbox.rs`). `permissive_scope` derives the
filesystem scope: `$HOME` as the one extra RW root (falling back to the
sandbox FS root when there is no `$HOME`), and a mask over **both** baybo
state roots — the live workspace (`WorkspacePaths::root()`, i.e.
`config.workspace.path`) and `$BAYBO_HOME` / `~/.baybo`. They diverge as soon
as an operator moves the workspace, and masking only the env-var location left
the live `state/storage.db`, `.key/`, `config/` and `personas/` readable *and*
writable inside the `$HOME` bind. On top of that: the caller's own
`personas/<id>/skills` and `state/blobs` read-only
(`shell_reachable_workspace_roots`), and an issue run's checkout read-write.

### LLM-response defensive scrubbing

Before the assistant row with tool calls is appended, `run_inner` renames any `tool_use` id an earlier call in the window already carries (`ContextManager::unique_call_ids`, the same suffix rule load-time repair applies), so the transcript, the executor, clients and the ask ledger all see one id per call.

`AgentLoop` holds an `Arc<SecurityGateway>`. In `call_llm`, every `LlmResponse` — including `content`, `content_blocks` text, `thinking`, and `tool_calls[*].arguments` — is run through `SecurityGateway::sanitize_llm_response` *before* the response is recorded to the trace or appended to `session.messages`. This prevents LLM-fabricated secret-shaped strings from leaking into any downstream sink.

### Tool-result formatting into LLM context

After `ToolExecutor::execute` returns, `AgentLoop` renders the result into a text blob (`ToolOutput::Text` → raw; `ToolOutput::Json` → serialized; `ToolOutput::Error` and errors → a prefixed error line), then bridges the **detect/format split**: `context_manager.cap_tool_output` first (caps to `MAX_TOOL_OUTPUT_BYTES`, spilling oversize payloads under the workspace's tool-spills dir so the truncation notice lands inside the envelope), then `SecurityGateway::detect_injection` (the scan stays in `baybo-security`), then `baybo_model::wrap_tool_output(&tool_name, &capped, &warning_rules)` (the `<tool_output>` envelope + breakout-escape + injection banner). The wrapped string populates `ContentBlock::ToolResult { content }`. The cap lives in `baybo-context`, the scan in `baybo-security`, and the envelope in `baybo-model` — deliberately, because `baybo-tools` frames its judge prompts with the same wrapper and cannot depend on `baybo-context`. The shared `</tool_output>` delimiter is `baybo_model::TOOL_OUTPUT_{OPEN,CLOSE}_PREFIX`, which the wrapper sits beside so the two cannot drift apart.

The tool span's copy of this result does not re-store the wrapped body: for a
larger result the span holds a `ToolCallOutput::Persisted` pointer to the
`ToolResult` row (by `tool_use_id`) that `ContextManager::append` writes here, so
the payload lives once. Smaller results stay inline when that serializes smaller.
See [trace.md](trace.md#toolcall-output-storage).

### Streaming deltas

`AgentLoop::chat_streaming` buffers partial placeholders at chunk boundaries.
`stream_emit` appends the sanitized fragment to the answer and sends that same
text as `AnswerDelta`. Reasoning uses the same sanitizer and a best-effort
send. A sanitization error drops the fragment. See [security](security.md).

### Approval gate wiring

`ToolExecutor` shares [`ChannelGates`](channels.md#channel-registry) with the
channel registry. `ChannelRegistry::install` registers the channel’s approval
and optional question gates. For each tool call the executor performs these checks.

1. Use the turn’s `is_attended()` value. Attended calls look up approval by
   channel and session, and can get a question handle by channel. Unattended
   calls use `PolicyDenyGate` for approvals and have no question handle.
2. Pin the tool, prepare its context and resolve execution arguments according
   to `Tool::reveal_secret_params`. `pre_execute_ask` evaluates those arguments.
   The executor retains the original requested accesses for execution and
   sanitizes the request before presenting or persisting it.
3. For cacheable requests, filter reads and accesses covered by session grants.
   A resumed pre-execution approval must still cover the remaining resources.
   An approved `DuringExecuteResumable` continuation resumes at the tool’s
   designated continuation point. See [the approval rules](tools.md#user-approval-gate).
4. Refuse denied calls with `refusal_reason`. Only cacheable `ApproveAlways`
   decisions add grants to `SessionState::approved_resources`. Resumable asks
   have no deadline. The 30-minute timeout applies only to non-resumable
   during-execution approvals.

**Unattended turns.** `PolicyDenyGate` writes a resolved, applied
`PolicyDenied` row without opening a prompt. This applies to `Cron`,
`CronNotification` and `Spawned`. A later user reply runs as `UserChat` and
can ask for approval. The `AutoDenyGate` fallback for a missing channel gate
does not write a ledger row.

**Cancelled batches.** `run_agent_loop` passes `TurnTokens { turn, release }`
through `AgentLoop::run` → `run_inner` → `run_iteration`; each call gets a
child of the turn token plus the turn's release token. `run_agent_loop`
reports a user stop only for a `Turn` cancel, so messages queued behind a
turn the idle reaper released still run; an actor whose own token is
cancelled (shutdown) wakes from its mailbox wait and performs the same final
save as `ActorStop`. The loop captures `CancelOrigin` when it observes cancellation and returns
that same origin to the actor after the turn settles. On `Ancestor` (shutdown, or the idle reaper's release) it appends
and emits nothing for a call that never finished or whose ask came back
abandoned — the transcript is left as a crash would leave it, the ask row
stays pending, and hydration repairs the siblings. On `Turn` (`/stop`, board
stop, operator cancel), before appending such a call's result it claims
`HumanAskManager::abandon_for_tool_call(session, tool_use_id)` (the manager is
an `AgentLoopConfig` field; a failure is only logged), which also stamps applied an
answer that landed in the same instant — the tool future is gone, so the
loop's append is the call's one result. `ExecutedTool.abandoned` marks a call whose last ask was
torn down undecided.

Parallel tool calls within a turn each go through the gate independently; the gate implementation is responsible for its own serialization (TUI queues and shows one inline prompt at a time).

### Long-running model

Cron jobs flow through the Actor model and observability chain: `CronScheduler` → `Router` → `AgentSupervisor` → `AgentMessage::CronTrigger` → `AgentLoop`. All create Turn and Trace records. Background results are delivered asynchronously without polluting foreground conversation. Cron jobs are bound to `user_id + channel` (not `session_id`) so they survive session expiration; sessions are resolved dynamically at trigger time.

`AgentMessage::CronTrigger { job_id, prompt, delivery }` carries the cron job id, the prompt, and where the reply goes. `AgentActor` dispatches `prompt` through `dispatch_cron_prompt` with `TurnInput::Cron`, which appends the fire via `SettledTranscript::append_cron_fire` (framed by `baybo_context::prompts::cron`, so it reads as a task, not a user message) and runs the normal `AgentLoop` path; the LLM decides what tools (if any) to invoke. A hard-failed fire persists an error control event in its own session, so the conversation doesn't just look blank.

`delivery` (`CronDelivery`) splits the two cron shapes:

- **`Channel`** — a **recurring** fire. Its session is a first-class conversation (titled, listed, replyable), so the reply dispatches out through the channel as usual: the conversation *is* the notification.
- **`OriginSession`** — a **one-shot** fire. Its session is a private workspace that emits nothing; the result is delivered into the conversation that scheduled the job. A waiter in `actor/router/cron.rs` (subscribed to the lifecycle bus *before* the trigger is sent) picks the outcome off the fire turn's terminal edge, records it through `baybo_cron::CronDeliveryLedger`, and hands it to the origin as `AgentMessage::CronResultReady`.

`AgentMessage::CronResultReady` is handled at a turn boundary with **no inference** (`handle_cron_result_ready`): un-hide the conversation if the user had removed it, read the fire's reply row, and atomically append it under `cron-execution:<execution_id>` as a `MessageSource::CronNotification` assistant row framed with a scheduled-task header. The `(session_id, source_event_id)` unique index turns a boot replay into an existing-row result, so the actor skips the duplicate turn/channel dispatch and only resolves the ledger. A new row opens a `TurnInput::CronNotification` turn whose `Completed { reply_ordinal }` edge drives the push preview. Every outcome creates a notification row, including failure and an empty reply. This exactly-once guarantee stops at the transcript boundary; turn/push/channel delivery is not part of that database transaction. See [`cron.md`](cron.md) for the full delivery contract.

### Background jobs

`Session::can_host_background_jobs` determines whether the session can host detached `Bash` commands and subagents. How the result returns depends on the parent.

- A [Worker root](#native-worker) can start jobs when Work permissions allow. The Worker reviews results in its current Turn before reporting.
- A top-level `TriggerSource::User` session receives results through its actor in a notification turn.
- So does a **recurring cron fire's own conversation** (`TriggerSource::is_cron_conversation`): it is listed, replyable, pushable, and its actor is registered with the supervisor exactly so a reply reaches it (see [`cron.md`](cron.md)). The fire's own turn may start work in the background on purpose (`background` / `group`): it reports what it has, ends, and the analysed result arrives as a follow-up. A call in that turn that merely overruns its `timeout_ms` is killed instead (`ToolContext::overrun_to_background` is `false` for a `TurnInputKind::Cron` turn), so a fire never pushes "results will follow" for work it did not choose to background. The actor hands the fire's turn (and its report's) a `runtime::cron_report_turn::CronReportTurn` — the `report_nothing` silence handle plus a record the agent loop appends every hand-over to as it happens, so a turn that then fails still accounts for its work; no other turn gets one. After the fire turn the actor stores the recorded handles as `BackgroundNotificationState::cron_report_handles` (see [`cron.md`](cron.md) for the full rules). A batch carrying only those handles is the fire's report: it may be silenced with `report_nothing`, does not stream, un-hides the conversation, pushes through a zero-inference `CronNotification` turn completed on the reply row (background notification turns themselves never push), and, if its review keeps failing, ends in a framed failure notice rather than silence. A batch with work a user started by replying reports like any chat's. A fire whose reply is blank but that started background work reports "results will follow" instead of "produced no output".
- A **one-shot** fire's workspace is invisible and deliberately unregistered, a **subagent** session's turn ends with the child, and a card's run has nowhere to notify; all three are out and keep kill-on-timeout.

The session's eligibility stays fixed across turns. `ToolSchemaContext::background_eligible` keeps the background options in the tool schemas stable for prompt caching. A notification turn stays eligible, so the agent reacting to one job may dispatch the next.

[`baybo_tools::background::run`](tools.md#background-jobs-as-a-capability) reads `ToolContext::background_eligible`. `spawn_subagent` forwards the same bit on `SubagentParentContext`. `runtime::background_jobs::BackgroundJobManager` registers each job by handle in the supervisor. The escort routes `BackgroundJobFinished` to a parent actor or queues the result in the Work execution scope. `JobList` and `JobStop` use the shared registry to manage existing jobs.

### Background-result notifications

For Chat and recurring cron conversations, detached subagents and detached `Bash` commands share the durable notification pipeline in `actor/background_notification.rs`. `SessionState::background_notifications` holds grouped results waiting on a barrier, completed results buffered before transcript commit, and one active transcript-backed delivery ledger. The active delivery and freshly buffered results may coexist. The older batch always settles first.

Detached command escorts also select the process-wide shutdown token. Shutdown kills the child and clears its process registry and ledger without publishing `BackgroundJobFinished`; partial stdout/stderr remains available for inspection. A command terminated because Baybo is stopping is not reported as a task failure and never enters the durable notification aggregate.

Delivery is append-first and forward-only. For each batch the actor first records a deterministic acknowledgement saying the background work finished — on the **control-event** plane, and carrying **no result content**; it then persists the hidden `<background_results>` prompt under a separate deterministic source-event key. A multi-result prompt requires one numbered verbatim-task heading per result, and every successful reply that settles the batch — proactive or an intervening user turn — audits those headings before clearing the ledger. Missing indices are logged without the task labels, which may contain sensitive command arguments; the audit is observation-only and does not change settlement. Each result body in that prompt is capped at `MAX_TOOL_OUTPUT_BYTES` — the same budget the identical report would have kept had the job returned as a foreground tool result — with the per-turn total bounded by `MAX_BATCH_BYTES` and split evenly across a batch. Anything cut names the absolute path that holds the rest (the child's virtual transcript, or the command's output file), because a cut that only says "truncated" sends the parent to re-run work that is already in the store. Once the delivery ledger is durable, the parent runs a normal streaming turn: `Reasoning`, tool progress, and `AnswerDelta` events are visible before the canonical final `Message`. Failed turns retain their transcript rows and retry from the ledger on a timed exponential backoff; compaction re-anchors have their own deterministic operation key, so a crash replay recovers the prior ordinal instead of duplicating the hidden prompt. The retry cue — the synthetic user-role tail that keeps a request from ending on a cancelled attempt's assistant salvage (provider prefill, which Anthropic rejects with extended thinking on) — is **not** a transcript row: it is a request-time suffix applied only while the tail is actually an assistant row, so it is recomputed per request (a persisted, attempt-keyed cue was a no-op on the exact crash-replay it had to survive) and rides the trace marker so replay matches what the model saw. Successful user turns can settle an open delivery passively, and the attempt cap also degrades to passive delivery because the prompt remains durable. Actor eviction preserves every stage in the session row. See [`docs/background-notifications.md`](../background-notifications.md) for the complete intake, grouping, scheduling, persistence, retry, `/stop`, compaction, and crash contract.

The per-session mailbox is a **priority queue** (`mailbox::channel`): `UserInput`/trigger > `BackgroundJobFinished` / `BackgroundJobStopped` / `BackgroundJobLost` / `CronBackgroundWorkLost` / `CronResultReady` > `ActorStop`. A rapid burst of `UserInput`s coalesces into one turn; a leading `/command` is a hard boundary.

**Mid-turn user interjection (steering).** A message the user sends *while a `UserChat` turn is running* is injected into that turn at the next tool boundary — drained from the mailbox at the top of each loop iteration after the first (before `compress_if_needed`, never mid-call), framed with a `<user_interjection>` steering envelope, and appended before the next LLM call. The loop reaches the mailbox through the `runtime::agent_loop::InterjectionSource` seam, which `AgentActor` implements over its `MailboxReceiver` (`MailboxInterjections`) using `MailboxReceiver::try_recv_if` to pop only the leading run of **non-slash** `UserInput`s — a queued slash command / `BackgroundJobFinished` / `ActorStop` stops the drain and is left for normal dispatch. Only `handle_merged_user_turn` (the non-slash user path) passes the source; cron / subagent-spawned / `/skill` / notification turns pass `None`. Each drained message is persisted as a faithful `MessageSource::UserInterjection` row (a clean user bubble — `from_user()` is true for it); the envelope is applied **wire-only** in `ContextManager::messages_for_llm` (`frame_interjections`, re-derived each call so it survives compaction). Non-preemptive: the in-flight tool/LLM call is never cancelled (`/stop` remains the only hard interrupt), and a message that never reaches a tool boundary (e.g. the turn ends with a `Final` response, or iteration 1 produced no tool calls) falls through to the next turn. See `docs/mid-turn-user-interjection.md`.

**`/stop`** is an out-of-band control command recognised in `Router::handle_incoming` (not the actor — a busy actor can't read its mailbox to preempt its own turn; the `@BotName` group-command suffix is stripped, mirroring the gateway slash parser). It cancels the session's in-flight turn + every in-flight subagent (foreground via turn lineage `TurnLifecycle::list_children`, background via the supervisor's `in_flight_background_jobs` registry, keyed by handle — subagents and detached commands alike). Background jobs are stopped by **cancelling the job's `CancellationToken`** — stored in the registry at hand-over, so this works even in the window *before* a child's turn row exists (a turn-store lookup would miss it and let it run on); a job that runs in its own session (a subagent) also has that session's turn cancelled `UserStopped` best-effort for audit when the row exists. Draining the registry doubles as the suppress signal: a cancelled job's escort sees its entry gone and drops its delivery, so a stopped result can't repopulate the buffer; it sends the parent `AgentMessage::BackgroundJobStopped` instead, so a recurring cron fire stops waiting on that job's report (see [`cron.md`](cron.md)). `/stop` stops only what's **running** — it deliberately leaves `session.state.background_notifications` and any queued `BackgroundJobFinished` alone, so results from subagents that already *completed* still report normally once the cancelled turn returns. The ack lists each cancelled (running) background task by type + summary. `/stop` is published in every surface's slash list (gateway `MANIFEST`, web `/chat/slash-manifest`, TUI `commands()`) but `PassThrough` at each edge — execution is central.

**Where a cancel actually lands.** The iteration boundary is a backstop, not the only observation point. `AgentLoop` observes the turn's cancel token at three places, and the middle one is what makes `/stop` land in seconds:

1. **During the LLM call** — `call_llm` `select!`s the non-streaming `chat()` against the token and threads it into `chat_streaming`, preserving partial text and completed thinking before returning `TurnCancelled`.
2. **During the tool batch** — the batch is *raced* against the token rather than awaited to completion. The dispatched calls go into a `FuturesUnordered` drained under a `biased` `select!` whose stream arm is polled first, so every result already returned is kept; when the token trips, the remaining futures are dropped, which is what actually unblocks (a Rust future cancels on drop). This matters because most tools do **not** watch `ctx.cancellation_token` — only `Bash`, `Grep` and `WebFetch` do — so an MCP call or a `spawn_subagent` would otherwise hold the whole turn until its own timeout.
3. **At the iteration boundary** — the pre-existing check, which still catches the orchestration-layer wait windows.

Every call abandoned by (2) still gets a synthetic `tool_result` (`baybo_context::prompts::cancelled_turn::TOOL_RESULT_BODY`) appended in declaration order, because the assistant row carrying its `tool_use` was already persisted and a provider rejects a dangling id outright. `transcript_repair::repair_tool_pairing` only runs on cold hydration, so leaving the hole would wedge the live in-memory window for the life of the actor. The fill is deliberately weaker than the crash fill: a cancelled call's side effects may or may not have landed, and it is told so. A cancel that arrives between the LLM returning and dispatch bails *before* the assistant row is appended, so no `tool_use` is ever persisted for a batch that will not run; a final answer that beat the cancel is still delivered, and the prose the model wrote alongside the undispatched calls is salvaged through the same `salvage_partial_blocks` → `persist_cancelled_partial` pair (1) uses, so the work block does not empty itself depending on which microsecond the cancel landed. Grants from calls that did complete are flushed into `SessionState::approved_resources` either way, and the unwind returns `Err` through `with_step`, which carries the turn's token and therefore closes the step as `Cancelled` rather than `Failed`.

**The dropped futures in (2) still close their trace spans.** `ToolExecutor` opens the tool span before it does anything else, so a dropped call has a `Pending` row with `ended_at = NULL` already persisted — and nothing else would ever revisit it: `recovery` reaches pending spans only under a step that is itself *unfinished*, while the step around this batch closes normally on the same unwind. `runtime::scope::with_span` therefore carries a Drop guard (`SpanCloseOnDrop`) that closes the row as `Cancelled { reason }` from a spawned task when the guarded future is dropped instead of returning. Steps and turns need no such guard: dropping them leaves a non-terminal row, which is precisely what the boot sweep looks for.

**Residual:** dropping a `spawn_subagent` future stops the parent *waiting*, not the child *running*. `Router::handle_stop` cancels in-flight subagents separately (turn lineage + the background registry), so the user-facing `/stop` path is covered; a cancel from any other source (idle reaper, shutdown) leaves the child to finish.

**Non-obvious scheduling invariants (don't revert on intuition):**

- `ActorStop` is the **lowest** priority, not the highest — so cron's back-to-back `CronTrigger`→stop FIFO holds and a reaper stop never jumps ahead of a just-delivered `BackgroundJobFinished`. "Stop now" is `/stop`'s cancel path, never a mailbox tier.
- Automatic priority is **queue-ordering only, non-preemptive** — a running turn is never interrupted by a higher-priority arrival; `/stop` is the only explicit preemption.
- The notification framing lives in **per-turn content, never the system prompt** — moving it would change the cached prefix and break the prompt cache. This is why the turn reuses the exact main-path system prompt + toolset.
- There is **no `<no_output/>` sentinel** — the model isn't told it may stay silent; an empty analysed report is simply not sent after the already-delivered completion reply.
- UserInput coalescing has **no debounce timer** (drains already-queued only — it does not batch rapid sends to an idle actor); every leading-slash message is a hard merge boundary, not just `/compact`.
- **No cron-vs-`BackgroundJobFinished` priority rule** — a cron session is one-shot and unregistered, so `BackgroundJobFinished` never reaches it.

### Conversation title

A fresh top-level user session gets a short **conversation title** summarizing the user's opening message — its first question, joined by the images sent with it when the lite model can see them — the label the web chat renders in its header + sidebar row. `AgentLoop::maybe_generate_title` fires at the **start** of `run_inner` (right after the system prompt is seeded, before the first LLM call) and, when the gate holds, `tokio::spawn`s a **detached, fire-and-forget** pass — so the title is derived **concurrently with the turn's own answer** (it depends only on the opening message, already in context, not on the reply) and the user's reply never blocks on it. The pass is **not a turn of its own**: it records a `StepKind::TitleGeneration` step + `LlmCall` span (a second one when the text-only fallback below fires) **under the triggering turn's own row** (`current_turn_id`), so cost + trace attribute to that turn — exactly like the progress observer. It rides the **turn's `cancel_token`** (a `/stop` closes the title step as `Cancelled` cleanly via `with_step`; a normally-completed turn leaves the token untripped so the pass finishes even if it briefly outlives the reply — the title is cosmetic and self-heals on a later turn, so unlike the background-summary pass it needs no reap-surviving token). It runs `runtime::title::TitleRunner` (a lean sibling of the progress observer: `CallReason::Title`, no tools, over a fresh prompt built by `baybo_context::prompts::title` plus the opener's image blocks — it does **not** read the turn context), sanitizes the reply into a short title, persists it via the `Session.title` flat column (`SessionManager::set_title_if_absent` — a targeted `UPDATE … WHERE title IS NULL` that survives a concurrent `touch`, like `hidden`/`pinned`/`folder_id`), and, **only when that write actually landed**, notifies the loop's `SessionTitleSink` so the display surface can broadcast it live.

Gate (all must hold): the turn is `UserChat`; a `SessionTitleSink` is wired (the "a live title surface exists" signal — present in the running gateway, `None` headless and by default in tests, so titles are generated only where something renders them, and existing e2e turns don't pay for or race against a title pass — the integration harness opts in with `with_title_sink`); the session is a top-level user session (`TriggerSource::User`, no lineage — cron / subagent skipped); it has no title yet (`session.title.is_none()`); this actor hasn't already attempted one (`title_generation` handle present, the per-actor-lifetime guard); and the transcript has an opener to title from (below). That `session.title.is_none()` arm is only a **pre-filter**, not the guard: it reads the actor's long-lived `Session` snapshot, which a rename (a targeted column UPDATE issued by the gateway) never refreshes, and it is evaluated seconds before the pass writes. The authoritative guard is the conditional write itself — `set_title_if_absent` — which is why a user who renames a brand-new conversation mid-turn keeps their name, and why no generated title is broadcast in that case. Losing that race costs one lite-model call and nothing else. `SessionManager::set_title` (unconditional) is reserved for the user-initiated rename path, so no machine writer can overwrite a title anywhere in the workspace.

Note that patch delivery carries no version or sequence, so in the microseconds-wide interleaving where the auto write commits, a rename commits, and only then the auto broadcast is sent, a peer tab can briefly show the generated title while the database holds the user's. It heals on that tab's next list read (reconnect, `Gap`, or refetch); the durable value is never wrong.

The title input is the **seed** (`runtime::title::TitleSeed::from_transcript`), read only off genuine `MessageSource::User` rows — agent-injected rows (a tool's screenshot follow-up included) and interjections never count:

- **Text** — the first user row that carries text, truncated to `TITLE_QUESTION_MAX_CHARS`. Until one exists there is no seed, and the session stays untitled for a later turn to pick up. **An image never titles on its own**, even on a vision model: the question that follows a picture is what says what the user wants, in the user's own language, and a title is written only once — titling the picture alone would lock in a guess (in whatever language the image's text is) before that question arrives.
- **Images** — only the ones the lite client would hand the model as a picture: `BillableLlm::delivers_image_block`, the LLM crate's metadata-only answer to the gates delivery applies (vision, a png / jpeg / webp image, and dimensions recorded at ingest that its provider prices under the ceiling — see [llm.md](llm.md)). So a text-only model gets none, and — short of the blob fetch itself failing — the title model never reads an `[image: … blob_id=…]` stub. They come from the user's rows up to and including that text row, capped at `TITLE_MAX_IMAGES`, so a picture sent uncaptioned before the question — WeChat has no captions, so the picture is answered as a turn of its own and the question comes next — still rides along with it. Images sent *after* the first question are left out. They ride the title request's single user message **after** the prompt.
- **Fallback** — a call with images that still fails (a text-only endpoint whose `supports_vision` is a guess rejects them at the API) is retried once, in the same step, on the text alone, unless the turn was stopped. Images can therefore make a title better but never cost one: the per-actor guard would otherwise leave the session untitled until the actor restarts.

`File` blocks — including an image a channel delivered as a document, e.g. an uncompressed Telegram photo — are never part of the seed. The main turn doesn't see those as images either.

The sink is channel-agnostic: the gateway's `SessionTitleBroadcaster` (in `crates/gateway/src/channel/session_title.rs`, a sibling of the `SessionPulse` activity broadcaster) implements it by broadcasting a `Frame::SessionUpdated { patch.title }` on **every installed Subscribed channel** (web `http`, the iOS app, …) — the same channel-wide patch the pin / hide / folder mutations use — so whichever surface owns the session converges without a list refetch (non-Subscribed channels like Telegram have no patch surface and are skipped); the assembly layer (`crates/baybo/src/runtime.rs`) only constructs it and wires it into each actor's `AgentLoop`. See [`docs/web-chat.md`](../web-chat.md) → *Rename* for the client render (title → `last_user_text` → placeholder) and for the user-facing rename (`PUT /v1/chat/sessions/{session_id}/title`).

### LLM-invocable cron tools

`baybo_cron::tools::agent_tools` returns `CronCreateTool`, `CronUpdateTool`, `CronDeleteTool`, `CronPauseTool`, `CronResumeTool`, and `CronListTool` — `Tool` trait implementations that let the LLM schedule, edit, pause, resume, cancel and inspect cron jobs mid-conversation. They live in `baybo-cron::tools` (not `baybo-tools`) because they hold `Arc<CronScheduler>`, and `baybo-tools` cannot depend on `baybo-cron` without creating a cycle. `crates/baybo/src/runtime.rs` registers them after the scheduler is constructed.

### Startup recovery

On boot, `baybo_agent::recovery::TurnRecovery::on_startup` closes
half-open trace rows and cancels non-terminal turns left by a prior process death
as `SystemCrash`. It also closes half-open detached trace rows under terminal
turns (for example a title-generation step that outlived its turn) without
changing that terminal turn.

`AgentSupervisor` holds the recovery instance used at boot and tracks routed
and one-shot actor tasks through exit. When an actor panics, its runner calls
`TurnRecovery::on_actor_panic` for all non-terminal turns in that session.
If recovery cancels any turns,
the runner sends a crash notice. The projector publishes the TurnState inactive
edge from the turn lifecycle event.

The transcript side of a crash heals lazily at hydration, not at boot: a death
mid-tool-batch persists an assistant row whose `ToolUse` ids have no
`ToolResult` (the loop appends results per call as they complete), and strict
providers reject any request built from that shape. When the actor is next
rebuilt, `ContextManager::restore_from_store` runs
`baybo-context`'s `transcript_repair::repair_tool_pairing`: dangling ids get a
persisted synthetic "interrupted" `ToolResult` (append-only), and displaced
result rows are repositioned adjacent to their issuing assistant row in the
in-memory window. The reverse crash tear is also contained: an orphan or
duplicate `ToolResult` is quarantined from that provider-facing window and
logged with its call id, while its durable transcript row remains untouched.
The streaming twin of the dangling-use guard is
`salvage_partial_blocks`, which drops streamed-but-undispatched `ToolUse` on
mid-stream cancel so the dangling row is never persisted in the first place.

A `ToolUse` parked on a human ask is the one dangling id hydration leaves
alone: `AgentLoop::restore_transcript_from_store` reads
`HumanAskManager::unapplied_tool_use_ids` from the ledger and passes the set
to `ContextManager::restore_from_store`, and `repair_tool_pairing` does not fill
those ids, so the real result can land adjacent later.

### Unapplied asks: the turn prelude and the Resume door

Each actor entry point for an existing transcript obtains a `SettledTranscript`
through `VolatileResources::settle_unapplied_asks` (`actor/asks.rs`).
The handle borrows the loop exclusively and exposes the input appends and
manual compaction. The entry points are `handle_user_input`,
`handle_merged_user_turn`, `dispatch_issue_run` (before `append_issue_brief`),
`dispatch_cron_prompt` (before `append_cron_fire`), the background-notification
delivery (before `append_background_notification_prompt_once`, on both the
fresh and the retry stage), `/compact` (before `compact_now`) and
`publish_cron_notification` (an assistant row after a dangling `tool_use`
wedges the transcript just as a user row does). When the ledger has no
unapplied ask for the session it returns without opening a turn; otherwise it
runs a `TurnInput::AskSettlement` turn in `AgentLoop::settle_before_append`, whose
whole body is `AgentLoop::settle_unapplied_asks`
(`runtime/agent_loop/settle.rs`). The settlement asks
`HumanAskManager::settle_unapplied` and appends one result per `SettledAsk`
(stamping it applied only after the append),
through the same `append_executed_tool` post-processing the batch uses: a
`ToolError::Denied` with `refusal_reason(Abandoned | Answered | Policy)` and
`ToolResultMeta { approval: Some(Deny) }` for a refused approval, the
`baybo_human_ask::result` envelope for a question, and for an approved call
`mark_applied` **first**, then a re-execution under a fresh `LlmIteration`
step with `ToolExecutor::execute(…, PreExecuteGate::PreDecided { decision, phase, accesses })`, so
the original resources must still cover the current request before execution (`ApproveAlways` still seeds cacheable grants). A changed request fails closed and tells the model to retry for a new approval. The
`resumed_turn_id` is the ask row's own `turn_id`.

`RouterResumeSink` (`runtime::asks`) is the manager's `ResumeSink`: a sender
on a dedicated `ResumeRequest` channel (`RouterResumeSink::channel()`, built in
`build_managers`; the receiver rides `ManagerGraph` to `wire_router` and into
`RouterConfig::ask_resume_rx`, like `issue_run_rx`). The router's
`handle_resume_ask` asks `resume_message(session, req)` — `None` for an issue
session, whose run applies the answer — and routes the result
like `route_one_to_actor`, through `resolve_spawn_pins`, as
`AgentMessage::ResumeAsk { ask_id }` at `Trigger` priority.
`handle_resume_ask` returns when the row is already applied (a door got there
first), not resolved, or while the row's turn still has another pending
resumable ask — one question, `HumanAskManager::resume_ready`; otherwise it runs
`run_agent_loop(TurnInput::Resume)`, whose `run_inner` settles before the
first LLM iteration and carries on, and sends the reply with
`send_user_reply`. The router's `handle_resume_ask` stamps the session active
first, as a user message would: the resumed session is otherwise still idle
to the reaper.

The idle reaper asks `LivePendingAsks::actor_stop_cost` (`AgentSupervisor::new`
takes the manager as that probe). A turn parked only on resumable asks, with
no other call of its batch still executing (`RunningCalls`, counted by the
loop), is
ended through its release token (`AgentSupervisor::release_parked_turn`) and
the actor stopped; its answer later resumes the session through the Resume
door. A turn parked on a during-execute approval keeps its actor warm. See
"Idle reaper" in [`human-ask.md`](human-ask.md).

### Router's upstream responsibilities

Before a message enters an actor, Router completes: session identification/creation, user-level rate limiting, quota check via `CostManager::check`, select/create target `AgentActor`.

The issue router hands [settlement](project.md#the-run-ledger) to Project.
Project checks existing execution evidence before dispatch. The router
repeats the same `RunRecovery::lookup` before opening a session on
redelivery. Both use the newest Turn matching the stored session and exact
run ID. A final result carries the original `briefed_at` into queued
settlement. An active or unreadable Turn prevents another worker.
`SystemCrash` and `ParentCancelled` allow normal resumption.

Live lifecycle events identify a session and input kind. The waiter verifies
the persisted run ID before accepting an edge. If the actor exits and the
Turn cannot be read, the waiter leaves the row for boot recovery. A
successful read with no matching execution still permits the existing
actor-exit diagnosis. Failed settlement writes retain the result and brief
time and use Project's retry loop outside the driver lock.

### SuperAgentSession Actor

The [session inbox](super-agent.md#superagentsession-inbox) sends accepted
inputs and Work notifications through the supervisor in event log order.
SuperAgentSession and ordinary Chat share
[`AgentActor::run`](../../crates/agent/src/actor/mod.rs) for transcript
restoration, mailbox reads, cancellation and shutdown. Both an explicit
stop and a mailbox disconnect cancel the actor's child tokens on exit.
A failed transcript load stops the Actor before its first dispatch. The
inbox receives no confirmation and retries the same event on a fresh Actor.
Worker execution propagates the same error before appending its brief.
`AgentMessage::allowed_for` checks the session trigger before input
coalescing. This session accepts only `AppendToSuperAgentTranscript`,
`RequestSuperAgentDecision` and `ActorStop`. Ordinary Chat input cannot bypass intake.

For [`AppendToSuperAgentTranscript`](../../crates/agent/src/actor/super_agent_session.rs),
the Actor verifies the owner and destination, looks up the source
event ID before reading material, and appends directly to the transcript.
For a new conversation, the AgentLoop [seeds its context](context.md#superagentsession-transcript)
before the first message. Hidden prompt rows never trigger activity hints or push.
The runtime supplies a `SuperAgentSessionInputReader` to the inbox. The
Actor verifies that the returned receipt matches the accepted event,
including the client key, destination, owner and event ID. Owner text uses the
`super_agent_input` source and remains literal. Direct answers use
`super_agent_reply` and Work notices use `work_notification`. Appending opens no Turn. SessionManager owns binding, intake reads user material, and
the Super Agent domain resolves notification eligibility and question text.
The Actor holds an owner-scoped result reader bound to the running
scheduler and uses its existing AgentLoop security gateway.

Gateway and the Actor reject direct Chat input. The
[foreground dispatcher](super-agent.md#foreground-routing) sends
`RequestSuperAgentDecision` with a bounded snapshot only after the owner
row commits. The Actor verifies the owner
and builds an [AgentLoop call](../../crates/agent/src/runtime/agent_loop/route.rs)
with its selected model, reasoning effort, security gateway, cost attribution,
recorder, lifecycle and child cancellation token. The dispatcher owns the
future. The mailbox remains available during the 12-second model budget.
One attempt has one billed call, no tools, no approvals and no transcript
write. Shutdown cancels the call and drains the Turn. If the terminal
write fails after local execution, the dispatcher keeps the admitted
Turn specification across scans. It verifies identity and exit before
recovering the Turn. An untracked row alone cannot authorize recovery.
Decisions and delivery progress recover independently.

Each new inbox message triggers an owner-channel activity hint. Only new assistant
rows publish their ordinal to the [push task](gateway.md#read-only-superagentsession).
The Actor confirms the write or durable suppression through the one-shot
reply. Closing the mailbox releases queued replies so the inbox can retry.
A crash after commit can lose a wake-up. Recovery finds the original row
without another broadcast or push.

### Actor-side slash commands

`AgentActor::handle_user_input` inspects the leading text block of every inbound `IncomingMessage` for control slash commands before routing into `run_agent_loop`. Today the only one is `/compact`, which calls `SettledTranscript::compact_now` — the method mints a turn (matching the session's trigger kind), drives `ContextManager::force_compress` via the same `CompressionRunner` the iteration-top path uses, and returns a `CompactionNotice` (severity + text). The actor wraps it as `AgentEvent::Notice` rather than `Message` so the response renders out-of-band and stays out of the assistant transcript (the user typed a control command, not a question). The severity travels with the text because one outcome is not a confirmation: a summariser failure comes back `Warn` — nothing was compacted, and nothing was dropped to fake it — and is persisted as a `notice_warn` control event so a reload still shows it as a warning. Trailing arguments are ignored; matching is case-insensitive on the command token. Sidecar channels learn the command via the gateway slash manifest (`crates/gateway/src/channel/slash.rs::manifest`), but the gateway dispatcher passes it through unchanged — only `/new` needs server-side state.

### Per-session model selection

A **conversation** can pin its own `baybo.json` LLM entry via `session.state.last_llm` (`None` ⇒ follow `default-llm`, so an un-switched session keeps tracking global default changes). A card's run session cannot — `TriggerSource::can_pin_its_own_llm` is false for `Issue`, and both ends honour it: `resolve_spawn_pins` returns the bound agent's profile pin whole without reading the column, and the `PUT` below refuses to write one. A run therefore starts on whatever its agent's profile says at the moment it spawns; see [`agent-profiles.md`](agent-profiles.md). The pin flows into the loop's `initial_llm`: at a cold spawn / post-eviction hydration, `Router::handle_incoming` reads `session.state.last_llm` and passes it to the actor spawner; for a **live** actor, `AgentMessage::SetModel { llm }` (Trigger-tier, so it lands at a turn boundary — never mid-turn) re-pins the loop in place via `AgentLoop::set_initial_llm`. Either way the swap takes effect on the **next** turn: `AgentLoop::refresh_active_llm` re-resolves `initial_llm` against the hot-swappable `LlmClientPool` at the top of every turn — the same hook that absorbs config hot-reloads — swapping the client and context-window budget when the resolved entry changes. A stranded pin (entry later removed from config) degrades safely: `LlmClientPool::resolve` falls back to the default with a `warn!`.

Persistence and the live re-pin are deliberately **split** to avoid a lost-update race. `last_llm` is a **flat `sessions` column**, not a JSON-blob field — exactly like `hidden` — written only by the targeted `SessionStore::set_last_llm` and omitted from `save`'s `DO UPDATE`, so a concurrent `touch` (which is a full-blob `get` + `save` fired on every inbound message) can't clobber it; `get` patches `Session.state.last_llm` from the column on read. The chat `PUT /v1/chat/sessions/{id}/model` refuses a session that may not carry a pin (400; a card's run session reaches the handler because it lives on the owner channel like any conversation, so the scope check alone does not stop it), validates the name against the pool, then (1) **persists** via `set_last_llm` synchronously — authoritative for any later spawn, and a storage failure surfaces as an error rather than a false 200 — and (2) routes `SetModel` to re-pin the live actor **in memory only** (the gateway holds an `AgentSupervisor` clone for this reach-the-live-actor hop, the same way `/stop` reaches one). `SetModel` does not itself persist. In-process subagents get a per-call `LlmPin`. The spawner resolves [the requested model, provider, entry or profile default](subagent.md#spawn_subagent-is-a-blocking-dispatch-tool) against the live pool and validates the model and effort before creating the child. A resume uses the options on that invocation.

### Timeouts and time limits

Consolidated reference for every time bound a turn can hit. Two structural facts come first, because they explain why most of the table is about tools and subprocesses rather than the loop itself:

- **A turn is bounded by step count, not a wall clock.** `agent.max_iterations` (default 1000, range 1–1000; `AgentConfig` in `baybo-config`, enforced in `config/src/validate.rs`) caps how many LLM↔tool iterations one turn may run. Cancellation is cooperative and observed inside the LLM call, inside the tool batch, and at the iteration boundary (`/stop` is the only hard interrupt — see *Where a cancel actually lands* above) — there is no per-turn timer. At 1000 this is a runaway-cost backstop, not a loop detector: a turn can churn for dozens of iterations well inside it (see *No-progress detection* below).
- **The main LLM chat call has no Baybo-imposed wall-clock timeout.** The shared reqwest client (`baybo_security::http::client`) sets no `.timeout()`, so a `chat` / `chat_stream` call is bounded only by the provider/transport. Transient failures (5xx/408/429, connect/transport flake) are absorbed by the retry loop below, not by a deadline.

**LLM retry** — `ErrorHandler::default` in `runtime/error_recovery.rs`, wrapping every model call in `AgentLoop::call_llm`. Exponential backoff, capped; not configurable (hardcoded default).

| Knob | Value |
|------|-------|
| `max_retries` | 10 |
| `backoff_base` | 1s |
| `backoff_max` | 30s |

Backoff sequence is `1, 2, 4, 8, 16, 30, 30, 30, 30, 30` s — worst case ≈ 3 min of waiting before the call gives up. Only `LlmError::is_retriable()` errors (transient) and raw `io::Error` retry; config / model-shape errors surface immediately, and so does a provider 4xx other than 408/429 (`BadRequest` / `Auth`) — including one rig reports without a typed status, such as Gemini's `400 INVALID_ARGUMENT` (classification in [`llm.md`](llm.md#error-handling)).

**Tool execution** (`runtime/tool_executor.rs`) — two nested deadlines:

- *Inner* = the tool's own `max_timeout()`, written into `ToolContext::timeout`.
- *Outer* = `ToolContext::timeout + TOOL_DEADLINE_GRACE` (15 s), enforced by a `PausableDeadline` that accrues time only while the call's `ParkGauge` reads zero. `ApprovalHandle` holds the gauge while a mid-execution prompt waits, so a tool parked on a human is never killed; the grace is handoff slack (Bash detaching a timed-out command), not approval time.

Per-tool `max_timeout()`:

| Tool | `max_timeout` | Where |
|------|--------------|-------|
| trait default | 30s | `Tool::max_timeout` in `baybo-tools` (`tools/src/lib.rs`) |
| Bash | 1h | `tools/src/builtin/bash/mod.rs` — per-call `timeout_ms` (2 minutes by default where an overrun moves to the background, 10 where it kills) and the sandbox spawn tighten further |
| WebFetch | 120s | `tools/src/builtin/web_fetch.rs` — connect phase capped at 10s independently |
| Grep / Glob | 60s | `tools/src/builtin/{grep,glob_tool}.rs` |
| attach_file | 60s | `tools/src/builtin/attach_file.rs` |
| Skill read (risk-assessed) | 60s | `skills/src/tools.rs` |
| Skill install pipeline | 120s | `skills/src/tools.rs` |
| MCP tool | 60s | `tools/src/mcp/tool.rs` |
| OpenViking memory store | 120s | `OpenVikingTimeouts::store_max` (default) in `memory/src/backends/openviking.rs` |
| Subagent (in-process) | `TOOL_WAIT_BACKSTOP` = 30 days | `subagent/src/tool.rs` — effectively unbounded; the real bound is the caller's cancel / turn lineage |

**Approval gate** — a resumable tool-approval prompt waits with no timeout until a human answers it or the turn is cancelled (`docs/modules/human-ask.md`); the outer tool deadline pauses while it waits. A non-resumable `DuringExecuteNonResumable` approval alone expires, after `DURING_EXECUTE_APPROVAL_TIMEOUT` (30 min).

**Progress observer** (`runtime/progress_observer.rs`) — out-of-band status emitter for long UserChat turns:

| Const | Value | Meaning |
|-------|-------|---------|
| `OBSERVER_APPEAR_AFTER` | 10s | turn must run this long (and >1 iteration) before the first progress Notice |
| `OBSERVER_MIN_INTERVAL` | 40s | minimum gap between Notices — each is a billed LLM sub-call, so it stays sparse |

The observer fires from the loop's **`Continue` arm only** — after an iteration has resolved as a tool round, never on the one that produced the final answer — so a turn that just ended never spawns a fresh summary. At that point the context is coherent (tool results appended, no dangling `tool_use`) and still reuses that iteration's warm cached prefix. The summary is drained (emitted) at the *next* `Continue`. One residual remains: the last summary, spawned right before an iteration that turns out to be the final answer, can no longer be drained. To avoid that detached call lingering past the reply billed-and-discarded, the observer is bound to a dedicated `observer_cancel` child token (not the turn token): a drop guard trips it on **every** `run_inner` exit (Final / max-iter / error), and it inherits `/stop`; the observer's LLM call `select!`s on it, so an undrainable (or `/stop`-ed) summary aborts and closes its step as `Cancelled` instead of being `abort()`-ed (which would leak a `Pending` step). A summary that already finished before the turn ended is simply dropped.

**External CLI subagents** (`external_agent/*`, claude/codex) — opaque subprocesses, so they get real wall-clock guards:

Both CLIs are spawned through the runtime's `ProcessManager`. Cancellation,
timeout, stream EOF, task drop, process-wide shutdown, and crash recovery all
reap the full CLI process tree rather than only the direct `claude`/`codex`
process.

| Const | Value | Meaning |
|-------|-------|---------|
| `EXTERNAL_SUBAGENT_TIMEOUT` | 8h | **idle** safety timeout; resets on every output line, kills only a silent/hung process |
| `VERSION_CHECK_TIMEOUT` | 5s | `--version` probe (`probe.rs`) |
| `KILL_GRACE` | 3s | SIGTERM→SIGKILL grace; `probe.rs` also waits `timeout(2s, child.wait())` for a graceful exit first |

**Actor lifecycle** (around the loop, not inside a turn):

| Const | Value | Meaning |
|-------|-------|---------|
| `REAP_INTERVAL` (`actor/supervisor.rs`) | 5 min | idle-reaper tick |
| `idle_timeout()` (`actor/supervisor.rs`) | 30 min | drop the in-memory actor after this much idle; the session row is never touched (see CLAUDE.md, "Session data is core data") |
| `RETRY_INITIAL_BACKOFF` (`actor/background_notification.rs`) | 60s | background-result notification retry, initial |
| `RETRY_MAX_BACKOFF` (`actor/background_notification.rs`) | 300s | …capped at |

Router-level user rate limiting (`actor/router`) uses a sliding window (default 60s) — a time *window*, not a timeout.

### No-progress detection

`runtime/progress_ledger.rs` owns the loop's one `TurnProgressMonitor` and its two internal detectors. `FileMutationLedger` keeps a per-turn record of every `Edit` / `Write`, and tells the model when a turn's edits have stopped going anywhere. It exists because nothing else in the loop could: `max_iterations` is a cost backstop at 1000, `error_recovery` only classifies LLM/IO errors, the progress observer never writes back into the turn, and a denied tool call leaves no state the loop can reason over — so a turn could edit one file five times, net zero, and no part of the runtime would notice.

`ToolFailureDetector` covers every non-file tool. Three consecutive calls of
the same tool returning the exact same error fingerprint mount one transient
observation telling the model to name what cause the next call changes, choose
another route, or report the blocker. A success, another tool, a file-tool
call, or a different error resets the streak. Only a hash is retained, never
the error text; the latest full tool result is already adjacent in context.
File tools route to `FileMutationLedger`, whose state-transition verdict is
more useful than a generic error repeat. Both detectors share the monitor's
single record call and turn-boundary reset, but keep separate evidence and
reset rules.

**What it compares.** Not file contents — `Edit` rejects `old_string == new_string`, so every applied edit changes the bytes, and `FileFingerprint` carries an mtime, so it moves even when the content comes back. What identifies churn is the *sequence of state transitions*: an `Edit` names both endpoints of its own transition, so an edit whose `new_string` reproduces an earlier edit's `old_string` has undone that edit. A `Write` names only its result, so results are compared to results. Only the two hashes are kept, never the payloads.

**Detection is not reporting.** A repeat or a revisit is a *churn signal*; nothing is said until a file has produced three. One is not evidence of a loop — undoing an edit you just made is a normal way to explore, and a lone A→B→A is indistinguishable from a flag toggled on to test and back off. The incident this was built from reached three on its fifth edit, one edit before the user asked what was going on.

Signals need not be consecutive — a short burst of work between two of them is still one file the turn is failing to move — but **three consecutive advancing edits clear the count**. Without that decay, two stray signals in iteration 3 would still be sitting there in iteration 400 waiting to convict an unrelated third. A refusal breaks the run without earning decay: it is not progress. The decay threshold cannot drop to one without losing the founding case, which had a single genuinely-new edit between its second and third signals; tests pin it from both sides.

| Signal / verdict | Recognised when |
|---|---|
| `AttemptRepeated` | The exact same transition is submitted again — including a denied call resubmitted verbatim. |
| `StateRevisited` | An applied mutation puts the file back in a state it already held this turn. |
| `Futile` | Three consecutive attempts on one file were all refused or failed. Counts its own consecutive run, independent of the churn threshold. |

The reported verdict names whichever signal crossed the threshold, so the observation describes what just happened rather than the accumulated total. At most one observation per file per turn.

**It injects, it does not stop.** The verdict renders (`baybo_context::prompts::no_progress`) into a transient tail row via `ContextManager::set_progress_observation`, which rides exactly one request and is then cleared — never persisted, so it cannot replay as history. Injection rather than enforcement because the runtime knows the *fact* (this file is back where it was) but not whether it is a mistake: a flag toggled on to test and off again is indistinguishable. A model reasoning correctly from a missing fact needs the fact, not a killed turn.

**Per-turn, deliberately.** The monitor clears both detectors at the top of
every `run_inner`. "Change that back" is ordinary work when the user asks for
it between turns; it is only churn inside one turn.

Bounded at 128 files × 64 attempts, **least-recently-touched evicted first**. Both numbers are sized against the failure mode rather than against memory — the whole structure is a few hundred KB at pathological worst case, next to an LLM context measured in megabytes — and the eviction order is load-bearing: a turn that sweeps a crate and *then* churns one file is exactly the case worth catching, and insertion-order eviction drops that file's history precisely because it was seen first.

## Constraints

- Top-level assembly module — depends on all business crates
- Keep `AgentActor` thin; prevent it from becoming a God Object
- Set `max_iterations` on the main `run()` loop
- Background notification targets must be explicitly configured

## Collaboration

| Module | Role |
|--------|------|
| `llm` | `AgentLoop` initiates model calls |
| `tools` | `ToolExecutor` executes tools |
| `skills` | `AgentLoop` parses and executes skills |
| `model` | Provides `MessageSource::RecalledMemory` (the framed recall-injection marker); session domain types (`Session`, `User`, `ChannelType`) used by `baybo-session::SessionManager` |
| `memory` | Owns the pluggable `Memory` trait + `NoopMemory` default. The agent loop drives `recall` / `on_turn_complete` for `UserChat` + `Cron` turns; real backends (`mem0`, `openviking`) are built from `config.memory.provider` via `baybo_memory::boot::build_memory_backend`; the runtime wires `None` only when memory is disabled or `provider = noop` |
| `workspace` | Identity files for system prompt |
| `cron` | Owns `CronJob`, `CronExecution`, and `CronScheduler`; agent re-exports `CronScheduler` / `CronTriggerEvent` for assembly-layer wiring |
| `context` | Conversation window and compression |
| `turn` | Owns `Turn`, `TurnStatus`, `TurnInputKind` / `TurnInput` (+ `Turn.origin`), and `TurnLifecycle` (persistence orchestrator + cancellation registry + lifecycle-event bus); the `TurnStore` trait lives in `baybo-store` and this crate owns the `Turn` ↔ `TurnRow` conversions. Agent constructs and shares one `TurnLifecycle` across the loop, router, supervisor, and subagent wait routine |
| `trace` | Owns `Step`, `Span`, `SpanEvent`, `SpanRecorder` (lifecycle facade), and `TraceEventStream` (broadcast bus); the `TraceStore` trait lives in `baybo-store` and this crate owns the row conversions. Agent constructs and shares one `SpanRecorder` per session |
| `query` | Owns `QueryApi` — the read-only analytics facade over session/turn/trace/cost. Agent does not consume `QueryApi` directly; gateway and CLI do |
| `session` | Provides `SessionManager` and its error type (domain types live in `baybo-model`) |
| `security` | Provides crypto primitives, `SecretVault`, `SecretValue`, `LeakDetector`, `PlaceholderMinter`, `InjectionDetector`; `agent::security::SecurityGateway` composes them |
| `channels` | `Channel` handles + `ChannelRegistry`; Router owns the registry for dispatch by `ChannelType` |
| `store` | The ports crate: owns every `*Store` trait contract, the row/DTO types they exchange, and `StorageError`. Agent injects these trait objects |
| `storage` | Provides the sqlite implementations of every `*Store` trait (the contracts all live in `baybo-store`) and bundles them in `Store` for DI |
