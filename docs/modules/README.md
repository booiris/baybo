# Baybo Module Documentation Index

For client guides, testing, operations and planned work, see the
[documentation index](../README.md).

Each document covers: module responsibilities, design decisions, key constraints, and collaboration with other modules.

## Reading Order

Start with the shared types, then follow the feature you are changing.

1. [model.md](model.md) → [config.md](config.md) → [session.md](session.md) → [channels.md](channels.md)
2. [turn.md](turn.md) → [cron.md](cron.md) → [skills.md](skills.md)
3. [llm.md](llm.md) → [security.md](security.md)
4. [process.md](process.md) → [tools.md](tools.md) → [workspace.md](workspace.md) → [subagent.md](subagent.md) → [task.md](task.md) → [human-ask.md](human-ask.md) → [context.md](context.md)
5. [trace.md](trace.md)
6. [storage.md](storage.md) → [janitor.md](janitor.md) → [pairing.md](pairing.md) → [deck.md](deck.md) → [project.md](project.md) → [agent.md](agent.md) → [setup.md](setup.md) → [bootstrap.md](bootstrap.md) → [cli.md](cli.md) → [gateway.md](gateway.md) → [tui.md](tui.md)

## Module Groups

### Foundational Types Layer

- **[model](model.md)** — Shared content primitives (ChatMessage, ContentBlock, Role, BlobRef, MessageMetadata, MessageSource), governance types (TrustLevel, ArtifactSource), and pure-data persistence types (`CronJob` family, `CostRecord`/`CostSummary`/`TimeRange`). No business traits.
- **store** — `baybo-store`: the persistence **ports** crate. Owns the shared `StorageError` and every `*Store` trait contract (`SessionStore`, `SessionFolderStore`, `MessageSearchStore`, `TaskStore`, `TurnStore`, `TraceStore`, `CostStore`, `SecretStore`, `CronStore`, `BlobStore`, `ChannelPairingStore`, `ChannelSessionStore`, `ChannelBotStore`, `DeviceStore`, `SkillRiskStore`, `AgentProfileStore`, `DeckCardStore`, `ProjectStore`, `WorkStore`, `HumanAskStore`) plus the row/DTO types those traits exchange. Depends only on `model`; `baybo-storage` is the sqlite adapter that implements the traits. Session active reads use the narrow `ActiveMessageRow { ordinal, message }`; historical trace reads use `StoredMessage` with supersede and timestamp metadata. `TurnStore` trades in full rows, lightweight headers and conditional updates. `TraceStore` trades in `StepRow`, `SpanRow` and `SpanEventRow` so the trait can sit here as a leaf while the rich `Turn` / `Step` / `Span` types and their state-machine / recorder logic stay in `turn` / `trace`, which own the `to_row` / `from_row` conversions.
- **[Business event log](storage.md#business-event-log)** — `model::event_log` defines `EventFact<E>` and shared identifiers. `store::event_log` defines the `Event` contract and separates scoped `EventReplay` from `EventSubscription`. Domains supply typed payloads. SQLite adapters append within the owning domain transaction.
- **[config](config.md)** — JSON loading, validation and hot reload for `BayboConfig`. See the [configuration reference](config.md) for the top-level fields.

### Ingress and Security Boundary Layer

- **[channels](channels.md)** — In-process channel/connection registry, shared channel-domain message types (`IncomingMessage`, `OutgoingMessage`, `AgentEvent`), slash/dashboard trait definitions (`SlashHandler`, `DashboardProvider`, `ViewKind`), and a re-export of the `wire` crate as `baybo_channels::wire`. No built-in adapters — the terminal UI now lives in its own `baybo-tui` crate (see [`tui.md`](./tui.md)).
- **[security](security.md)** — Cryptographic primitives (EncryptionKey, encrypt/decrypt), leak detection (LeakDetector), error types.

### Capability and Governance Layer

- **[process](process.md)** — Unified Unix subprocess ownership: process groups, managed child guards, bounded shutdown, force-exit reaping, and token-validated crash ledgers. Runtime code may not call raw `Command::spawn` outside this crate.
- **[llm](llm.md)** — LLM provider wrapping and response parsing. The Sign in with ChatGPT token-sharing provider (`openai-subscription`: dynamic OAuth registration plus the public Responses API, no API key) is documented in [`llm-openai-subscription.md`](llm-openai-subscription.md).
- **[tools](tools.md)** — Tool abstraction, registration, capability declarations, runtime routing. The `mcp` submodule ships an MCP client (config in `<workspace>/config/.mcp.json`, OAuth via rmcp) that surfaces every server's tools to the agent loop as `<server>/<tool>`; the `McpReconciler` keeps the registry in sync without a gateway restart.
- **[sandbox](sandbox.md)** — OS-native per-invocation isolation for tools declaring `ToolCapability::ExecCommand`. `bwrap` on Linux, `sandbox-exec` on macOS, `docker` as a cross-platform fallback when the native backend is unavailable; the `ToolExecutor` injects a `SandboxAdapter` into `ToolContext.sandbox` when available. If Baybo detects an outer container/sandbox, Bash silently skips the inner sandbox; if no backend is available on a non-container host, Bash warns before running without it. The [Bash policy](../permission.md#execution-model) permits network access and masks sensitive paths.
- **[skills](skills.md)** — Declarative skill definitions, selection, trust tiers, hot reload.
- **[skills-assessor](skills-assessor.md)** — LLM-backed risk classifier for skills. Hashes the skill directory, caches verdicts (`Safe`/`Suspicious`/`Dangerous`) in `SkillRiskStore`, tiers large skills (primary-scope synchronous + full-scope background worker with restart-safe job recovery), and gates skill injection in `AgentLoop` so only `Dangerous` blocks. Kept separate from `skills` so selection stays deterministic and offline-capable.
- **[subagent](subagent.md)** — Typed subagents: the `SubagentProfile` + process-wide `SubagentRegistry`, the per-root fan-out `SubagentDispatchLimiter`, and the `spawn_subagent` tool. Profiles load from `<workspace>/agents/<name>.md` and the profile's system prompt fully replaces the parent's Soul in the spawned child actor. Like `skills`/`cron`, it owns its own `Tool` and depends on `baybo-tools` for the trait. External `claude`/`codex` backends are documented in [`../external-agents.md`](../external-agents.md).
- **[task](task.md)** — The session planning-checklist tools (`TaskCreate`/`TaskGet`/`TaskList`/`TaskUpdate`), modeled on Claude Code's `Task*` and Codex's `update_plan`. Like `cron`/`skills`/`subagent`, it owns its own `Tool` impls over the `TaskStore` trait. The `Task`/`TaskStatus`/`TaskId` value types live in `model`, the `TaskStore` trait in `store`, the sqlite impl over the dedicated `session_tasks` table in `storage`. The agent loop re-injects the list into the model every turn and emits it to the web checklist (`AgentEvent::TaskList` → `Frame::TaskList`). `TaskStop`/`TaskOutput` (the background half) stay stubbed.
- **[human-ask](human-ask.md)** — Durable tool approvals and `AskUser` questions. `HumanAskManager` coordinates the `human_asks` ledger, channel queues and restart recovery. [Web](../web-chat.md#human-asks-tool-approvals--askuser-questions), [terminal](tui.md#askuser-questions) and [iOS](../../app/ios/docs/approvals.md) chat support questions. Only non-resumable approvals raised during execution have a 30-minute deadline.
- **[web-search](web-search.md)** — `baybo-search` provides pluggable Tavily, Brave, and SearXNG search returning ranked links and snippets; page retrieval remains `WebFetch`'s responsibility.
- **[deck](deck.md)** — Agent-authored live cards (`baybo-deck`): bundle validation + staged install behind the dry-run gate, the always-resident **host** bun service runtime (gateway-bundled SDK preamble, universal `ctx`, crash/timeout quarantine — services run on the host, not under `crates/sandbox`), and the `DeckCardCreate`/`DeckCardUpdate` install tools plus `DeckCardList` and `DeckCardGet` for discovery. Like `cron`/`skills`/`subagent`/`task`, it owns its own `Tool` impls and depends on `baybo-tools` for the trait; the `DeckCardStore` trait lives in `store`, the sqlite impl (`deck_cards` + pruned `deck_snapshots`) in `storage`; the gateway consumes `DeckManager` and serves `/v1/deck/*`.
- **[super-agent](super-agent.md)** — `SuperAgentManager` owns scoped Work decisions, bounded claims, stopping and recovery. The SQLite adapter persists current state with shared events. The [Gateway scheduler](super-agent.md#gateway-scheduling) drives the [native Worker](agent.md#native-worker) when owner materials are available. [Owner intake](super-agent.md#owner-intake) records each message once and recovers pending decisions independently of delivery. The [session consumer](super-agent.md#session-consumer-for-step-07b) reads that input by receipt ID.
- **[project](project.md)** — `baybo-project`: kanban boards. Owns the board's write surface (`ProjectManager`), the pure rule modules behind it (the two run predicates, comment delivery, mentions, stage barriers, the daily budget, timeline diffing), the per-issue git worktree layer, the ask bridge that puts a run's approvals on its card (`install_ask_bridge`), and the seven board tools (`IssueList`/`Get`/`Create`/`Update`/`Comment`/`Merge`, `ProjectAgentCreate`) — which take no `project_id`, reading their board off the session's `TriggerSource` instead. Like `cron`/`skills`/`subagent`/`task`/`deck` it hosts its own `Tool` impls over `baybo-tools`; the `ProjectStore` trait lives in `store`, the sqlite impl in `storage`, the run executor in `agent`, and the REST/WS surface in `gateway`. One enqueue chokepoint gates every run on liveness, dedupe and budget.
- **[workspace](workspace.md)** — Identity files and long-running configuration.
- **[cron](cron.md)** — `CronScheduler` owns recurring and one-shot schedules, optional [Bash preflight](cron.md#bash-preflight-for-recurring-jobs) and slot deduplication. `CronDeliveryLedger` records one-shot outcomes, acknowledgements and boot replay.
- **[context](context.md)** — `ContextManager` owns the live transcript, budget and compaction. It persists appends and compactions through `SessionManager` and restores the active window on actor startup.
- **[session](session.md)** — Owns the session business logic: the `SessionManager` facade (creation, lookup, updates, idle-session listing for the actor reaper (`idle_sessions` — never deletes rows), transcript persistence helpers, chat-list folders) and `SessionError` (with `From<StorageError>`). The `SessionStore` / `SessionFolderStore` traits and their `ActiveMessageRow` / `StoredMessage` / `SessionFolderRow` row types now live in `store`; session domain types (`User`, `ChannelType`, `Session`, `SessionState`, `TriggerSource`, `Lineage`) live in `model`; `baybo-storage` provides the sqlite implementations. A `Session` is the top of one trace tree (1 trace = 1 session); subagent spawn creates new sessions linked through `Lineage`.

### Runtime and Observability Layer

- **[trace](trace.md)** — Trace types + row conversions + lifecycle recorder: `Step` / `Span` / `SpanEvent` domain types and the `SpanRecorder` lifecycle facade with its `TraceEvent` / `TraceEventStream` broadcast bus. The `TraceStore` trait lives in `store` and trades in `StepRow` / `SpanRow` / `SpanEventRow`; this crate owns the `to_row` / `from_row` conversions and converts at the recorder boundary. Half-open-span recovery utility included. Closed strong-typed enums; OTel-aligned naming.
- **[turn](turn.md)** — Owns the `Turn` state machine and conversions to and from `TurnRow` for `baybo-store`. `TurnLifecycle` coordinates [fresh and preallocated IDs](turn.md#delivery-and-ownership), conditional writes, notifications and [exit confirmation](turn.md#cancellation-and-exit-confirmation). `Cancelled` and `Failed` are distinct terminal states. Every externally triggered operation opens a Turn, including `/compact` and cron-result delivery. `Turn::is_chat_turn()` identifies the user-visible chat subset.
- **[memory-builtin](memory-builtin.md)** — The memory that ships with the assistant: a per-agent `memory/` tree (one markdown file per fact + a `MEMORY.md` index injected into the system prompt), written by the model through `Edit`/`Write`/`MemoryDelete` under an audited-not-approved write tier, and tidied by a built-in **dream** cron job that also rebalances what belongs in memory versus in the agent's always-loaded `SOUL.md` / `IDENTITY.md` / `USER.md`. On by default (`memory.builtin.enabled`); strictly disjoint from the pluggable `Memory` trait below.
- **[memory](memory.md)** — Pluggable long-term memory: a single `Memory` trait (one registered `Arc<dyn Memory>`, storage-opaque) with `recall` (sync) + `on_turn_complete` (background) hooks + `tools()`. Core ships the trait + a `NoopMemory` default; real backends ship in `crates/memory/src/backends/` (OpenViking, Mem0), selected by `MemoryProvider` in `baybo_memory::boot::build_memory_backend`; the runtime wires `None` (inert no-op) only when memory is disabled or `provider = noop`. The agent loop drives recall/write for `UserChat`+`Cron` turns; recalled memories inject as framed `MessageSource::RecalledMemory` rows, never `Role::System`. See `docs/modules/memory.md`.
- **[cost](cost.md)** — LLM-call spend tracking: the `CostManager` (synchronous in-memory accumulator + async persist + `LlmCallGuard` bridge via `cost_call_guard`) and `CostError`. The `CostStore` trait lives in `store`; data types (`CostRecord`, `CostSummary`, `TimeRange`) live in `model`. Integer `MicroUsd` arithmetic — never floats.
- **[query](query.md)** — Read-only analytics surface (`QueryApi`) over Session / Turn / Step / Span / Cost. One `QueryError` collapses four upstream store error types; CLI and gateway admin handlers use it without re-deriving error shape.

### Infrastructure and Assembly Layer

- **[storage](storage.md)** — Implements the persistence ports from `baybo-store` with SQLite. The `Store` bundle wires the adapters for dependency injection. See [dependency constraints](storage.md#constraints) and [database compatibility](storage.md#schema-baseline-and-migrations).
- **[janitor](janitor.md)** — Sweeps logs, scratch files, tool spills, sidecar caches and expired channel pairings. Delegates idle build artifact cleanup to the owner. Session rows and transcripts are outside these sweeps.
- **[pairing](pairing.md)** — Per-user pairing gate for sidecar-routed inbound messages. `PairingService` checks the `(channel_type, bot_id, user_id)` triple, mints 6-char codes for unknown senders, and refuses with a `Frame::Notice` until `baybo pair approve <code>` flips the row to `approved`. The `ChannelPairingStore` trait + its row type live in `store` (imported directly from `baybo_store`); `baybo-pairing` is the service + code generator.
- **[agent](agent.md)** — Assembles the router, supervisor, session actors, `AgentLoop`, `ToolExecutor` and `SecurityGateway`. Coordinates turn execution, cancellation and recovery with the domain managers.
- **[setup](setup.md)** — Interactive first-run wizard (`baybo-setup`, exposed as `baybo setup`). Bootstraps the workspace skeleton, mints the master encryption key under `<root>/.key/encryption.key`, writes a default `baybo.json`, opens sqlite + the secret vault, then runs Quick / Full step sequences (LLM / channel / browser). Same flow primitives back `baybo llm add` / `baybo channel add` (`flow::configure_*_step`), so the wizard's per-step UX is structurally identical to the argv path. β2 commit semantics — `baybo.json` is the only deferred write.
- **[bootstrap](bootstrap.md)** — Binary entry point (`crates/baybo/src/main.rs`) and `boot` submodule. Loads `BayboConfig`, translates each section into domain types, and wires the Arc graph that `agent` consumes. Unit-tested mappings live in `boot`; `runtime.rs` and the command entry points own shared manager lifetimes.
- **[cli](cli.md)** — Operator commands and an in-process `CliSlashHandler`. See [chat shortcuts](cli.md#slash-integration) for the dispatchers used by the shipped clients.
- **[tui](tui.md)** — Interactive terminal UI (`baybo-tui`). Ratatui + Crossterm frontend driven by a WS+MessagePack `WsTransport` client of `baybo-gateway`; no local manager graph, no workspace singleton. Hosts `TuiAdapter`, `TuiSlashHandler`, and `TuiDashboardProvider`. Input-history persistence is delivered over the same WS via `Frame::HistorySnapshot` / `Frame::HistoryAppend` — the TUI never opens the vault itself. Assistant answers render as markdown (a private `markdown` module over `pulldown-cmark`, with its own display-width CJK wrapper). Depends on `baybo-channels` for shared trait definitions only.
- **[gateway](gateway.md)** — Headless HTTP backend (`baybo-gateway`). Serves the dashboard, admin REST/SSE API and channel WebSocket, with a separate loopback listener for sidecars. Auth is a dynamic per-install token stored in `SecretVault`; platform service units live behind `linux` / `macos` Cargo features (one knob per OS; reuse these for any future platform-specific gateway code). Driven by the `baybo gateway …` command tree.

## Feature Subsystems (cross-crate)

- [agent-profiles.md](agent-profiles.md) — User-managed chat personas (`AgentProfile`): DB-backed profiles bundling description, avatar (blob), framework (`baybo`/`claude`/`codex`), and an optional LLM pin, with a locked built-in `baybo` row. Neither the name nor the prompt is a column — both are files in the agent's own persona directory under `<workspace>/personas/`, and skills are shown read-only live from the registry. Spans `model` (id + framework types), `store`/`storage` (`AgentProfileStore` + `agent_profiles` table), `gateway` (`/v1/agents` CRUD plus the per-board roster at `/v1/projects/{id}/agents`), `agent` (a session binds to a profile at creation and the spawner reads its LLM pin), and the board page's `TeamStrip`. Distinct from `subagent`'s `SubagentProfile`.
- [mobile/companion.md](mobile/companion.md) — The iOS companion app (`app/ios`: SwiftUI `App/` + Rust `ffi/`): scan-to-connect pairing + end-to-end-encrypted remote notifications. Spans `device-proto` (XXpsk0 pairing + Noise IK content + AEAD previews), `pairing` (`DevicePairingService`), `gateway` (the A-side host leg, content responder, relay-content manager, push dispatcher), and the separate `remote-host/` workspace (C — blind relay + APNs). 1:1 binding, the content/pairing relay path, push pipeline, and the cross-workspace e2e harness.
- [mobile/pairing-security.md](mobile/pairing-security.md) — The pairing **threat model** and crypto design: why device pairing is safe against a hostile relay. The `rendezvous_id` / 256-bit-`secret` split, `Noise_XXpsk0`, the high-entropy-secret invariant, prologue binding, confirm-code channel binding, and secret hygiene.
- [mobile/relay-push-security.md](mobile/relay-push-security.md) — The mobile scan-to-pair, relay, and push security note: QR bootstrap, Noise IK content legs, encrypted APNs previews, remote-host transparency, proof sketches, and explicit security boundaries.
- [mobile/blob-transfer.md](mobile/blob-transfer.md) — Dedicated relay blob legs for mobile attachment download/upload, including chat-priority bandwidth, token-gated `BlobStore::open_at`, upload limits, and the iOS Swift + Rust-FFI client (`app/ios`).
- [deck.md](deck.md) — Deck: the dashboard tab of agent-authored live cards replacing the Pulse placeholder. Each card is a plain-file bundle (`workspace/deck/<uuid>/`): a supervised bun `service.js` on the gateway **host** (unsandboxed — trusted-author model; universal `ctx` — host-mediated fetch with SSRF floor + placeholder reveal, host exec, emit; no capability configuration by explicit trust decision) and a `card.html` rendered on iOS in per-card `srcdoc` iframes (opaque origin + CSP + MessagePort identity) inside a second WKWebView. Per-card OpenAPI as gateway-side admission contract; push via new `Frame::DeckCardData` → connection-global `DeckSink`; ordered-flow layout with size classes, optimistic staging; soft-delete recycle bin; install = dry-run gate. Spans `crates/deck` (`baybo-deck`), `store`/`storage`, `gateway`, `wire`, `app/ios`.
- [mobile/relay-api-tunnel.md](mobile/relay-api-tunnel.md) — **Implemented.** One relay API tunnel leg serves many requests, instead of every relay-mode REST call (list / sync / create / mark-read / archive / pin) dialing a whole new WSS + Noise IK leg at ~5 phone-side round trips each. A `reuse` field on `TunnelResponse::Head` is the only capability signal (skew-safe both ways); the gateway runs a request loop with a typed desync table; the client keeps a wait-free K-deep leg pool with a dual-clock staleness check for iOS suspension, invalidated by the `.background` barrier, plus a pre-dialed warm leg. Also records the latent client bugs the one-shot leg used to mask.
- [mobile/direct-carriers.md](mobile/direct-carriers.md) — **Implemented: protocol, C and gateway (PR1) and the app (PR2).** Direct carriers for a paired relay binding: P and A reach each other without C in the data path whenever the network allows, and the WSS relay stays the always-works baseline. Spans `remote-host` (`POST /direct/{relay_node_id}`, per-punch IPv4 UDP rendezvous), `device-proto` (candidate sealing, punch tags), a shared `crates/carrier`, `gateway` (the carrier runtime) and `app/ios` (the prober and chat rotation). ICE-lite candidates sealed with XChaCha20-Poly1305 under keys derived from the pairing statics, QUIC over one stable UDP socket per family (LAN, IPv6, public or hole-punched IPv4), relay-first background upgrade with idle-only chat rotation, Noise IK on every carrier session. Not the typed-URL "direct mode".

## Cross-Cutting Guides

- [testing.md](../testing.md) — Test pyramid (unit / crate-level / cross-crate), `test-support` gating, fixture inventory, and the six conventions every new test should follow.
- [background-notifications.md](../background-notifications.md) — Durable delivery of detached subagent and detached `Bash` results: grouping, buffering, transcript commit, active delivery, retries, passive fallback, `/stop`, and crash semantics.

## Dependency Overview

Inspect the current dependency graph from the repository root. Use `-i` to
see which crates depend on an interface before changing it.

```bash
cargo tree --workspace --depth 1 --edges normal
cargo tree -p baybo-agent --depth 1 --edges normal
cargo tree -i baybo-store --workspace --edges normal
```

- [Workspace paths](workspace.md) supply persona names to [model](model.md).
  [Store contracts](../../crates/store/src/lib.rs) use model types. The
  [SQLite adapter](storage.md) implements those contracts.
- [Channels](channels.md) use [wire](../../crates/wire/src/lib.rs) for frames
  and [human-ask](human-ask.md) for queue state. The [tools](tools.md) crate
  defines the interfaces used to raise an approval or question.
- The [mobile protocol](mobile/companion.md) covers `device-proto`. The
  [direct transport](mobile/direct-carriers.md) covers `carrier`. Both are
  shared with the separate [iOS workspace](../../app/ios/CLAUDE.md).
- [Testing](../testing.md) covers `integration-tests` and `term-harness`.
  [Benchmark guides](../README.md#benchmarks) cover the harnesses and viewer.

## Key Constraints

- Each module defines its own error type; no shared error enum
- Store trait contracts live in `store`; `storage` is the sqlite adapter; domain types live in their own crates; business logic stays out of the storage layer
- Logs, Trace, and Turn must not record sensitive plaintext — only placeholders or sanitized summaries
- Tool/skill extensions must carry source, version, hash, trust level, and capability declarations
- The Turn state machine is fixed: `Pending → InProgress → Completed` (with `Stuck`, `Failed`, and `Cancelled` branches). `Cancelled` carries a `reason` and `partial_artifacts: Vec<SpanId>` for possible future use. Use [exit confirmation](turn.md#cancellation-and-exit-confirmation) when the caller must wait for execution to finish.
- Multimedia passed by reference — no raw binary in sessions or Trace
- Hot reload, tool updates, identity changes, and config changes must leave provenance records in Trace
- Dispatched cron and background turns enter Turn and Trace. A skipped cron slot ends in the execution ledger before dispatch.
