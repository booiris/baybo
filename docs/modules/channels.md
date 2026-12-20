# channels - Channel Ingress Layer

## Overview

The `channels` crate owns the in-process plumbing that pipes user messages into
the agent and fans agent output back to attached transports. The pure WS wire
types and MessagePack codec live in the separate `wire` crate; `channels`
re-exports it as `baybo_channels::wire` for existing server-side consumers.

There is **no adapter trait**. A [`Channel`] is a concrete struct — a
*protocol surface* (telegram, weixin, discord, tui, owner, …), 1:1 with
`ChannelType`. Each `Channel` owns its live [`Connection`]s (N per
channel, transport-provided) and, when its [`ChannelKind`] is
`Subscribed`, the reverse index from `session_id` to the connections
that asked to see it. The crate stays free of any wire-format or
transport details: the gateway provides a [`ConnectionSink`] impl that
wraps its outbound mpsc channels, and the fan-out logic in this crate
talks only to that sink.

Core responsibilities:

- Define the concrete [`Channel`] handle (`channel_type`,
  [`ChannelKind`], optional [`AskSurface`]), the [`Connection`]
  transport instance, and the [`ConnectionSink`] trait the transport
  implements.
- Define the kind-typed [`SubscribedView`] that gates operations like
  `subscribe` / `unsubscribe` / `echo_inbound` /
  `broadcast_session_patch` / `broadcast_session_activity` /
  `broadcast_folders_changed` / `set_dispatch_observer` on `Subscribed`
  channels — calling any of those on a `Multiplexed` channel is
  structurally unreachable.
- Define shared message types ([`Message`], [`IncomingMessage`],
  [`OutgoingMessage`], [`AgentOutput`], [`SessionEvent`],
  [`NoticeLevel`]).
- Define error types ([`ChannelError`], [`ConnectionNotFoundError`]).
- Provide [`ChannelRegistry`] for `Arc<Channel>` install / lookup and
  approval and question gate registration.
- Re-export the `wire` crate under `wire::{Frame, Message}` (MessagePack, named
  fields) so the gateway's WS server, the built-in TUI's private WS client, the
  embedded web chat client, the iOS companion, and the third-party TypeScript SDK
  all speak the same protocol.
- Define the slash-command surface (`slash` module): the
  [`SlashHandler`] / [`DashboardProvider`] traits and their value
  types ([`SlashCommand`], [`SlashOutcome`], [`DashboardSnapshot`],
  [`ViewKind`]), plus the shared command constants (`COMPACT_COMMAND`
  / `COMPACT_COMMAND_NAME`, `STOP_COMMAND` / `STOP_COMMAND_NAME` /
  `STOP_COMMAND_DESCRIPTION`). The trait impls live outside the crate
  (e.g. `baybo-cli`) so channel adapters stay independent of the
  command layer. See [the client-specific dispatchers](cli.md#slash-integration).

## Channel and Connection

A `Channel` is a long-lived protocol surface; a [`Connection`] is one
live transport instance attached to it. The split lets the registry
stay a thin `ChannelType → Arc<Channel>` map and pushes per-WS
lifecycle (open / close / drop) into the channel itself.

```rust
pub struct Channel {
    channel_type: ChannelType,
    kind: ChannelKind,
    approvals: Option<AskSurface>,
    connections: DashMap<ConnectionId, Arc<Connection>>,
    // Only consulted on Subscribed channels:
    subscriptions: DashMap<SessionId, DashSet<ConnectionId>>,
    // Pre-dispatch hook; installable only via SubscribedView.
    dispatch_observer: Mutex<Option<DispatchObserver>>,
    // Per-session replay buffer of the in-flight turn's progress events
    // (Subscribed channels only; reset at turn start, dropped at turn end,
    // capped at MAX_INFLIGHT_ENTRIES = 2048).
    in_flight: DashMap<SessionId, Vec<StampedEvent>>,
}

impl Channel {
    pub fn new(channel_type: ChannelType, kind: ChannelKind, approvals: Option<AskSurface>) -> Self;

    // Kind-agnostic dispatch surface — agent + tool path calls.
    pub fn dispatch_agent(&self, output: AgentOutput);
    pub fn dispatch_approval_requested(&self, ask_id, tool_call_id, session_id, user_id, tool, accesses, params_preview, description);
    pub fn dispatch_question_asked(&self, ask_id, tool_call_id, session_id, user_id, questions);
    pub fn dispatch_ask_resolved(&self, session_id, ask_id, resolution: &AskResolution);

    // Transport lifecycle — gateway WS route calls these.
    pub fn attach(&self, conn: Arc<Connection>);
    pub fn detach(&self, id: ConnectionId);

    // Diagnostics.
    pub fn channel_type(&self) -> &ChannelType;
    pub fn kind(&self) -> ChannelKind;
    pub fn approval_gate(&self) -> Option<Arc<dyn ApprovalGate>>;
    pub fn question_gate(&self) -> Option<Arc<dyn QuestionGate>>;
    pub fn has_subscribers(&self, session_id: &SessionId) -> bool;
    pub fn connection_count(&self) -> usize;
    pub fn pending_asks(&self, session_id: &SessionId) -> Vec<PendingAsk>;
    pub fn pending_approvals(&self, session_id: &SessionId) -> Vec<ApprovalRequest>;
    pub fn pending_approval_sessions(&self) -> HashSet<SessionId>;
    pub fn ask_queue(&self) -> Option<&AskQueue>;
    pub fn in_flight_events(&self, session_id: &SessionId) -> Vec<StampedEvent>;
    // No resolve method: asks resolve through `HumanAskManager::resolve`.

    // Kind narrowing — see `SubscribedView` below.
    pub fn as_subscribed(&self) -> Option<SubscribedView<'_>>;
}
```

The live stream is ephemeral until the turn's assistant message
persists, so a client that joins **mid-turn** recovers the
already-streamed progress from `in_flight` two ways, both of them pulls:
the gateway folds the snapshot into the `Frame::SubscribeState` bundle's
`work_steps`, and the REST chat-history transcript folds the same one in
(one shared `channel::work_steps` helper reading
`Channel::in_flight_events`, its only two callers in the tree).
`SubscribedView::subscribe` itself pushes nothing — it only records the
connection in `subscriptions`, so a subscribe with no bundle behind it
recovers nothing.

`StampedEvent { at, event }` — the buffer stamps each event because an
un-persisted mid-turn step has no other record of when it happened;
`work_steps` uses the stamp to time the gaps in a replayed work block.

`Connection` is the per-WS handle the gateway hands to `Channel::attach`
after the `Register` handshake:

```rust
pub struct Connection { /* ConnectionId, Arc<dyn ConnectionSink>, subscribed: DashSet<SessionId> */ }
pub struct ConnectionId(pub Uuid);  // process-local, never serialised

pub trait ConnectionSink: Send + Sync + 'static {
    fn try_send_event(&self, event: SessionEvent) -> SendOutcome;
    fn try_send_frame(&self, frame: Frame) -> SendOutcome;
}
pub enum SendOutcome { Sent, Full, Closed }
```

Sinks are **synchronous and non-blocking**: the fan-out path cannot
afford to wait on a slow consumer. A `Full` return means the server
dropped a frame it owed that connection, so it nudges the client with a
`Frame::Gap` — session-scoped (`Some(session_id)`) from the per-session
`dispatch_event` path, session-less (`None`) from `broadcast_frame` —
and the client recovers by running its REST sync; `Closed` triggers
`Channel::detach`.

## Channel Kinds

A channel's [`ChannelKind`] is fixed at construction (operators can't
toggle telegram-the-bot between modes) and decides how `dispatch_event`
fans output to connections:

| Kind          | Meaning                                                                                          | Used by                  |
| ------------- | ------------------------------------------------------------------------------------------------ | ------------------------ |
| `Multiplexed` | One connection carries every session of this `ChannelType`. Subscribe / Unsubscribe are protocol errors. | telegram, weixin, discord sidecars |
| `Subscribed`  | Connections receive only the sessions they explicitly subscribe to via `Subscribe` / `Unsubscribe` frames. | TUI (one subscription per process) and `owner` — the single reserved channel the web chat page and the paired iOS companion both attach to, each connection subscribing to the sessions it is showing |

### Kind-typed `SubscribedView`

Operations that only make sense on a `Subscribed` channel —
`subscribe` / `unsubscribe` / `echo_inbound` /
`broadcast_session_patch` / `broadcast_session_activity` /
`broadcast_folders_changed` / `broadcast_list_stale` /
`broadcast_deck_card_data` / `broadcast_deck_changed` /
`broadcast_project_changed` / `set_dispatch_observer` — live on
[`SubscribedView<'_>`], a cheap borrow obtained from
`Channel::as_subscribed()`. Multiplexed channels
return `None` from that call, so a caller holding only a `&Channel`
cannot accidentally invoke a Subscribed-only operation on a telegram-
shape channel. The previous runtime `WrongKind` error variant is
structurally unreachable and was removed; `SubscribedView::subscribe`
returns the narrow [`ConnectionNotFoundError`] for its one real
failure mode.

There is intentionally no symmetric `as_multiplexed()` — multiplexed
channels have no exclusive `Channel` operations today (bot control
flows through the gateway's `ChannelControlRegistry`, not `Channel`).
Add one when there's a real method to put on it.

## Dispatch Surface

External callers reach the channel through four kind-agnostic
methods on `Channel`:

| Method                          | Origin                                       | Event constructed              |
| ------------------------------- | -------------------------------------------- | ------------------------------ |
| `dispatch_agent(output)`        | Agent router (per-turn assistant output)     | `SessionEvent::Agent(_)`       |
| `dispatch_approval_requested(…)`| The queue's `AskRaised` watcher (installed in `build_channel`), when a tool call parks on an approval | `SessionEvent::ApprovalRequested {..}` |
| `dispatch_ask_resolved(…)` | The queue's `AskClosed` watcher, for every close of any ask | `SessionEvent::AskResolved {..}`, with `decision` set when a human decided an approval |
| `dispatch_ask_resolved(…)`      | The queue's `AskClosed` watcher, on every close — answered or abandoned — so concurrent UIs drop the card | `SessionEvent::AskResolved {..}` |

Plus one Subscribed-exclusive method on the view:

| Method                                | Used for                                                              |
| ------------------------------------- | --------------------------------------------------------------------- |
| `SubscribedView::echo_inbound(msg)`   | Echo a user message back to all tabs subscribed to its `session_id` so multi-tab views render through one path |

`SubscribedView` additionally exposes `broadcast_session_patch` /
`broadcast_session_activity` / `broadcast_folders_changed` /
`broadcast_list_stale` for sidebar-level frames, plus
`broadcast_deck_card_data` / `broadcast_deck_changed` for deck pushes
([`deck.md`](./deck.md)) and `broadcast_project_changed` for board
invalidations ([`project.md`](./project.md)); all of them target every
attached connection regardless of subscription (sidebar freshness doesn't
need per-session keying — every tab maintains its full list — and neither
the deck tab nor a board has a session to subscribe to).

All of these funnel into the same internal `dispatch_event` /
`broadcast_frame` machinery: non-blocking, drops the frame for any
connection whose sink reports `Full` (and nudges it with a
`Frame::Gap` — session-scoped from `dispatch_event`, session-less from
`broadcast_frame`), and detaches connections whose sink reports
`Closed`.

### Dispatch observer

Subscribed channels can carry a single pre-dispatch observer installed
via `SubscribedView::set_dispatch_observer`. It runs before fan-out
and receives `(&SessionEvent, SubscribedView<'_>)`, so it can re-enter
the typed broadcast path to emit a derived frame (today: the gateway's
`SessionPulse` watches every dispatch on the `owner` channel and throttles
`Frame::SessionActivity` broadcasts for sidebar unread accounting).

## Event vs. Frame

```text
agent / tool path           channel / connection
        │                            │
   AgentOutput                       │
        │                            │
        ▼                            │
   SessionEvent  ── Channel::dispatch_event ─► ConnectionSink::try_send_event
                                                   (gateway translates
                                                    SessionEvent → wire::Frame)
                                                          │
                                                          ▼
                                                       wire bytes
```

[`AgentOutput`] is an addressing envelope (`session_id` / `user_id` /
`channel`) around [`AgentEvent`] — the narrow set of things the agent
itself emits (`AnswerDelta`, `Reasoning`, `ToolStarted`/`ToolCompleted`,
`Status`, `Progress`, `TaskList`, `TurnState`, `Message`, `Notice`).
[`SessionEvent`] wraps that plus the
channel-side events (`UserEcho`, `ApprovalRequested`, `AskResolved`)
so the agent's output surface stays statically narrow. The gateway's
per-connection translator converts each `SessionEvent` to the matching
[`wire::Frame`] before serialisation. Wire-format knowledge stays in
the gateway crate.

## Channel Registry

`ChannelRegistry` is a thin map from `ChannelType` to `Arc<Channel>`
plus shared `ChannelGates` populated at install time. Channels
are created at gateway boot from `ChannelsConfig`, and nothing here drops
them at runtime — but boot is not the only door in. A `/v1/channel-ws`
upgrade naming a type the registry does not hold installs it on the spot
(`adapter::resolve_or_install_channel`, reached from the WS route and the
device content leg), so a `get` miss is a first-connect condition rather
than a config error.

That lazy path is the **ordinary** one for the bot channels, not an
out-of-tree exception. `install_channels` installs `telegram` /
`discord` / `weixin` only under `config.<ch>.enabled`, and nothing in the
product writes those entries — `baybo channel add` writes the bot store
and the vault, and `SidecarSupervisor::run` spawns a sidecar purely off
`ChannelBotStore::list_live` with no config gate. On a default config a
registered Telegram bot's sidecar therefore connects, misses, and installs
`telegram` itself. (The adapter's own comment says the opposite; it is
wrong.) A custom type declared by a sidecar takes the same path, and has
to: `ChannelsConfig` is a closed struct of `cli` / `telegram` / `discord`
/ `weixin` / `message_buffer_size` with no custom map, so an out-of-tree
type cannot be named in `baybo.json` at all — it exists only as the
`channel_type` on the wire.

`install`'s `contains_key` → `insert` is not atomic, so two simultaneous
first-connects of the same type race, with two outcomes depending on the
interleaving: if B's `contains_key` runs before A's `insert`, both build a
channel and B's connection attaches to one the registry no longer holds;
if it runs after, B gets `DuplicateChannel` back out of
`resolve_or_install_channel` and the route answers
`RegisterAck { ok: false, reason: "channel resolve failed: duplicate
channel …" }`.

```rust
pub struct ChannelRegistry { /* DashMap<ChannelType, Arc<Channel>>, ChannelGates */ }

impl ChannelRegistry {
    pub fn new() -> Self;
    pub fn gates(&self) -> ChannelGates;
    pub fn approval_gates(&self) -> Arc<ApprovalGateMap>;
    pub fn install(&self, channel: Arc<Channel>) -> Result<()>;       // boot + lazy first-connect
    pub fn get(&self, channel_type: &ChannelType) -> Option<Arc<Channel>>;
    pub fn list(&self) -> Vec<ChannelType>;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
}
```

`install` errors with `ChannelError::DuplicateChannel` if the type is
already installed. At boot that means a config bug (the operator declared
the same channel twice); after boot it is the losing side of the
first-connect race above, and reaches the peer as a failed
`RegisterAck` rather than a startup error. There is no `unregister`: channels are pinned for the
lifetime of the gateway process. The previous `Session-scoped clients`
split (one `Arc<Channel>` per `session_id` for the TUI) and the
`DuplicateSessionClient` error are gone — the TUI is now a `Subscribed`
connection on the `tui` channel, keyed by `ConnectionId` like any other
client.

Bootstrap hands `ChannelRegistry::gates()` to `ToolExecutor`. Both maps
are shared, so installs are visible to later tool calls.

- `ApprovalGateMap` looks up the session override first (used by standalone
  `baybo prompt`), then the installed channel gate, then `AutoDenyGate`.
- `QuestionGateMap` looks up the channel type alone. Only owner and TUI
  channels have a question gate. An unsupported channel receives no
  `QuestionHandle`. See [human asks](human-ask.md) for persistence and recovery.

Each channel's gate is a `baybo_human_ask::ChannelAskGate` over the
channel's `AskQueue` (fetched from the shared `AskQueues`, so a queue the
boot reload already filled is the one the channel attaches to); the
channel's `AskSurface` bundles the two. The gate writes the ask to the
`human_asks` ledger before enqueueing it; only a non-resumable during-execute
approval times out (`DURING_EXECUTE_APPROVAL_TIMEOUT`, 30 min). Frames are
dispatched by queue watchers the gateway installs in `build_channel`, not by
the gate: `AskRaised` dispatches `SessionEvent::ApprovalRequested` or
`SessionEvent::QuestionAsked` according to the request kind, and every
`AskClosed` → `SessionEvent::AskResolved { session_id, ask_id, outcome,
decision }`, `decision` set when a human decided an approval. So
concurrent TUI / web tabs drop their card on any close — answered by one of
them, or abandoned by `/stop`, a card close or the user moving on. A
`ResolveApproval` frame resolves through `HumanAskManager::resolve` (ledger
claim first), never through the queue directly; `Channel` has no resolve
method. See [`human-ask.md`](human-ask.md).

### The owner channel (`owner` — web + mobile, one channel)

The owner's self-service surfaces — the web dashboard and the mobile app —
are **one identity on two screens**, so they are **one channel**:
`ChannelType::owner()`. There is no web-vs-device channel split; `owner` is an
ordinary `Subscribed` channel that both surfaces speak, the same way `tui` is
the terminal's. The model exposes no separate `http` or `device` channel type.
Because it is one channel, nothing here needs special pooling logic:

- **One `Channel` object, plain `get`.** Boot installs the single `owner`
  channel. Both surfaces attach to it, so a web tab and a phone on the same
  session share one subscriptions map (cross-surface fan-out) and one
  `in_flight` buffer (correct mid-turn replay for whichever surface joins).
  Fan-out and scope use `registry.get(&session.channel)` and
  `session.channel == owner` — the ordinary single-channel paths.
- **The web-vs-device distinction is purely an auth concern.** It lives at the
  handshake and the device store, never as a channel. Both auth paths register
  as `owner` (`validate_register` pins `AuthedClient::Web` and
  `AuthedClient::Device` to `owner`, which is reserved so a subprocess sidecar
  can't claim the owner's pool — see the [handshake](#bot-registration)), and
  `device_id` lives independently in the device store for pairing / push. The
  clients send `owner` on the wire (web `chatWs.ts`, iOS `content.rs`).
- **One identity.** Every `owner` session and message is stamped with the
  single `OWNER` `User.id` (shared memory + cost) — the sender identity is
  fixed by the channel, never taken from the wire (only `Multiplexed` channels
  relay a real external user's id).
- **`tui` and `Multiplexed` stay isolated** by the ordinary channel boundary:
  `tui` is the private terminal surface; telegram/weixin/… are `Multiplexed`
  real external users. The chat + cron scope gates simply require the session's
  channel to equal the caller's (`owner`).

## Channel Implementations

Today the in-tree transports are the gateway's `/v1/channel-ws` server
(`crates/gateway/src/channel/`) and, for paired iOS devices, the
Noise-wrapped relay content leg
(`crates/gateway/src/channel/device_content.rs` / `relay_content.rs`)
that feeds the same frame loop. Every channel — the built-in TUI, the
embedded web chat page, the paired iOS companion, and every
out-of-process sidecar — reaches the agent through that one frame loop:

| Channel        | Kind          | User id                                             | Transport / auth                                                            |
| -------------- | ------------- | --------------------------------------------------- | --------------------------------------------------------------------------- |
| `tui`          | `Subscribed`  | `$USER` (falls back to `tui-user`)                  | `/v1/channel-ws` (per-start token from `gateway.tui_token`)                 |
| `owner` (web + mobile) | `Subscribed`  | `owner`                                     | `/v1/channel-ws` on the admin listener — web via the dashboard admin token, iOS via a device auth token (or the relay Noise leg). Both register as `owner`; the web-vs-device distinction is an auth concern only |
| Sidecars       | `Multiplexed` | `<channelType>_<botId>_<chatKey>_<platformUserId>`  | `/v1/channel-ws` (per-spawn capability token, claims its own `channel_type`)|

See [`tui.md`](./tui.md) for the TUI client side and
[`gateway.md`](./gateway.md) for the server side, including the split
between the loopback channel-token listener and the admin listener's
co-hosted web chat route.

The only public SDK for third-party sidecars is the TypeScript package
at `sidecars/sdk/channel-ts/`. Its primary surface is a `Channel` interface
plus `runChannel(channel)` entry point: the sidecar author implements
`onMessage`, `inbound(signal)`, and optionally `onApprovalRequested`
/ `onDelta` / `onNotice`, and the SDK handles the WebSocket +
MessagePack transport, `Register`/`Ack` handshake, loopback-TCP dial,
frame dispatch, concurrent approval spawning, and auto-reconnect with
exponential backoff + jitter on transient drops (disable with
`reconnect: false`).

The SDK-provided default logger emits one NDJSON record per call
(`{"level": "...", "msg": "..."}`) to `process.stdout` (debug/info) or
`process.stderr` (warn/error). When the sidecar runs under
[`SidecarSupervisor`] (the in-tree path), the gateway's per-channel
pipe drain parses each line back into structured records and pushes
them into the same `LogBuffer` that backs `/v1/logs` plus the
per-channel file at `<channel_log_dir>/<channel_type>.log.<date>` —
single write path, no parallel WS sink. A non-JSON line (third-party
logger, console.log) falls back to a plain text record at info
(stdout) or warn (stderr). Attribution uses
`sidecar::<channel_type>[::<target>]`.

The channel WebSocket URL + token are read from `BAYBO_CHANNEL_URL` /
`BAYBO_CHANNEL_TOKEN` env vars. `ChannelSpawner`
(`crates/gateway/src/spawn.rs`) is the primitive that mints a fresh
token per spawn and injects both env vars; the URL the supervisor
builds is `ws://127.0.0.1:<port>/v1/channel-ws` where `<port>` comes
from [`ChannelServer::port`] after it binds on `127.0.0.1:0`.
[`SidecarSupervisor`] (`crates/gateway/src/sidecar/supervisor.rs`)
drives it: at gateway boot, [`SidecarRuntime::install`] materialises
each sidecar's JS bundle to
`$XDG_CACHE_HOME/baybo/sidecars/<channel>-<hash>/bundle.mjs` (plus any
declared aux assets next to it), then the supervisor polls
`ChannelBotStore` on a 2s discovery tick and starts one supervised task
per embedded channel type the first time it reports ≥1 registered bot (a
channel with no bots never spawns); each task runs
`Command::new(bun).arg(bundle).spawn()` through `ChannelSpawner` and
restarts on exit with exponential backoff
(500ms → 30s, reset after ≥60s of stable uptime). The `bun` executable
is located by `baybo_process::HostTool::bun()` — `BAYBO_BUN_BIN` if set,
else `PATH`, else the well-known per-user install roots — re-resolved on
every attempt, so installing a missing `bun` mid-backoff brings the
sidecar up without restarting the gateway. Shutdown fans out via the shared `ShutdownSignal` — children
are SIGKILLed and awaited. Bringing up a custom sidecar out-of-tree is
still possible: export the two env vars yourself (or pass `wsUrl` /
`token` to `runChannel`) and run the process however you like.

**Out-of-tree sidecars and observability.** A sidecar started by an
external process manager (systemd, docker, foreman, …) speaks the
same `/v1/channel-ws` protocol — the WS frame stream, blob HTTP
side-channel, and `Register`/`Ack` handshake all work unchanged — but
the gateway is **not** the parent process and therefore does not drain
its stdout/stderr. The default logger's NDJSON records land wherever
that process manager captures them (`journalctl`, `docker logs`, the
wrapping shell), **not** in `LogBuffer` or the per-channel file. The
gateway's `/v1/logs` view will show only gateway-internal tracing for
that channel; the sidecar's runtime errors are visible only through
whatever sink the operator configured for the child process. This is
an intentional simplification of the previous design — a parallel
`Frame::SidecarLog` sink mirrored every log line over the WS so
out-of-tree sidecars also surfaced in `LogBuffer`, but it created two
write paths that drifted (one bug let the file logger silently miss
every post-handshake line) and added a synchronisation invariant
(`if sink != null skip console`) that was easy to violate. If you need
gateway-side log visibility for an externally managed sidecar today,
route its stdout/stderr into the gateway by adopting one of the
supervisor patterns: run it as a child of the gateway via
[`SidecarSupervisor`], or pipe its stdout into a small forwarder that
connects to `/v1/logs`'s admin endpoint. There is no SDK-level shortcut.

**Embedded sidecar toolchain.** `crates/gateway/build.rs` runs
`pnpm --filter <pkg> bundle` for each `sidecars/channel/*` package; the
`bundle` script in each `package.json` invokes
`bun build --target=bun --minify` to emit a single self-contained
`dist/bundle.mjs`. The output, plus any `baybo.auxAssets` declared in
the package (e.g. weixin's `silk.wasm`), is zstd-compressed into
`target/sidecar-cache/<fingerprint>/` and embedded via
`include_bytes!`. Sidecar packaging is keyed by the relevant sidecar
inputs (workspace lockfiles, `sidecars/channel/*` and `sidecars/tool/*`
sources/configs, and `sidecars/sdk/channel-ts` sources — `src/`,
`package.json`, `tsconfig.json`, deliberately *not* the compiled
`dist/`): if those inputs are unchanged, a later
`cargo build` reuses the cached compressed bundles instead of
re-running bun. `--target=bun` substitutes bun's own polyfills for
`ws` (WHATWG `WebSocket`) and `node-fetch` (bun's native fetch); the
channel SDK is careful to stay within WHATWG `WebSocket` (auth token
rides in a `?token=…` query-string rather than a custom HTTP header)
so the same bundle would also run on node, but bun is what we ship
against because the bun-substituted output dodges several runtime
landmines in node-fetch@2 / whatwg-url@5 / dual-package CJS deps.
Failures (missing `node_modules`, bun bundle error, missing `pnpm`)
degrade to `cargo:warning=…` + empty assets — `cargo build` still
succeeds, the supervisor just logs "embedded sidecar runtime
unavailable" and skips the spawn loop. Set `BAYBO_REQUIRE_SIDECARS=1`
to flip those degrades into hard build failures for release CI.

Raw wire types are re-exported under the `./wire` subpath for advanced
callers. There is no Rust SDK — the TUI has its own private WS client,
and the server is authoritative on the wire format.

The first in-tree sidecar built on the SDK is the Telegram channel at
`sidecars/channel/telegram/` (package `@baybo/channel-telegram`). It uses
`grammy` for long-polling, sends inbound messages with an empty
`session_id` and lets the gateway's `ChannelSessionResolver` allocate a
stable per-`(channel_type, user_id)` session (persisted in the
`channel_sessions` table), and surfaces `Frame::ApprovalRequested` as an
inline-keyboard prompt in the originating chat. It is built on the SDK's
`BotChannel` wrapper (`@baybo/channel-sdk/bot`) — a multi-tenant
implementation of the `Channel` contract that the telegram package
configures with platform/approvals plugins; the raw `Channel` hook
surface lives in `sidecars/sdk/channel-ts/src/channel.ts` / `bot.ts`.

## Bot Registration

`baybo channel add` is a separate, one-shot mode of the same bundle
that runs the channel at runtime. The CLI spawns
`bun <bundle>` with `BAYBO_CHANNEL_MODE=register` set; the SDK's
[`runSidecar`] notices the env var and dispatches into the channel's
optional `register(ctx)` hook instead of the normal `runChannel` path.
There is no WebSocket and no capability token in this mode — the
subprocess is locally driven over stdin/stdout and never connects back
to the gateway.

**Wire**: line-delimited JSON, types defined under
`crates/channels/src/register_wire.rs` and exported to TS via `ts-rs`.
Sidecar→host frames: `Prompt { id, label, kind: input|password, required }`,
`Result { bot_id, token }`, `Error { message }`. Host→sidecar frames:
`PromptReply { id, value }`, `Cancel`. **stdout is protocol-only**;
human-facing output (QR codes, progress text) goes to stderr, which the
CLI inherits. Sidecar→host frames are capped at ~1 MiB (sized to fit a
1 MiB `token` plus envelope overhead); the SDK separately caps
host→sidecar frames at 64 KiB since prompt replies are user input.

**SDK contract**: declare a `register` function on `runSidecar`'s
options. The function receives a `RegistrationContext { input,
password }` (each prompt awaits the host's reply over the wire) and
returns `{ botId, token }`. Throw to surface a registration failure as
an `Error` frame. Multiple separate credentials should be packed into
the single `token` string as JSON (the weixin sidecar already uses this
pattern via its `AuthBlob`).

```ts
// sidecars/channel/telegram/src/index.ts (excerpt)
register: async (ctx) => {
  const token = await ctx.password("bot token: ", { required: true });
  const colon = token.indexOf(":");
  if (colon <= 0 || !/^\d+$/.test(token.slice(0, colon))) {
    throw new Error("invalid telegram token");
  }
  return { botId: token.slice(0, colon), token };
}
```

**CLI driver**: `crates/setup/src/flow/channel/register_driver.rs`
(`run_registration`) enforces the contract from the host side. It runs the bundle with
`Command::env_clear()` + the shared `SIDECAR_ENV_ALLOWLIST` (`PATH`,
`HOME`, `USER`, `TERM`, `LANG`, `LC_*`, `TZ`, `TMPDIR`,
`XDG_CACHE_HOME`), plus `BAYBO_CHANNEL_MODE=register`, so
no `BAYBO_*` value (capability tokens, vault endpoints, gateway URL)
leaks in. The driver enforces a 10-minute overall timeout, a 5-second
post-result exit grace, and `kill_on_drop(true)` so any error path
terminates the subprocess. On success it persists exactly one vault
key, `channel.<channel_type>.bot.<bot_id>.token`, mirroring what
`Frame::StartBot` reads at runtime — the sidecar receives the same
string back via `onStartBot(cmd)` when the gateway later boots the
bot.

**Reference implementations**: `sidecars/channel/telegram/src/index.ts`
(single-prompt token validation) and `sidecars/channel/weixin/src/cli.ts`
(non-interactive QR scan with progress on stderr) are the two working
examples.

## Error Strategy

- Connection failures are the transport's problem. The gateway
  unregisters by dropping the `Arc<Connection>` from the channel
  (`Channel::detach`) when the WS closes; the channel's reverse index
  is cleaned up in the same call.
- Outbound failures are non-retrying: `SendOutcome::Full` triggers a
  `Frame::Gap` nudge so the client recovers the dropped frames via its
  REST sync (transcript is the canonical record; deltas / notices /
  approval prompts are advisory — state heals on the next
  `SubscribeState` bundle). `SendOutcome::Closed` triggers
  `Channel::detach` on the offending connection.

## Unified Message Mapping

All platforms map to the same [`IncomingMessage`] structure. The message
id is minted server-side as a fresh UUIDv4
(`route.rs::build_inbound_message`) — there is no platform prefixing.
User ids follow per-surface conventions on every channel but `owner`:
`$USER` (falling back to `tui-user`) for the TUI, and
`<channelType>_<botId>_<chatKey>_<platformUserId>` for bot sidecars. The
`owner` channel — the web dashboard and the paired iOS companion alike —
stamps the single `OWNER_USER_ID` server-side in `build_inbound_message`
and discards whatever `user_id` the client sent; a `device_id` is pairing
/ push state, not an identity.
Session ids come from the client only on the TUI (which mints its own
UUID into `Register`); web / device sessions are allocated by the REST
`create_session` path, and `Multiplexed` sidecar sessions by the
gateway's `ChannelSessionResolver`. The router resolves or creates the
session on first message via `SessionManager::get_or_create`.

`IncomingMessage.platform_msg_id` is the client-supplied idempotency
key carried over from `wire::Message.platform_msg_id`. It's echoed
back unchanged in the `SessionEvent::UserEcho` fan-out so the
originating tab can reconcile its optimistic placeholder against the
authoritative server row instead of double-rendering. Empty when the
carrier didn't set one (older bundles, TUI, fixtures).
`IncomingMessage.bot_id` rides beside it (empty on subscribed
channels) because the two plus the channel type form the
`InboundDedup` key — which lives in THIS crate (`src/dedup.rs`), as
one process-wide instance shared by every gateway listener and the
router. On subscribed channels the gateway first checks the session
transcript for a persisted key. The in-memory window covers concurrent
submissions while the first send awaits persistence. The gateway records
the key before echoing. If the router rejects the message before
persistence, it releases the key so the outbox can retry. Multiplexed
channels also release the key on transient pairing or session resolution
errors. A pairing prompt or handled slash command retains the key.

## Constraints

- `channels` stays independent of `agent`, `llm`, and other business
  crates that execute turns. It uses `baybo-model` and `wire` for data,
  `baybo-tools` for the gate interfaces and `baybo-human-ask` for the queue.
- Transports own framing and encoding. This crate only defines the
  neutral `wire::{Frame, Message}` shapes (MessagePack-named) and the
  `encode` / `decode` helpers both sides call; the gateway route and
  the TUI's private WS client each own their own WebSocket plumbing.

## Collaboration

| Module     | Role                                                                                                              |
| ---------- | ----------------------------------------------------------------------------------------------------------------- |
| `model`    | Provides `ContentBlock`, `ChannelType`, `SessionId`, `ResourceAccess`, `User`                      |
| `agent`    | Router owns the registry and calls `Channel::dispatch_agent` (and the approval-dispatch helpers) by `ChannelType` |
| `tools`    | Provides `ChannelGates` and the approval and question interfaces. `human-ask`'s `AskQueue` backs `AskSurface` |
| `gateway`  | Hosts the in-tree transports (`/v1/channel-ws` and the paired-device Noise relay leg); installs channels at boot from config and lazily on any uninstalled type's first connect, builds per-WS `Connection`s, owns the `ConnectionSink` impl, and translates `SessionEvent` → `wire::Frame` |
| `security` | Inbound user messages go to `SecurityGateway` first after entering the system                                     |
