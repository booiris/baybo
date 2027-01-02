# gateway - HTTP Server and Service Installer

## Overview

`baybo-gateway` is Baybo's headless backend. It runs **two listeners** side
by side against the same manager graph:

1. **Admin listener** — TCP, bearer-token authenticated. Surfaces the
   operator controls (config, turns, cron, traces, skills, tools,
   channels-list, llm, status) that mirror the CLI command families, plus
   the `/v1/chat/*` web-chat family that backs the embedded React
   dashboard, the `/v1/deck/*` live-card family
   ([`deck.md`](./deck.md)), and the `/v1/projects/*` board family —
   projects, issues, runs, approvals, comments, per-issue timelines, the
   cross-board activity/attention feeds, and each board's hired agents
   ([`project.md`](./project.md)). The admin listener also **co-hosts** the admin/device-
   authed `/v1/channel-ws` + `/v1/blobs` subrouter (see
   `build_admin_router` in `src/server.rs`) so a browser chat tab loaded
   from the admin origin can open its WebSocket without discovering the
   loopback port. The co-hosted subrouter accepts the same admin bearer as
   the rest of the dashboard surface, or an approved device bearer when
   paired with `x-baybo-device-id`. The admin/channel split is about
   *which credential* gates a route, not a hard "no session data here"
   boundary.
2. **Channel listener** — loopback TCP (`127.0.0.1:<ephemeral>`),
   authenticated by a vault-issued channel token (TUI, subprocess
   sidecar, embedded tool sidecar). The chosen port is
   published to `<workspace>/state/channel.port`
   (mode `0o600`) so the TUI and spawned sidecars discover it without
   a config roundtrip. The listener hosts `GET /v1/channel-ws` (upgrades
   authed requests to a WebSocket) plus the blob endpoints (`POST
   /v1/blobs`, `GET /v1/blobs/{blob_id}` and `GET /v1/blobs/{blob_id}/poster`)
   via `channel::routes()` merging
   `blobs::routes()`. The built-in TUI and every out-of-process sidecar
   plugin speak this one protocol. `127.0.0.1` binding is hardcoded —
   config cannot loosen it to `0.0.0.0`.

The per-type [`baybo_channels::Channel`] is installed at gateway **boot**
from `ChannelsConfig` (`src/channel/boot.rs::install_channels`), not per
connection. Each accepted WS upgrade builds a `src/channel/adapter.rs::
Sidecar` that resolves the existing channel from the [`ChannelRegistry`]
and calls `Channel::attach(Connection)` (a lazy-install fallback only
covers out-of-tree sidecar types declared via `baybo.json` or test
fixtures that skipped boot). The `Sidecar` owns an outbound frame mpsc
and spawns two tasks: a translator that converts
[`SessionEvent`](../../crates/channels/src/types.rs) → [`Frame`](../../crates/wire/src/lib.rs),
and a pump that drains the receiver onto the WS sink. Everything fans in
to the same mpsc, so the pump is the single serialisation point onto the
wire.

The gateway is driven by the `baybo gateway …` command tree. `start` runs
both listeners in the foreground; `install` / `enable` / `restart` /
`disable` / `uninstall` / `status` manage the platform service unit; `token
{show|rotate}` manages the admin bearer token. The binary entrypoint
intercepts `Commands::Gateway` in `crates/baybo/src/main.rs` before the CLI dispatcher
and routes it to `crates/baybo/src/gateway_cmd.rs` — same pattern as `Commands::Tui`.

Configuration lives in `baybo_config::GatewayConfig` (a top-level
section on `BayboConfig`). The gateway owns its own bind address /
port; the `owner` chat channel itself has no operator-facing knobs and is
unconditionally installed at boot.

## Design Decisions

### Two listeners, one router graph

Splitting the gateway separates credentials by blast radius: the admin
bearer gates the operator/dashboard surface, and a sidecar channel
plugin running as a child of the gateway holds only a channel token,
not the admin bearer, so it has no admin surface to hit even if
compromised. The split is **not** a hard "no session data on admin"
boundary — the admin listener serves the `/v1/chat/*` web-chat family
(create/list/get/hide session, transcript history) and co-hosts the
admin-bearer-authed `/v1/channel-ws` + `/v1/blobs` subrouter so the
browser dashboard can chat over the public admin bind without a second
credential.
Both listeners share the same manager graph (`SessionManager`,
`TurnLifecycle`, …). The channel listener hosts `/v1/channel-ws` and
`/v1/blobs`; the router sees a single `IncomingMessage` stream
regardless of whether a frame came from the TUI, a sidecar, or a web
chat tab. The per-type [`baybo_channels::Channel`] each connection
attaches to is installed at boot and dispatched by `ChannelType` — no
parallel agent pipeline.

### Admin token, stored in `SecretVault`

On `baybo gateway enable`, `AdminToken::mint_if_absent` either reads
the current token or generates a fresh 32-byte random value (hex-
encoded) and writes it under the vault key `gateway.admin_token` — the
same AES-256-GCM store the rest of Baybo uses. `gateway.admin_token` is
the only key the code reads or writes for the admin bearer. `token show`
reads,
`token rotate` overwrites. `uninstall` removes the service unit but
leaves the token in the vault; `token rotate` is the explicit way to
invalidate a leaked token. Because the vault requires the master
encryption key, the token's confidentiality rides on the same root
secret as every other credential in the project.

### Channel auth — vault-issued tokens (TUI, subprocess, tool)

The channel listener enforces a single header on every request:
`x-baybo-channel-token: <hex>`, looked up against the in-memory
`ChannelTokenTable`. Each entry carries a `ClientIdentity { pid, label,
bound_channel_type }`; the auth middleware maps the entry's `label` to
one of three `auth::channel::AuthedClient` variants by reserved label /
prefix:

- **`Tui`** — label equals `baybo_gateway::TUI_CLIENT_LABEL` ("tui").
- **`Tool`** — label starts with `TOOL_CLIENT_LABEL_PREFIX` ("tool/",
  e.g. `tool/browser`). The embedded tool sidecars (the browser MCP
  server today). Session-scoped like the TUI, so it **bypasses the
  per-channel pairing gate on `/v1/blobs`**, and it is **rejected from
  the channel-WS handshake** — tool sidecars don't register channels.
- **`Subprocess`** — any other label (e.g. `sidecar-telegram`). Carries
  `pid`, `label`, and the bound `channel_type`.

The flavours of token that end up in the table:

- **TUI token.** Generated on every `baybo gateway start`, written to
  the secret vault under the key
  `baybo_gateway::TUI_TOKEN_VAULT_KEY` ("gateway.tui_token"), and
  registered with the gateway's own pid + the reserved TUI label. The
  gateway holds the returned `TokenHandle` for the entire lifetime of
  `start`, so the in-memory entry is revoked the moment shutdown
  drops it. The vault row stays around between starts (the next start
  overwrites it), but a TUI presenting a vault value from a previous
  generation is rejected because the in-memory table has the new
  value.
- **Subprocess capability tokens.** Minted inside
  `ChannelSpawner::spawn` before `Command::spawn`, handed to the
  child via the `BAYBO_CHANNEL_TOKEN` env var, and revoked when the
  owning `ChildHandle` drops. The PID stored on the identity is the
  child PID and is retained for diagnostics (log lines,
  `/v1/status`) — it is *not* part of the auth check, since loopback
  TCP carries no kernel-attested peer credential and the token's
  uniqueness + same-UID-only delivery already cover the threat
  model.

`ChannelSpawner` also receives the shared `ProcessManager`. Its `ChildHandle`
owns both the capability token and a managed process-group guard: dropping it
revokes authentication and kills the sidecar tree, while the sidecar supervisor
still owns restart/backoff and explicitly waits after a stop.

For runtimes whose WebSocket client cannot set custom headers (any
WHATWG `WebSocket`, browser-style clients) the listener also accepts
`?token=<hex>` on the upgrade URL. The auth middleware strips the
query parameter from the request URI before the inner `TraceLayer`
runs so the secret never lands in structured logs.

#### Threat model

The vault-token scheme is a **workspace-binding** credential, *not*
a defence against a same-UID hostile process.

*Designed to reject*
- connections from a different Unix user — `<workspace>/state/channel.port`
  is `0o600` and the sqlite database backing the vault is kept owner-only
  by `baybo-storage` (`DB_FILE_MODE`, applied to the database and its
  WAL/SHM sidecars on every open), so another UID can't even locate the
  listener's port, let alone read the freshly-rotated TUI token. Both
  modes are load-bearing for this claim, not hygiene;
- cross-workspace mix-ups — every workspace has its own sqlite
  database with its own (master-key-encrypted) `gateway.tui_token`
  row, so a TUI pointed at workspace B will never come up with the
  matching value for workspace A;
- stale reconnects after a gateway restart — the in-memory
  `ChannelTokenTable` is rebuilt empty on every start, so a TUI
  still holding the previous generation's token must re-read the
  vault.

*Not designed to defend against*
- a malicious process running as the same UID as the gateway. Such a
  process can read the sqlite file, recompute the master key (or
  read the env var that holds it), decrypt the row, and present the
  same token. Treat "same-UID local adversary" as out of scope for
  this mechanism — the practical tools are file permissions on the
  vault + master-key file, service-manager sandboxing, and OS-level
  isolation (seccomp, sandbox-exec, etc.).

The same caveat applies to subprocess tokens: a same-UID process can
read `/proc/<pid>/environ` on Linux and lift the env-var-delivered
token. They are workspace/lifetime binding, not hostile-process
resistance.

Token comparison differs by listener:

- **Admin bearer** is compared in constant time:
  `auth::admin::require_admin_token` runs the presented token through
  `baybo_gateway::constant_time_eq` against the expected value
  (`auth/admin.rs`).
- **Channel token** is *not* a constant-time compare, by design.
  `ChannelTokenTable::lookup` is a plain `DashMap::get(token)`
  (`auth/token.rs`) — the token is the map key, so matching it goes
  through the hash-map probe rather than a fixed-time byte comparison.
  This is an accepted trade-off, not a gap: the token is 256 random bits
  (hex-encoded) delivered over a loopback-only, same-UID surface, so a
  hash-probe timing side-channel on a high-entropy key is not a realistic
  recovery vector. Timing-safe equality is reserved for the admin bearer.

`baybo_gateway::constant_time_eq` is wired on the admin bearer path only,
deliberately per the above. `/healthz` and `/readyz` skip auth on both
listeners.

### Read-only SuperAgentSession

Authenticated owner history and WS subscriptions use the stored
[SuperAgentSession binding](session.md#superagentsession-binding). A scoped
read handle supplies history, point lookups and compaction boundaries.
The renderer carries the delivery reference on its message bubble, even
when a work block shares its ordinal. Normal Chat input checks
writability before deduplication, optimistic echo or forwarding, including
each row of a batch. See [SuperAgentSession sync](../sync-protocol.md#read-only-superagentsession)
for receipt matching and recovery.

`SuperAgentSessionPush::subscribe(&inbox, quiet_hours)` binds the session ID,
new assistant ordinals and the quiet-hours watch. The Gateway currently
keeps quiet hours off and holds the sender for the dispatcher's lifetime.
It passes this subscription alongside Turn and ask events to `push::spawn`
before starting the inbox. After a successful append the
Actor publishes the ordinal directly. The dispatcher checks the stored
owner binding and reads the exact assistant row. User inputs, duplicates
and suppressed notifications produce no wake-up. During quiet hours only
the newest wake-up is retained. Losing the policy disables this source
while ordinary Turn and ask pushes continue. Push is best effort. History
stays durable across lag or shutdown.

The [owner API](#super-agent-owner-api) and [session inbox](super-agent.md#superagentsession-inbox)
share the same receipt event. [Gateway startup](bootstrap.md#owner-work)
automatically binds both to the same owner and scheduler.

### Web/device chat auth — bearer plus identity claim

Browser chat tabs use the same admin bearer as the rest of the React
dashboard. REST calls carry `Authorization: Bearer <admin_token>`.
Browser `WebSocket` cannot set request headers, so the web client opens
`/v1/channel-ws?token=<admin_token>` on the admin listener; admin auth
validates the bearer, strips the query token before tracing, and marks
the request as `AuthedClient::Web`. The WebSocket Register handshake
then constrains that identity to the reserved `owner` chat channel.

Direct device clients add `x-baybo-device-id: device-<hex(ed25519 pub)>` on every
`/v1/*` call. The header is only an identity claim: admin auth accepts it
only when the bearer is either the admin token or the matching approved
device token in `DeviceStore` — which stores only
`hash_auth_token(bearer)` (a `sha256:`-tagged digest), so the lookup hashes
what was presented and compares digests. The plaintext bearer exists once, in
the pairing response that hands it to the device, and is not recoverable from
storage. Once accepted, the request is tagged
as `AuthedClient::Device { device_id }`; chat REST and `/v1/channel-ws`
resolve to the shared `owner` chat channel (device auth must register as
`owner`, the same channel the web dashboard uses), and `/v1/blobs` stamps
uploads with `device:<device_id>`.
Relay-mode device clients reach the same `v1_router_and_spec()` surface through
the Noise-authenticated API tunnel. After the IK device handshake, the
gateway injects `Authorization: Bearer <the gateway's own admin token>` plus
`x-baybo-device-id` before dispatching into the in-process router, so relay
and direct requests resolve identity through the same admin auth path. It
presents the admin token rather than the device's because the device's is not
recoverable (only its digest is stored) — and should not be: the IK handshake
already authenticated the caller, and the admin-token + device-id branch of
admin auth exists precisely to carry an already-established `Device` identity
through the middleware instead of bypassing it.

The loopback channel listener remains channel-token-only for the TUI,
tool sidecars, and subprocess sidecars. The admin listener's co-hosted
channel subrouter no longer accepts web-specific channel tokens.

### Admin auth — bearer token, URI sanitisation before tracing

`auth::admin::require_admin_token` accepts `Authorization: Bearer
<token>` first and falls back to `?token=<token>` for embedded links
(SSE streams opened from a browser, quick-copy `curl`s). Comparisons
run through `constant_time_eq`. After a successful compare the
middleware strips `?token=` from the request URI in place so
`tower_http::trace::TraceLayer` never sees the token in structured
logs.

### `LeakDetector` rule is attached at construction, not at mint

`LeakDetector::add_rule` takes `&mut self`; the detector is shared as
`Arc<LeakDetector>` across every manager once the runtime is wired, so
there is no way to register a new redaction rule after construction.
`gateway_cmd::start` therefore opens the vault once *before* tracing
init: it reads or auto-mints the admin token, generates the fresh TUI
token + writes it to `gateway.tui_token`, and only then calls
`runtime::build_leak_detector` with both values registered as
`LeakAction::Replace` rules. The same `Arc<LeakDetector>` is then
forwarded into `build_managers`, so the runtime graph's
`SecurityGateway` redacts both credentials on every log surface.

### Sidecar owns the outbound pump

Each accepted WS upgrade builds one `Sidecar`
(`src/channel/adapter.rs`). The struct owns a
`mpsc::Sender<Frame>` (the outbound frame mpsc) plus a translator task
that converts `SessionEvent` → `Frame` and forwards it onto the same
mpsc. The channel already exists (installed at boot); `Sidecar::build`
resolves it from the registry and calls
`Channel::attach(Arc<Connection>)`, returning the `Sidecar` itself
(it does *not* hand an `Arc<Channel>` to a `register` call). The
approval gate lives on the `Channel`, not the connection — the boot-time
registry wiring installs a type-level gate into the shared
`ApprovalGateMap`. A single pump task drains the receiver and writes each
frame to the WS sink with
[`wire::encode`](../../crates/wire/src/lib.rs) (`rmp_serde::to_vec_named`) —
everything fans *in* to the mpsc, the pump is the only thing that
touches the socket. On disconnect `Sidecar::shutdown()` detaches the
connection from the channel and drops the last `frame_tx` clones, so the
pump exits cleanly without a separate stop signal.

A `Sidecar` that is never wound down that way — the relay chat leg's
normal ending, since `LegDedup::install` and `legs.shutdown()` both
**abort** the leg task — gets the same cleanup from the `LegTeardown`
guard field's `Drop`, which detaches and then aborts the pump. Both
halves matter: leaving the connection attached keeps an `Arc<Connection>`
alive in the channel, and its `GatewaySink` holds clones of the very
senders the pump and translator are waiting to see closed, so neither
ever exits and the pump keeps the socket's write half and its keepalive
running against a peer that is gone.

### Tool approval over the sidecar WS

Each `Channel` is born at boot with its own `baybo_human_ask::ChannelAskGate`
over the channel's `AskQueue` (the `AskSurface` on
`crates/channels/src/channel.rs`), built in `src/channel/boot.rs::
build_channel`. `install_channels` / `install_channel` / `build_channel` take
the shared `Arc<AskCore>` + `AskQueues` and **fetch** the channel's queue via
`queues.get_or_create(channel_type)`, so a queue the boot reload already filled
is the one the channel attaches to; the lazy install of an out-of-tree channel
(`resolve_or_install_channel`) reads both off `WsChannelState`, which copies
them from `GatewayDeps`. When a tool call hits the gate the ask is written to
the `human_asks` ledger and pushed on the queue. Frames come from the queue
watchers `build_channel` installs, not from the gate: `AskRaised` dispatches
`SessionEvent::ApprovalRequested` or `SessionEvent::QuestionAsked` through the
channel's fan-out so every subscriber of the call's session sees it; every
`AskClosed` dispatches `SessionEvent::AskResolved` (→ `Frame::AskResolved`),
carrying the `decision` when a human decided an approval, so all frontends drop
the card however it closed and can label the step with what was decided. A
per-session pending-edge watcher broadcasts the `SessionPatch.awaiting_human`
list mark. Clients echo `ResolveApproval { ask_id, decision }` for approvals or
`AnswerQuestion { ask_id, reply }` for questions; the inbound loop checks the
ask is on this connection's channel queue and calls `HumanAskManager::resolve`,
which claims the decision/answer in the ledger first and then removes the entry
(the watchers do the broadcast). A resumable ask waits until a human answers it
or a verb abandons it (`/stop`, a card close, a new message past a dead ask); a
non-resumable `DuringExecuteNonResumable` approval expires after
`DURING_EXECUTE_APPROVAL_TIMEOUT` (30 min). A process exit or idle release
leaves resumable asks pending for the next boot or Resume turn (see
[`human-ask.md`](human-ask.md)). The board's
`POST /projects/{id}/issues/{n}/approvals/{ask_id}` resolves through the
same verb, for a pending `Approval` row raised by that issue's session.

The ask push relay (`push/ask.rs`, `AskPushRelay`) is built in
`build_managers` and installed on the `owner` channel before the boot
reload, so a re-queued dead ask pushes once for a session nobody has open;
`gateway_cmd` takes its stream off `ManagerGraph.ask_push_stream` when it
spawns the push task.

Approvals and questions resolve through `ChannelGates` (`ApprovalGateMap` +
`QuestionGateMap` keyed by `ChannelType`), with a second **session-level** tier
on approvals (`(ChannelType, SessionId)`) for session-scoped clients;
`ApprovalGateMap::get` tries session-level first, then type-level, then
falls back to the fail-closed `AutoDenyGate` (`crates/tools/src/
approval.rs`), while `QuestionGateMap` is populated only for
the owner and TUI channels listed by `question_channels()`. Because the gates live on the
long-lived channel rather than on a connection, a client reconnecting does not
lose pending asks — a resubscribe re-delivers the full card sets in the
`SubscribeState` bundle's `pending_approvals` and `pending_questions` halves
(see the `Frame::Subscribe` handler), and a multiplexed sidecar, which has no
`SubscribeState`, is re-sent every pending approval on its queue right after
it registers.

### Gateway DTOs and shared model types

Administrative trace labels include `super_agent_work` and
`super_agent_run`. Turn DTOs include results and diagnostics for all
origins. The background jobs dashboard shows command and task summaries
for every parent. Chat attachment and
subscription use [`SessionManager::lookup_for_chat`](session.md#worker-sessions)
before checking the channel. The TurnState projector requires a resolved
session, so a preallocated Turn with no session row emits no Chat frame.
Chat and push exclude Worker roots and their native children.
The default list, attachment, badge count and both push paths share
`TriggerSource::is_chat_conversation`. The operator list can additionally
show private Cron workspaces. Subagent detail, sync and listing go through
[SessionManager's lineage checks](session.md#root-session-ancestry).
Batch read and hide validate all IDs before writing. A Worker ID returns
the same 404 as a missing session, even on the owner channel.
No public Worker dispatcher is installed.

Route handlers call the manager `pub async fn` methods directly
(`SessionManager`, `TurnLifecycle`, `CronScheduler`,
`TraceStore`, `SkillRegistry`, `ToolRegistry`) and serialise into DTOs
defined in `crates/gateway/src/api/dto.rs`. CLI handler output is not
reused — those are built around `CommandContext` + `OutputFormat` and
would force a cross-crate refactor of every `crates/cli/src/commands/`
module. The duplicated surface is small and the independence is worth
more than the line count saved.

The gateway uses the shared `baybo-model` types directly for the `AskUser`
step summary, its questions, and their options. These types derive
`utoipa::ToSchema` in `baybo-model` and keep their published `ChatAsk*`
schema names. Gateway-specific representations use DTOs with
`From<Domain>` conversions. `api/dto.rs` holds the shared envelopes
(`ListResponse`, `ErrorBody`) and the mirrors for the CLI-parity
families (status, config, llm, cron, channels, turns, traces, logs,
analytics, tools); the handler modules define their own endpoint DTOs the same
way, next to the routes that serve them (`admin/chat.rs`,
`admin/projects.rs`, `admin/agents.rs`, `admin/deck.rs`,
`admin/push.rs`, `admin/mobile.rs`, `admin/project_team.rs`,
`admin/skills.rs`). Mirror
types keep their bare name (`Turn`, `CronJob`, `ChannelType`, …) so the
generated OpenAPI schemas — and the TypeScript types downstream — are stable
across the refactor. Adding a field to a domain type now requires an
explicit edit wherever that type's mirror lives to surface it on HTTP;
that's a feature, not a bug, because the drift test below will force
the question.

### OpenAPI spec generation and the TypeScript client

`admin/mod.rs::v1_router_and_spec()` returns `(Router<AdminState>,
OpenApi)` in one call: the submodules each expose `OpenApiRouter`s
carrying their `#[utoipa::path]`-annotated handlers, `AdminApiDoc`
seeds the `info` + `tags` block, and `split_for_parts()` emits both
the axum `Router` and the finished `OpenApi` document. `server.rs`
wires state and auth; `api/openapi.rs` mounts `GET /v1/openapi.json`
as a last step so the same document the test below writes to disk is
also served live.

The document is checked in at `docs/openapi.json` and kept honest by
`crates/gateway/tests/openapi_spec_sync.rs`: the test regenerates the
spec from `v1_router_and_spec()` and compares byte-for-byte. On
intentional surface changes, run with `UPDATE_OPENAPI=1 cargo test -p
baybo-gateway --test all openapi_json_is_in_sync` to rewrite the
snapshot. A drifted spec fails CI, which guarantees the frontend can
regenerate types without hitting a stale file.

The frontend consumes the spec through two tools:

The `/v1/logs` surface has two endpoints:

- `GET /v1/logs` — paged snapshot from `LogBuffer::query` (filter by
  `level`, `q`, `since`, `until`, `limit`, `offset`; `total` is
  independent of pagination).
- `GET /v1/logs/stream` — SSE stream subscribed to the same buffer's
  `broadcast::Sender`. The stream first emits an SSE comment (`: ready`)
  so the browser's `EventSource` fires `open` even on an idle system.
  Each captured record that matches the query params then ships as an
  `event: log` frame with `LogEntry` JSON as `data`. Back-pressure is
  bounded: a client that falls behind receives an `event: lagged` with
  the drop count, then resumes. Two terminal events also exist: an
  `event: error` (sent if a record fails to encode, then the stream
  ends) and an `event: end` (sent when the buffer's sender is dropped).
  The admin auth middleware accepts `?token=…` as a fallback because
  `EventSource` can't set headers; the webui's Live toggle uses it for
  real-time tail without polling.

- `openapi-typescript` (`npm run gen:api`, also wired into `npm run
  build`) reads `docs/openapi.json` and writes
  `app/web/src/api/schema.d.ts` — a pure `.d.ts` with `paths` and
  `components` maps. No runtime code is emitted.
- `openapi-fetch` consumes that schema type at runtime. The thin
  wrapper in `app/web/src/api/client.ts` (`createAdminClient({ baseUrl,
  token })`) returns a typed `Client<paths>` with Bearer auth
  pre-applied. Every admin call the UI makes therefore has request
  paths, params, body shape, and response variants checked by `tsc`
  against whatever the Rust router actually exposes.

This gives a two-step drift alarm: (1) Rust test fails if the spec
drifted from the router; (2) `tsc` fails in the web build if
`schema.d.ts` was regenerated but a caller still uses the old shape.
The web bundle is unauthenticated by design (see "WebUI" below), so
the generated client is only a convenience for the operator's
browser — `/v1/*` still enforces `require_admin_token`.

### WebUI — embedded React dashboard, no `rust-embed`

The admin TCP listener doubles as a web frontend. Sources live at
`app/web/` (React 19 + TypeScript + Vite + Tailwind v4 +
react-router, neo-brutalist style). `crates/gateway/build.rs` walks
the relevant `app/web/` source inputs (`src/`, `index.html`,
`package.json`, `tsconfig*.json`, `vite.config.ts`,
`docs/openapi.json`, and the pnpm lock/workspace files). If those
inputs changed since the last successful web build, it runs
`pnpm --filter baybo-web build`; otherwise it reuses the existing
`app/web/dist/`. It then zstd-compresses each emitted asset and writes
`$OUT_DIR/webui_assets.rs` with a static asset table pairing the path,
pre-computed MIME string, and compressed bytes (`html`, `js`, `css`,
`svg`, `png`, `ico`, fonts, fallbacks). No `rust-embed`, no
`mime_guess`; `api::webui` lazily decompresses the table into memory on
the first request and then serves the cached bytes afterward.

`api::webui::serve` is mounted via `Router::fallback` so `/`,
`/assets/...`, and any unmatched path resolve to a baked asset while
`/healthz`, `/readyz`, and `/v1/*` keep their explicit handlers.
Unknown non-asset paths fall back to `index.html` so SPA deep links keep
working if we ever move off `HashRouter`. Requests under `/assets/`
that miss return **404** instead of SPA-falling-back — this prevents a
stale `<script src="/assets/index-OLDHASH.js">` on a cached
`index.html` from being served as `text/html` and tripping the browser's
strict-MIME guard (which manifests as a blank page after a rebuild).
`index.html` is sent with `Cache-Control: no-cache` so bundle-hash
changes take effect on the next load; hashed `/assets/*` carry
`public, max-age=31536000, immutable`.

The bundle is unauthenticated on purpose: the embedded HTML/JS carries
no server-side capability, and every privileged data path still goes
through `/v1/*` behind `require_admin_token`. Treating the webui as a
static inert asset rather than a privileged surface keeps the bearer-
token contract simple — tokens gate data, not pages.

Admin API calls from the web bundle go through the typed client at
`app/web/src/api/client.ts`, which wraps `openapi-fetch` with a
`Client<paths>` derived from the checked-in OpenAPI document. See the
"OpenAPI spec generation and the TypeScript client" design note above
for the regeneration flow.

Release flow:

```bash
pnpm install
pnpm --filter baybo-web build
cargo build --release -p baybo-gateway
```

If the tracked web inputs changed, `build.rs` attempts
`pnpm --filter baybo-web build` automatically during `cargo build`. If
that build fails or the frontend toolchain isn't available,
`build.rs` falls back to the existing `app/web/dist/`; if no dist exists at
all, it writes a one-line placeholder `index.html` so backend-only
development still compiles.

**Dev flow (HMR)**: rebuilding the gateway on every frontend tweak is
slow, so for UI iteration run the two sides separately:

```bash
# terminal 1 — debug gateway, admin listener on 127.0.0.1:8888
cargo run -- gateway start

# terminal 2 — Vite dev server with HMR on http://localhost:5173
cd app/web && npm run dev
```

`app/web/vite.config.ts` proxies `/v1`, `/healthz`, and `/readyz` to
`127.0.0.1:8888`, so the browser only talks to the Vite origin. This
avoids the CORS path entirely — `AdminAuthProvider` keeps `baseUrl =
window.location.origin` (the Vite origin), and bearer-token auth
still works end-to-end because the proxy forwards the `Authorization`
header. If you need to point the web bundle at a gateway on a
different origin (e.g. running `npm run dev` against a remote gateway),
add that origin to `gateway.cors_allowed_origins` in `baybo.json` and
use the LoginScreen's **Advanced → Gateway base URL** field to
override the stored `baseUrl`.

### Platform installers behind Cargo features

```
default      = ["linux", "macos"]
linux        = []              # systemd installer — renders ~/.config/systemd/user/baybo-gateway.service
macos        = []              # launchd installer — renders ~/Library/LaunchAgents/com.baybo.gateway.plist
test-support = ["baybo-llm/test-support"]  # cross-crate test helpers (CLAUDE.md gating rule)
```

One feature per OS. Any future OS-specific gateway code (beyond the
service installers) should reuse the same flag rather than introduce a
narrower one — builds stay legible with a single knob per platform.

The factory `installer::for_current_platform(user_mode)` returns the
matching impl or `InstallerError::Unsupported(os)` when no installer is
compiled in. Every installer implements the same trait:

```rust
trait ServiceInstaller {
    fn unit_path(&self) -> PathBuf;
    fn render_unit(&self, ctx: &InstallContext) -> String;
    fn install(&self, ctx: &InstallContext) -> Result<PathBuf>;
    fn enable(&self) -> Result<()>;
    fn restart(&self) -> Result<()>;
    fn disable(&self) -> Result<()>;
    fn uninstall(&self) -> Result<()>;
    fn status(&self) -> Result<ServiceStatus>;
    // Defaulted — only launchd overrides the first four.
    fn log_dir(&self, workspace_logs: &Path) -> PathBuf;
    fn logs_hint(&self, log_dir: &Path) -> String;
    fn preflight(&self, ctx: &InstallContext, wait: Duration) -> Result<()>;
    fn preflight_notice(&self) -> Option<&'static str>;
    fn open_access_settings(&self, ctx: &InstallContext) -> bool;
    fn confirm_started(&self) -> Result<()>;
}
```

`render_unit` is deliberately separate from `install` so tests can
snapshot the rendered output without writing to disk.

### `ExecStart` resolution is explicit, not implicit

`installer::resolve_exec_start(explicit)` follows a strict precedence:
`--exec-start` flag → `which baybo` on `$PATH` → `std::env::current_exe()`.
Under `cfg(debug_assertions)` with no flag the resolver **refuses** with
a clear hint: `target/debug/baybo` disappears after `cargo clean`, and
an installed service pointing at it would break silently. This is a
real footgun from early versions and the refusal is intentional.

`BAYBO_CONFIG_PATH` is captured at install time and embedded as
`Environment=BAYBO_CONFIG_PATH=...` in the systemd unit (or as an entry
under `EnvironmentVariables` in the launchd plist). systemd does not
inherit the invoking shell's env, so the capture is load-bearing.

### `PATH` is generated, never snapshotted

The same "no inherited env" rule bites harder for `PATH`, and silently:
a systemd **user** unit runs with the user manager's default
(`/usr/local/bin:/usr/bin`), so every host tool installed under `$HOME`
— `bun`, `uv`, the external-agent CLIs — is missing from the daemon
while the operator runs them fine from their own shell. Both generators
therefore emit a `PATH`, built by `installer::resolve_service_path()`.

It is derived from **need**, not inheritance: walk the installing
process's `PATH` in order, keep only the dirs that actually contain one
of `SERVICE_PATH_TOOLS` (the runtime inventory in
[`docs/external-commands.md`](../external-commands.md)), then append the
system bin dirs. Keeping `PATH` order means the service resolves the
same `bun` the operator's shell does; keeping only tool-bearing dirs is
what makes the result durable.

Snapshotting the operator's `PATH` whole was rejected. A real one is
20+ entries of toolchain shims, SDK dirs and editor-server paths whose
names embed a commit hash or version — they rot on the next upgrade, and
baking them into a unit file means nothing notices. On the machine this
was designed against, generation kept 2 of 15 non-system entries and
dropped every hash-bearing one. Probing the login shell
(`$SHELL -lc 'echo $PATH'`) was rejected too: it runs the operator's rc
files at install time, and this repo's own `.zshrc` sources `$PWD/.env`,
which would make the generated `PATH` depend on the directory `install`
happened to run from.

The complement lives in `baybo_process::HostTool`, which falls back to
the well-known per-user install roots when `PATH` misses. That is what
rescues a unit installed *before* this existed — the population a
generator change cannot reach, because their unit file is already on
disk. Repair those by re-running `baybo gateway install`, or with a
`baybo-gateway.service.d/` drop-in.

### `--system` names the account, or refuses

A `[Service]` block with no `User=` runs as **root**. The paths baked
into that same unit, though, came from whoever ran the install —
`log_dir` from `config.workspace.path`, `config_path` from the invoking
env. So the natural default was a root daemon writing a user-owned
workspace, leaving root-owned `storage.db`, vault and `personas/` that
the user's own CLI and TUI can then no longer write.

`installer::resolve_service_user()` resolves the account and
`InstallContext.run_as` carries it; `Some` renders `User=`, `None` (a
per-user install) renders nothing, because a user unit naming an account
is an error. `Group=` is deliberately never emitted — systemd defaults
it to the user's primary group, which is both what we want and the one
thing we cannot get wrong.

The resolution order is `--run-as` → `SUDO_USER` → `PKEXEC_UID`, and
`getuid()` is deliberately **absent** from it: `--system` writes
`/etc/systemd/system`, so it only succeeds when already root, which
makes `getuid()` return 0 in every real invocation — `User=0` is root,
i.e. exactly the bug. When nothing resolves (a plain root login, a
container, a provisioning script) the install **fails** before writing
anything rather than falling back to root. A root-owned deployment
stays reachable, just never by accident: `--run-as root`.

Note `--system` is a no-op shape on macOS — `for_current_platform`
returns the `LaunchdInstaller` either way, and a LaunchAgent already
runs as the user. `run_as` is ignored there.

### A service that cannot start is never reported as installed

Every step of the old flow reported success for a gateway that had never
run: `install` wrote the unit, `enable` loaded it, and `status` printed
`Running` — while launchd had respawned it 68 times, each exiting
`EX_CONFIG`. The first symptom was a paired phone that could not send a
message. Four things close that gap, and the shell-vs-service distinction
underlies all of them: **the installing shell has privileges the service
does not**, so nothing checked from that shell says anything about the
service.

- **`status` reads liveness, not registration.** launchd's `status` parses
  `launchctl print gui/<uid>/com.baybo.gateway`: a `pid` means `Running`;
  no pid with a non-zero `last exit code` is `ServiceStatus::Crashing`.
  `launchctl list` containing the label only proves the job is loaded, and
  a job in a restart loop is loaded. Only fields one tab deep are read —
  nested dicts repeat keys like `state` and `pid`. `status` prints a
  sentence (and the log path when crashing), not the enum's `Debug`.
- **`enable` / `restart` confirm the start** (`confirm_started`). launchd
  compares its `runs` counter across a `START_SETTLE` window rather than
  sampling a pid once: a crash-looping job HAS a pid on every respawn, so a
  single sample can say yes to a gateway that never stays up. systemd's
  default sleeps the same window and requires `is-active`.
- **Service logs live in `~/Library/Logs/baybo`** on macOS
  (`LaunchdInstaller::log_dir`), never the workspace. launchd opens
  `StandardOutPath` / `StandardErrorPath` itself, before exec'ing baybo,
  and a background job may not touch an external volume (or `~/Documents`,
  `~/Desktop`, iCloud, a network share) without a TCC grant. With the
  workspace there the job died `EX_CONFIG` before baybo ran and left no log
  line anywhere — and granting baybo Full Disk Access does not fix it,
  because it is launchd opening the file.
- **`install` runs `baybo gateway preflight` under launchd first** and
  refuses to write the unit if it fails. The probe is a one-shot job with
  its own label (`com.baybo.gateway.preflight`), the gateway's exact
  binary and environment, and logs in a temp dir; it reads the config
  outright (`Path::exists` folds a privacy denial into "no such file", so
  `load_config` would report a missing file) and creates and removes a file
  in the workspace root. `preflight` is a hidden subcommand and is
  dispatched before `load_config` for the same reason.

The probe sees three TCC outcomes, and they need different handling:

| What the probe does | Meaning | `install` says |
|---|---|---|
| exits 0 | allowed (or nothing protected) | proceeds |
| exits with `Operation not permitted` | a decision exists and it is no | the Settings route (Files & Folders, or Full Disk Access), or move the workspace |
| **hangs inside `open()`** | nobody has decided yet — macOS is showing a dialog and holds the call until it is answered | look for the dialog and click Allow; Settings as the fallback |

The hang is why the first probe's wait is long when someone is at the
keyboard (`PREFLIGHT_PROMPT_WAIT`, 120s): killing the probe takes the
dialog down with it, and a short timeout would re-pop it on every retry.
Clicking **Allow** on that dialog is enough — Full Disk Access is not
required. Unattended (stdin not a TTY) the wait is 30s and a failure just
exits with the remedy. Attended, after a denial `install` opens the Full
Disk Access pane, reveals the binary in Finder so it can be dragged in,
and re-probes until the grant lands. There is **no programmatic grant**:
the TCC database is SIP-protected, `tccutil` can only reset, and only an
MDM profile can pre-approve — so guiding the operator is the most an
installer can do.

A binary *itself* on an external volume hangs too, earlier — dyld is the
one parked in `open()` — and surfaces the same way.

Any TCC grant is attributed to the binary's code signature. Release
binaries are currently ad-hoc signed, so an upgrade is a new identity and
the grant may need repeating; a Developer ID signature would carry it.

### Signed local upgrades on macOS

For a running per-user gateway at `~/.local/bin/baybo`, build from a trusted
checkout and run the deployment script after each build.

```sh
pnpm install --frozen-lockfile
BAYBO_REQUIRE_SIDECARS=1 cargo build --release --locked -p baybo
scripts/deploy-macos.sh
```

The script signs a copy with the identifier `com.baybo.gateway`. If the login
keychain has several Apple Development certificates, use
`security find-identity -v -p codesigning` and set `BAYBO_MACOS_SIGN_IDENTITY`
to the chosen certificate's 40-character fingerprint. Keep using the same
identity. The first switch from ad hoc signing may require a new grant.
Later deployments check that both signatures satisfy each other's
[designated requirements](https://developer.apple.com/documentation/technotes/tn3127-inside-code-signing-requirements).

The previous process keeps serving during a one-shot launchd check of the
signed executable with the installed agent's environment. Allow volume
access if prompted. If the check fails or times out, the script restores the
previous executable. The installed LaunchAgent plist stays unchanged.
Running the public installer or copying a Cargo build directly over the
signed binary replaces its signing identity.

### Service unit hardening — no restart-loop footgun

Both unit files include a small restart delay (`RestartSec=2s` on
systemd, `ThrottleInterval=2` on launchd). The per-workspace singleton
lock (`crates/workspace/src/singleton.rs`) will reject a second `start` invocation that
fires before the previous process has unwound; without the delay a
restart loop can thrash the lock. The systemd unit also sets
`TimeoutStopSec=30s` to match `GatewayConfig::shutdown_grace_secs`.

### Direct carriers need host networking in a container

A relay binding's carrier runtime (`channel/carrier/`,
[`direct-carriers.md`](mobile/direct-carriers.md#gateway-a)) binds one UDP
socket per family and punches the phone's candidates from it. A gateway in a
container needs host networking for direct UDP: on a bridge network the host's
NAT can confirm conntrack state for the phone's early inbound punch before the
gateway's own first outbound one, and it then remaps the gateway's port.

## CLI Surface

All commands live under `baybo gateway` and are shell-only by policy —
`crates/cli/src/slash.rs` excludes `gateway` from the slash menu and
`slash_admissible()` rejects it ("run it from a shell"), since it controls
the server process. The `Gateway` arm also returns `UnknownCommand` from
the normal dispatcher because `crates/baybo/src/main.rs` intercepts it
before dispatch.

| Subcommand                                | Effect                                                                                               | Mutating |
| ----------------------------------------- | ---------------------------------------------------------------------------------------------------- | -------- |
| `start`                                   | Run the server in the foreground. Prints the dashboard URL (`http://<bind>`) and the admin token on separate lines — deliberately not a `?token=` URL, which would leak the token into the access log. | —        |
| `install [--system] [--exec-start <p>]`   | Write the platform service unit. A user-mode install prints `baybo gateway enable` as the next step. `--system` flips from user mode to root/system-wide. | yes      |
| `enable`                                  | Mint the auth token if absent, enable the service for autostart, and start it immediately.            | yes      |
| `restart`                                 | Restart the installed user service through the platform service manager.                              | yes      |
| `disable`                                 | Disable autostart and stop the service immediately, leaving the unit file installed.                  | yes      |
| `uninstall [--yes]`                       | Remove the service unit. The vault token is left in place; use `token rotate` to invalidate a leaked one. | yes      |
| `status`                                  | Report `NotInstalled` / `Installed` / `Enabled` / `Running` / `Unknown`.                              | —        |
| `token show`                              | Print the current token. Errors if none minted yet.                                                   | —        |
| `token rotate [--yes]`                    | Overwrite the token with a fresh 32-byte value.                                                       | yes      |

The handler lives in `crates/baybo/src/gateway_cmd.rs` and uses the `boot::` helpers
to build a throwaway `SecretVault` when a subcommand needs it. `start`
acquires the per-workspace singleton, opens the vault to read the admin
token and mint a fresh TUI token, builds the manager graph via
`runtime::build_managers` + `wire_router`, binds the admin and channel
listeners, and drives them under a shared `ShutdownSignal`.

## HTTP API

Routes are split between the two listeners. `/healthz` and `/readyz`
live on both; every other authenticated route goes through the
listener-specific auth middleware.

**Admin listener (TCP, bearer token)** — `auth::admin::require_admin_token`:

```
GET    /healthz                         liveness (no auth)
GET    /readyz                          managers ready (no auth)
GET    /v1/status                       baybo status mirror
GET    /v1/config                       redacted config snapshot (read-only)
PUT    /v1/config                       { path, value } → 200 { path, written_to, requires_restart }
DELETE /v1/config                       { path } → 200 { path, written_to, requires_restart }

POST   /v1/config/reload               re-read config; hot fields applied live → 200 ReloadOutcome
GET    /v1/turns                        ?session=&status=&limit=&cursor=  (cursor pagination)
GET    /v1/turns/:id
POST   /v1/turns/:id/cancel
GET    /v1/background-jobs              long-running background job list

GET    /v1/super-agent/session          resolve the owner conversation
POST   /v1/super-agent/inputs           accept explicit owner input
GET    /v1/super-agent/inputs/:receipt_id
GET    /v1/super-agent/work             ?cursor=&limit=
GET    /v1/super-agent/dispatch
PUT    /v1/super-agent/dispatch
GET    /v1/super-agent/work/:id
POST   /v1/super-agent/work/:id/cancel

GET    /v1/cron                         ?deleted=  live jobs; deleted=true serves the recycle bin
POST   /v1/cron                         { schedule, user_id, channel?, text, timezone, origin_session_id?, preflight? }
POST   /v1/cron/preflight/test          { command, workdir?, timeout_seconds?, secret_env? } → runs Bash on the gateway host with the named user secrets and returns the result
GET    /v1/cron/:id                     resolves a job live or deleted
PATCH  /v1/cron/:id                     { title?, prompt?, schedule?, timezone?, preflight? } partial edit → 200 the edited job
DELETE /v1/cron/:id                     move to the recycle bin: stops firing, leaves the list, row survives
POST   /v1/cron/:id/pause               status → disabled, next trigger cleared
POST   /v1/cron/:id/resume              status → enabled, next trigger recomputed from now (no backfill)
POST   /v1/cron/:id/restore             out of the recycle bin, with the status it was deleted with
PUT    /v1/cron/:id/pin                 { pinned } — lift this job's cron group to the chat list's Pinned block; 204

GET    /v1/traces                       ?q=&status=&kind=&since=&until=&min_turns=&sort=&ascending=&limit=&offset=  filtered session summaries
GET    /v1/traces/:session_id           session overview (message log + turn summaries)
GET    /v1/traces/:session_id/lineage   every subagent session descended from this one, flattened, each with its attach point and turn summaries
GET    /v1/traces/:session_id/turns/:turn_id  per-turn step/span tree
GET    /v1/traces/tool-sets/:hash       tool definitions an LlmCall span's `tools.hash` names
GET    /v1/traces/:session_id/spans/:span_id/context  where one LLM call's input tokens went

GET    /v1/skills
GET    /v1/tools
GET    /v1/channels                     read-only registry list

GET    /v1/agents                       agent-profile list
POST   /v1/agents                       create an agent profile
GET    /v1/agents/:agent_id
PUT    /v1/agents/:agent_id             edit an agent profile
PUT    /v1/agents/:agent_id/name        { name } → rename; 204
PUT    /v1/agents/:agent_id/model       { llm, model, reasoning_effort } → replace this agent's whole LLM pin (each null ⇒ inherit); 204
GET    /v1/agents/:agent_id/soul        the agent's SOUL.md (personality, tone) + its content version
PUT    /v1/agents/:agent_id/soul        replace SOUL.md; a stale `version` is 409 → 200 the new version
GET    /v1/agents/:agent_id/identity    the agent's IDENTITY.md self-image (name, creature, vibe, emoji, avatar)
PUT    /v1/agents/:agent_id/identity    replace IDENTITY.md; a stale `version` is 409 → 200 the new version
PUT    /v1/agents/:agent_id/avatar      set the profile's avatar
DELETE /v1/agents/:agent_id

GET    /v1/llm                          currently active provider/model
GET    /v1/llm/models                   configured LLM entries + effective settings
PUT    /v1/llm/models/:name             edit an entry (hot-reloaded in-process)
POST   /v1/llm/models/:name/test        probe the entry's provider
PUT    /v1/llm/default                  set default-llm (hot-reloaded)
GET    /v1/llm/usage                    ?since=&until=  per-entry usage aggregates

POST   /v1/chat/sessions                create an owner chat session
GET    /v1/chat/sessions                ?include_hidden=&include_cron=  newest-first list
GET    /v1/chat/search                  full-text search across titles + transcript prose; newest first
GET    /v1/chat/sessions/:id            ?before_ordinal=&limit=  detail + transcript slice (+ last_llm pin); backward paging (backfill)
GET    /v1/chat/sessions/:id/sync       ?since_ordinal=&limit=  the one forward-recovery pull (difference after cursor, or newest-page baseline / rebase)
GET    /v1/chat/sessions/:id/messages   ?platform_msg_id=  per-send durability point lookup for the client outbox
GET    /v1/chat/sessions/:id/subagents  this session's direct subagent children, ascending
GET    /v1/chat/subagents/:id           a child's detail + transcript slice
GET    /v1/chat/subagents/:id/sync      forward-recovery pull for a child transcript
GET    /v1/chat/sessions/:id/usage      recorded model calls and tokens for this chat, including cached input
PUT    /v1/chat/sessions/:id/model      pin this session's LLM (re-pins live actor; null ⇒ default-llm)
PUT    /v1/chat/sessions/:id/pin        pin/unpin (lifts to the sidebar's Pinned block)
PUT    /v1/chat/sessions/:id/title      rename the conversation; 204
PUT    /v1/chat/sessions/:id/archive    archive/unarchive the session
PUT    /v1/chat/sessions/:id/read       clear the unread badge
POST   /v1/chat/sessions/read           bulk: advance every named session's read cursor to its newest ordinal; 204
PUT    /v1/chat/sessions/:id/folder     file into a folder (null ⇒ Uncategorized)
DELETE /v1/chat/sessions/:id            hide (row preserved); 204
POST   /v1/chat/sessions/hide           bulk hide (rows preserved); 204
POST   /v1/chat/sessions/:id/unhide     restore a hidden session
GET    /v1/chat/slash-manifest          slash commands for the composer's /-autocomplete
GET    /v1/chat/folders                 the conversation-folder tree
POST   /v1/chat/folders                 create a folder
PATCH  /v1/chat/folders/:id             rename / reparent a folder
POST   /v1/chat/folders/:id/move        move a folder under a new parent
POST   /v1/chat/folders/reorder         reorder folders among siblings
DELETE /v1/chat/folders/:id             delete (dissolves; member sessions ⇒ Uncategorized); 204

GET    /v1/push/params                  the gateway's Ed25519 push verifying key (hex) to delegate over
POST   /v1/push/register                register a direct-mode device push binding (device id + provider-tagged target + push_key + delegation)
POST   /v1/mobile/push-token            store a paired device's provider-tagged push target
GET    /v1/mobile/links                 the link table: each paired device's live legs by class and carrier, and its last direct offer

GET    /v1/deck                         live cards + latest snapshot per card (the deck paint source)
PUT    /v1/deck/layout                  apply the full layout ({ card_id, position, size } entries); 204
GET    /v1/deck/recycle                 soft-deleted cards, most recent first
POST   /v1/deck/cards/:card_id/enable   re-run the dry-run gate and start the service; 400 leaves it quarantined
POST   /v1/deck/cards/:card_id/disable  stop the card's service
DELETE /v1/deck/cards/:card_id          soft-delete into the recycle bin; 204
POST   /v1/deck/cards/:card_id/restore  out of the recycle bin (re-passes the dry-run gate first)
POST   /v1/deck/cards/:card_id/purge    hard-delete a recycled card: row, snapshots, bundle files
GET    /v1/deck/cards/:card_id/bundle   the card's frontend (card.html) for the deck shell
GET    /v1/deck/services/:card_id/openapi.json   the card's own op contract
POST   /v1/deck/services/:card_id/:op   invoke a card op (admitted against that contract first)

GET    /v1/projects                     ?include_archived=  boards, most recently touched first
POST   /v1/projects                     create a board; `workdir` is an absolute path to an existing repo, or omitted for one cut under the workspace's `work/`
GET    /v1/projects/:project_id         the board
PUT    /v1/projects/:project_id         edit it; 409 while archived
POST   /v1/projects/:project_id/archive { archived } → shelve the board or bring it back
GET    /v1/projects/activity            ?since_ms=  every board's live working count and its burn since that instant; boards with neither are absent
GET    /v1/projects/attention           boards with work stuck on the operator; boards with nothing waiting are absent
GET    /v1/projects/:project_id/issues  the whole board, column by column, in order
POST   /v1/projects/:project_id/issues  create a card; the board numbers and places it
GET    /v1/projects/:project_id/issues/:number          the card
PATCH  /v1/projects/:project_id/issues/:number          partial edit; omitted fields are unchanged
POST   /v1/projects/:project_id/issues/:number/move     { status, ordered_numbers } — one drag: where the card lands plus that column's full contents in their new order
GET    /v1/projects/:project_id/issues/:number/runs     every run of this card, newest first, priced
GET    /v1/projects/:project_id/issues/:number/runs/:attempt/transcript  the conversation that run worked in — a SESSION, so one agent's runs on a card share it
POST   /v1/projects/:project_id/issues/:number/runs/cancel  ask the board to call the run off: an executing one stops the way `/stop` stops a reply, one no executor claimed is cancelled outright; 204
POST   /v1/projects/:project_id/issues/:number/runs/retry   run the card again → 201 the new run
GET    /v1/projects/:project_id/issues/:number/events   the card's timeline, oldest first
POST   /v1/projects/:project_id/issues/:number/comments  record a comment → the timeline entry it became; optional client_msg_id UUID makes retries return the original row without repeating side effects
POST   /v1/projects/:project_id/issues/:number/approvals/:ask_id   answer the prompt with that ask id; 204
POST   /v1/projects/:project_id/issues/:number/read     this card's unread count resets; 204
POST   /v1/projects/:project_id/read    every card on the board reads zero; 204
GET    /v1/projects/:project_id/feed    ?before_ms=&limit=  the board's activity, newest first
GET    /v1/projects/:project_id/runs    the board's unfinished runs — which cards are working
GET    /v1/projects/:project_id/agents  this board's team, by handle
POST   /v1/projects/:project_id/agents  hire a teammate onto the board → 201
DELETE /v1/projects/:project_id/agents/:agent_id  take a teammate off the board

GET    /v1/analytics                    aggregated tokens / cost / sessions, with model / reason / reasoning-effort breakdowns
GET    /v1/logs                         paged snapshot from LogBuffer
GET    /v1/logs/stream                  SSE tail of the same buffer

GET    /v1/openapi.json                 live OpenAPI 3.1 document for the admin surface
```

`GET /v1/status` includes `server_key`, the lowercase hex encoding of the
gateway's persisted Noise X25519 static public key. It is a public, stable
gateway identity for client-side cache namespacing: it does not change with the
listen address, relay route, process restart, or admin-token rotation.

`/v1/chat/*` is the web-chat family (`api/admin/chat.rs`, OpenAPI tag
`chat`). Despite the admin/device bearer in front of these routes, they
read and write session rows and transcripts — the admin/channel split is
by credential, not by "session data never touches admin". The web client
uses the admin bearer for REST, blob fetch/upload, and the co-hosted
`/v1/channel-ws` route on this same admin listener; direct device clients add the
device header and may use either the admin token or its approved device
token.

`GET /v1/chat/sessions/:id` returns a typed transcript: each
`ChatTranscriptItem` is a `message` (user / final-assistant bubble), a
`work` item — a reconstructed collapsed work block for a tool-using turn
— or a `notice` (persisted control event). `reconstruct_transcript` folds
the turn's persisted intermediate rows (`Thinking` → reasoning, `ToolUse`
+ paired `ToolResult` → a tool step with a re-derived summary and
`ok`/`error`/`denied` status, mid-turn `Text` → prose) into one item
before the final answer, so a reload shows the same `Worked Xs ›` block
the live view did even though turn-progress events are never persisted.
Every item carries a stable row `id` (`m<ordinal>` / `w<ordinal>` /
`n<seq>`) — the client's render key and redelivery dedup key — and
message rows carry their send's `platform_msg_id`. Control-event items
are not ordinal-addressed (`ordinal` is absent; they anchor at an
ordinal server-side). The sidebar preview (`GET /v1/chat/sessions`) is
served by one `SessionManager::chat_list_scan` over the whole page —
three grouped store reads (`last_user_messages`, `active_tails`,
`unread_scan`), not a per-session fan-out — and it is the first of those
that finds a prompt buried under a long tool loop. See
`docs/sync-protocol.md` for the full sync model and
`docs/turn-progress-events.md` for the operator-only raw-tool-output
disclosure.

`GET /v1/chat/sessions/:id/sync?since_ordinal=N&limit=M` is the one
forward-recovery pull (see `docs/sync-protocol.md`): full-fidelity rows
strictly after the cursor, or — when `since_ordinal` is absent, or the
difference would exceed `limit` in emitted rows (or the raw scan bound,
10×limit) — the newest page with `rebased: true`, which the client
REPLACEs its thread with. `next_cursor` is the coverage watermark (the
highest persisted ordinal the scan covered, visible or not; `null` iff
the session is empty); control events are selected at `>=` the cursor so
anchored-at-cursor rows re-deliver and dedup client-side by `n<seq>`.
`GET /v1/chat/sessions/:id/messages?platform_msg_id=…` is the per-send
durability point lookup for reconnects and rebases. On subscribed channels,
the gateway checks each nonempty key against the subscribed session's
transcript before recording it in the in-memory window. This applies to
single messages and individual batch rows. A persisted match skips echo
and router intake, even after a restart. A read failure also skips the row
and leaves the key available for retry. The WS never replays history — `Subscribe` answers with one
`SubscribeState` bundle and live frames follow.

`/v1/deck/*` is the deck live-card family (`api/admin/deck.rs`, OpenAPI
tag `deck`): the management surface over `DeckManager` plus the per-card
dynamic op surface (`POST /v1/deck/services/:card_id/:op`), where a call
is validated against the card's own `openapi.json` admission contract
before any card code runs. See [`deck.md`](./deck.md) for the whole
subsystem (`crates/deck`, the `DeckCard*` agent tools, the sandboxed
service runtime).

`/v1/projects/*` is the board family (`api/admin/projects.rs` and
`api/admin/project_team.rs`, OpenAPI tag `projects`). Board state — the
project row, the cards, the run ledger, the timeline, the team — moves
through `AdminState.project_manager`. Two things are answered by the
surface that owns them instead: a run's transcript is read through
`SessionManager`, because a run works in a chat session and one agent's
runs on a card share it, and an approval is resolved against the owner
channel's live queue, the same queue `/v1/projects/attention` counts
from. Board changes reach the browser as `Frame::ProjectChanged` over
the owner channel
(`src/project_events.rs`) — an invalidation, not a patch; the frame's
bullet below carries why. See
[`project.md`](./project.md) for the board model, the run ledger, and the
budget ceilings.

**Channel listener (loopback TCP, vault-issued tokens)** —
`auth::channel::require_channel_auth`:

```
GET    /healthz                         liveness (no auth)
GET    /readyz                          managers ready (no auth)

GET    /v1/channel-ws                   WebSocket upgrade (MessagePack frames)
POST   /v1/blobs                        upload non-text media → blob_id
GET    /v1/blobs/:blob_id               fetch media bytes by blob_id
GET    /v1/blobs/:blob_id/poster        fetch a JPEG preview of a video
```

The `/v1/channel-ws` + `/v1/blobs` handlers are mounted on **both**
listeners, but behind different auth middleware. The loopback channel
listener uses channel tokens for the TUI and subprocess sidecars. The
admin listener uses the admin/device bearer path: browser chat tabs with
only the admin token are marked `Web`, while direct device requests carrying
`x-baybo-device-id` are marked `Device` only if the bearer is the admin
token or that device's approved auth token.

`channel::video_poster` checks the blob's read token and video MIME type
on every request. FFmpeg reads the local blob and scales the opening frame
to fit 768 × 768. For a black or white opening it allows 450 ms for a fade
and looks for a usable frame within the first four seconds. Very short
clips can use their last visible frame.
The gateway shares up to 64 JPEGs by local content path. Concurrent
requests for a frame share one job, with two decoders per gateway and
a ten-second request budget. A missing decoder (503) or an unusable
frame (422) leaves the attachment playable via its original URL.

The WS protocol is defined by [`baybo_channels::wire::Frame`]
(tagged on `kind`, MessagePack-named). The client opens with a
`Register { token, channel_type }` frame (no `protocol_version`; web
chat leaves the legacy `token` field empty because HTTP auth already
ran); the server validates it via `channel::handshake::validate_register` against
the [`auth::channel::AuthedClient`] the middleware already attached:
`Tui` → must claim `"tui"`; `Web` and `Device` → must both claim
`"owner"` (the only two paths that may claim the reserved `owner` type,
which is why a leaked web or device token still can't be redirected onto
another channel's session stream); `Subprocess` → must match the minted
identity's `(pid, label)`, respect
its `bound_channel_type`, and claim a non-reserved type; `Tool` →
rejected outright (tool sidecars don't register channels). The validator returns only the channel type —
per-session interest is negotiated **after** the handshake via
`Subscribe`, so `Register` carries no `session_id`.

The full frame set (see `crates/wire/src/lib.rs`):

- **Handshake / lifecycle:** `Register`, `RegisterAck { ok, reason? }`,
  `Ping`, `Pong`.
- **Subscription (Subscribed-kind only):** `Subscribe { session_id }`,
  `Unsubscribe { session_id }`. `Multiplexed` channels
  (telegram/weixin/discord) auto-wildcard and ignore these. The
  Subscribe handler rejects sessions outside the connection's channel
  universe (same boundary the REST layer enforces) and answers with
  exactly one `SubscribeState` bundle — it never replays history
  (forward recovery is the REST sync call).
- **State plane (server → client):** `SubscribeState { session_id,
  as_of_ordinal?, turn, work_steps, pending_approvals, pending_questions,
  tasks }` — the one atomic REPLACE bundle sent per Subscribe: turn activity
  (from the turn store), the in-flight work block's buffered steps, the
  authoritative pending-approval and pending-question card sets (one atomic
  queue read), and the planning checklist, stamped with the session's newest
  persisted ordinal. Staleness of the turn/work halves is judged by turn
  identity (`started_at`), never by ordinal arithmetic.
- **Loss signalling (server → client):** `Gap { session_id? }` — the
  server dropped frames it owed this connection (slow-consumer drop).
  `Some(id)` → the client syncs that session; `None` → it syncs every
  subscribed session and refetches the session list + folders.
- **Messages:** `Message` (user input in; agent's final response or an
  echo of inbound to other subscribers out), `Messages { messages }` (a
  client → server **atomic batch** — the web "send all queued at once"
  path, coalesced into one turn), `AnswerDelta` (incremental answer text,
  server → client), `Notice` (out-of-band warn/error). Tool-emitted media
  rides `Message.attachments` on the turn's terminal assistant reply — there
  is no standalone attachment frame.
- **Turn progress (server → client, live-update only):** `Reasoning`
  (incremental thinking), `ToolStarted` / `ToolCompleted` (tool-call
  lifecycle), `TaskList { items }` (the agent's live task-checklist),
  `Status { session_id, user_id, phase }` (a coarse turn-phase transition
  — today `"compacting"` / `"compacted"` for context compaction; clients
  show a transient banner/spinner on the start edge and clear it on the
  matching end, surfaces without one drop it),
  `TurnState { active, started_at? }` (is a turn in flight). Both edges
  are projected from the turn store by `spawn_turn_state_projector`
  (subscribed to the turn lifecycle bus, which carries the `start` edge
  and the terminal edges); a late joiner learns the in-flight turn from
  the `SubscribeState` bundle instead. Streaming clients (TUI / web)
  render these live; clients without a partial surface drop them.
  See [`docs/turn-progress-events.md`](../turn-progress-events.md).
- **Approvals & questions:** `ApprovalRequested` / `QuestionAsked`
  (server → client), `ResolveApproval` / `AnswerQuestion` (client → server);
  the on-subscribe authoritative sets ride `SubscribeState.pending_approvals`
  and `SubscribeState.pending_questions`. Completed `AskUser` steps also carry
  their server-derived `AskStepSummary` on `ToolCompleted.ask` and
  `WireWorkStep.ask` (matching REST `ChatWorkStep.ask`). Resumable asks survive
  a restart (the boot reload re-queues them from the `human_asks` ledger) and
  never time out, except a `DuringExecuteNonResumable` approval (30 min).
  `AskResolved { ask_id, outcome, decision? }` (server → client, session-less,
  `outcome` ∈ `answered | declined | abandoned`) is sent once on every close of
  any ask kind; `decision` is set only when a human decided an approval. It is
  the one close frame. `ResolveApproval` and `AnswerQuestion` resolve through
  `HumanAskManager::resolve`, and only for an ask on the connection's own
  channel queue. A multiplexed sidecar is re-sent every pending approval on its
  channel's queue right after it registers, since it has no `SubscribeState`
  catch-up (question frames target the owner and TUI channels and never reach multiplexed
  sidecars). See [`human-ask.md`](human-ask.md).
- **TUI history:** `HistorySnapshot { session_id, entries }`,
  `HistoryAppend { session_id, entry }`.
- **Bot multiplexing (Multiplexed channels):** `StartBot`, `StopBot`
  (server → client), `BotStatus` (client → server), `SlashManifest`
  (server → client).
- **Chat session signalling (the `owner` subscribed channel):** `SessionUpdated
  { session_id, patch }` (the `SessionPatch` carries Create/Hide/Unhide
  plus `pinned`, `archived`, `folder_id`, `title` and `awaiting_human`
  changes — `awaiting_human` is the per-session "an ask of any kind is
  pending" mark, renamed from `approval_pending`; an absent field means
  "unchanged", so `title` can be replaced but never cleared), `SessionActivity { session_id,
  source, at }`, `FoldersChanged { folders }` (a full folder-tree snapshot
  re-broadcast after any folder mutation).
- **Deck (server → client, the `owner` subscribed channel):**
  `DeckCardData { card_id, seq, payload }` — a card service's accepted
  snapshot push, broadcast to every owner connection regardless of
  subscription (the deck tab has no session to subscribe to); clients
  apply it iff `seq` beats their cached per-card cursor. `DeckChanged`
  (no payload) — deck structure changed; clients refetch `GET /v1/deck`.
  Clients without deck UI ignore both. See [`deck.md`](./deck.md).
- **Board (server → client, the `owner` subscribed channel):**
  `ProjectChanged { project_id, scope, issue_number? }` — something
  changed inside a project; `scope` (`project` / `board` / `run` /
  `timeline`) names the plane to refetch, and `issue_number` is present
  when the change is about one card so a detail page can ignore the
  rest. Broadcast to every owner connection regardless of subscription,
  exactly like the deck frames: a board has no session to subscribe to.
  Deliberately not a patch — a move renumbers the whole destination
  column in one transaction, so a per-issue delta would have to carry
  the column anyway. Clients without board UI ignore it. See
  [`project.md`](./project.md).

A note on `AnswerDelta`: `agent_output_to_frame` maps
`AgentEvent::AnswerDelta` to `Frame::AnswerDelta` and the
`translator_loop` sends it live on the wire (no coalescing) — the TUI
and web chat stream the reply prose from it. Clients without a partial
surface (multiplexed sidecars) ignore it and render the final `Message`.
The same holds for the `Reasoning` / `ToolStarted` / `ToolCompleted`
turn-progress frames.

Session resolution is **not** "create on first message via
`SessionManager::get_or_create`". It depends on the channel kind:

- **Subscribed** channels (tui, owner): the connection must first
  `Subscribe` to a client-named `session_id`; an inbound `Message` for a
  session the connection isn't subscribed to is dropped
  (`resolve_inbound_session` in `channel/route.rs`). The TUI generates
  its own session UUID and subscribes to it.
- **Multiplexed** channels (telegram, …): the server derives the session
  from `(channel_type, user_id)` via
  `ChannelSessionResolver::resolve_or_create`, but only after a pairing
  gate passes; sidecar-supplied `session_id`s are ignored.

For TUI clients only, the input-history ring rides two frames:
`HistorySnapshot { session_id, entries }` is sent **inside the
`Frame::Subscribe` handler**, gated on `channel_type == "tui"` (it must
be the next frame after the per-session subscribe, before the
`SubscribeState` bundle), and `HistoryAppend { session_id, entry }` is sent by the
client after every accepted submission. The gateway owns the encrypted
ring via `channel::TuiHistoryStore` (vault key `baybo.tui.input_history`,
500-entry cap, consecutive-duplicate dedup); concurrent appends from
multiple TUIs on the same gateway serialise through a
`tokio::sync::Mutex` on the store. TUI clients never open the vault
themselves. See [`tui.md`](./tui.md) and [`security.md`](./security.md).

Config mutation endpoints (`PUT /v1/config`, `DELETE /v1/config`, `PUT
/v1/llm/...`) write through to the same on-disk `baybo.json` that `baybo
config set/unset` targets, then trigger an **in-process reload** via the
shared `ConfigReloader` (trait in `crates/gateway/src/reload.rs`, re-exported
from `baybo_gateway`'s lib.rs; the concrete `RuntimeConfigReloader` lives in
`crates/baybo/src/reload.rs`).
Hot-updatable fields take effect live; only a non-hot field forces a
restart, surfaced as `requires_restart: true` (the reloader reports
`ReloadError::NotHotReloadable`, which the handler maps to "true", not an
error). `POST /v1/config/reload` re-reads the file on demand and returns
a `ReloadOutcome`. If the gateway was booted without a config path
(pure-default boot), the mutation endpoints return `400 Bad Request`.

### Super Agent owner API

The [router and DTOs](../../crates/gateway/src/api/admin/super_agent.rs)
require admin auth with a Web or approved device identity. Both resolve to
the same owner. The [runtime binding](super-agent.md#runtime-wiring-for-step-06)
must match the server workspace. The resident Gateway installs the API
after the scheduler and SuperAgentSession consumer have started. A failed
owner or session binding leaves `GatewayDeps.super_agent = None`.
Authenticated requests then return 503. A temporary policy outage pauses
execution while existing receipt, status and stop operations remain available.

Call `GET /v1/super-agent/session` for `{super_agent_session_id}` on first
open and reconnect. The server chooses one read-only conversation per
instance and owner. Use this address for Chat Sync. Worker `session_id`
values stay private and clients never derive either address from a path.

Use the generated `SuperAgentSessionAddress`, `SuperAgentInput`, `InputReceipt`, `InputProgress` and
`SuperAgentWork` types in [the Web client](../../app/web/src/api/schema.d.ts).
The following request is replayable against an enabled test instance.
Set `BAYBO_URL` to the admin origin and `BAYBO_TOKEN` to its bearer.

```bash
curl -sS -X POST "$BAYBO_URL/v1/super-agent/inputs" \
  -H "Authorization: Bearer $BAYBO_TOKEN" -H 'Content-Type: application/json' \
  --data '{"client_event_id":"906364a1-cd5d-4039-96eb-412a93533c55","intent":"new","content":"Review the release notes.","restrictions":{"access":"materials_only"}}'
```

A [Gateway test](../../crates/gateway/tests/super_agent_api.rs) returned HTTP
202 with this shape. Use the IDs returned by your own request.

```json
{
  "receipt_id": "01MB6AC8GTE4C5BAXWAW1TVNBV",
  "state": "accepted",
  "super_agent_session_id": "superagent-session-2a9a7fb08e04faa74defd423f251e4fadf5f4274e13f3dba104c624abe77ba01",
  "work_ids": ["01MB6AC8GTCJW6C3GQDR12RGPM"]
}
```

Run `BAYBO_SKIP_WEBUI=1 cargo test -p baybo-gateway --test all web_device_retry_links -- --nocapture`
to trace the client key through receipt, Work, attempt, preallocated Turn
and [session source](super-agent.md#session-consumer-for-step-07b).
The test mounts the real admin router on a temporary SQLite store with a
controlled policy and stop callback. Session delivery runs separately.

- Supply a new nonzero UUID per user action. Keep the original JSON and
  resend it with the same key after a lost response, overload or temporary
  failure. Retries compare UUID values. The Chat echo keeps the original
  spelling of the first accepted `client_event_id` for exact lookups.
  Changed content, intent, target, evidence or restrictions conflict
  with a committed key. The request limit is 64 KiB. Text must be nonblank
  and at most 32 KiB before and after `SecurityGateway::sanitize_answer_text`.
  Unknown fields are rejected, including identity, session address, grants and Blob refs.
- Only `new` accepts `restrictions`. Omit it for the ordinary Agent ceiling.
  Use `read_only` or `materials_only` to narrow access. An explicit
  `inherit` requires that ceiling on the ordinary Agent. A denial or
  attempted expansion returns 403.
- Send `follow_up` to queued or running Work with
  `"target":{"work_id":"<work_id>"}`. A follow-up needs space in a future
  attempt. If the last attempt is running or all future batches are full,
  the service returns 409 and leaves the Work unchanged. Use `answer` with
  `"target":{"work_id":"<work_id>","question_id":"<current_question_id>"}`.
  For `verify_effects` only, also put `"evidence":"confirmed_applied"` or
  `"evidence":"confirmed_not_applied"` inside `target` and describe the
  owner's observation in `content`. Leave an inconclusive question open.
- HTTP 400 covers malformed requests, 401 missing authentication, 403
  insufficient authority, 404 unknown or foreign references, 409 a changed
  request, stale question or insufficient execution budget, 413 excessive size,
  429 intake capacity and 503 unavailable service or policy. On 409 refresh
  state before choosing a new action. A committed key is replayable even
  after policy expires.

`GET /v1/super-agent/inputs/{receipt_id}` returns the receipt fields at
the top level with `state` and a `work` array. A receipt can exist before
routing. This example illustrates that state.

```json
{
  "receipt_id": "01MB6AAQ5WW8TG1064CS9GKSD2",
  "super_agent_session_id": "superagent-session-2a9a7fb08e04faa74defd423f251e4fadf5f4274e13f3dba104c624abe77ba01",
  "state": "pending",
  "work_ids": [],
  "work": []
}
```

All three explicit intents currently assign one Work in the acceptance
transaction. An assigned response lists every linked ID in assignment
order and the corresponding Work summaries in `work`. Always iterate
the arrays. Use the same receipt for later routing updates.

`GET /v1/super-agent/work?limit=30` includes all states in ascending Work
ID order. Pass `next_cursor` as `cursor` until absent, using 1–100 per
page. `GET /v1/super-agent/work/{id}` returns one item. The trigger is
the original receipt for an explicit Work. `access` records the frozen
ceiling and `authorized` reports the current check. `input_seq` and
`consumed_seq` measure assignments and consumption. `remaining` counts
attempts. The projected `progress` is a discriminated union.

| State | Meaning and next action |
| --- | --- |
| `accepted` on POST | The input committed. Execution may still be queued. |
| `pending` on GET | No assignments yet. Keep the input visible and refresh by receipt ID. |
| `assigned` on GET | One or more Work items are linked. Check their individual progress. |
| `queued` | Eligible at `retry_at`, subject to capacity and current policy. |
| `running` | A claim owns a slot. Follow-ups wait for the next batch. |
| `waiting_user` | Present the permitted `question.kind` and answer with its `question_id`. |
| `waiting_event` | Await the bound event. Subscription creation remains disabled. |
| `stopping` | Wait for confirmed exit. Retry the same cancel if needed. |
| `done` | The permitted deliverable kind and version identify the result. Session delivery obtains the body through the scheduler. |
| `failed`, `cancelled` | Final. Both include `needs_effect_verification`. When true, check the external destination before submitting the goal again. Failures also include a public `reason`. |

The verification flag remains visible to the authenticated owner after
revocation. It reveals neither the attempt ID nor the contents of the action.
Answering `verify_effects` with `confirmed_applied` permanently caps this
Work at read-only. A new request is required for another write.

Use `GET /v1/super-agent/dispatch` to inspect the operator pause (`paused`),
effective admission (`enabled`) and Work IDs awaiting exit confirmation
at the last scan (`pending_exits`). Correlate a persistent ID with the
Gateway log before intervening. `PUT` on the same route with
`{"paused":true}` pauses new claims and redelivery. Existing attempts,
intake, status, settlement and stop continue. Set `paused` to false to
resume. The switch resets at Gateway startup and cannot override policy.

Send an empty `POST /v1/super-agent/work/{id}/cancel` for that item only.
The handler bounds the runtime stop wait at two seconds and reads back
the committed status. Repeat after 503. The original owner can stop work
after execution permission expires. On reconnect or an invalidation gap,
refetch receipts and restart pagination, then reconcile temporary bubbles
by client UUID against read-only SuperAgentSession history in ordinal
order. Follow the [read-only sync protocol](../sync-protocol.md#read-only-superagentsession). Never resubmit through Chat.

### Operator cancellation

Turn cancellation interrupts one attempt. A Worker can retry a safe
interruption. Personal Agent clients should cancel the Work to stop
future attempts.

The online [CLI](cli.md#turn-cancellation) uses the authenticated
`POST /v1/turns/{id}/cancel` route. Its `AdminState` shares the executing
runtime's `TurnLifecycle`. A repeat can signal a live owner even when a
different lifecycle already committed cancellation. A missing ID returns
404. A successful response carries the winning Turn, including an earlier
completion. Callers that reserve capacity must separately follow the
[exit protocol](turn.md#cancellation-and-exit-confirmation).

## Runtime Assembly

`start` builds the full manager graph — `SessionManager`,
`TurnLifecycle`, `CronScheduler`, `TraceStore`,
`SecurityGateway`, `SkillRegistry`, `ToolRegistry`, `ToolExecutor`,
`SkillAssessor`, the LLM stack (`llm_pool: LlmPoolHandle`, every client in it already
wrapped in `BillableLlm`), `WorkspacePaths`,
`LeakDetector`, `ChannelRegistry`, `CostManager`, `DeckManager` (its
`DeckCard*` agent tools register at build; `gateway_cmd` boots/stops the
card services — [`deck.md`](./deck.md)) — plus a
`ShutdownSignal` and a `TaskTracker` for graceful teardown. The wiring
lives in `crates/baybo/src/runtime.rs` (the binary crate's `src/`, not under
`crates/gateway/`):

```rust
// crates/baybo/src/runtime.rs
pub struct ManagerGraph { /* all Arcs; llm_pool; channels_registry; … */ }
pub async fn build_managers(
    config: Arc<BayboConfig>,
    config_path: Option<PathBuf>,
    shutdown: ShutdownSignal,
    leak_detector: Arc<LeakDetector>,
    embedded_mcp_servers: Vec<EmbeddedMcpServer>,
) -> anyhow::Result<ManagerGraph>;
pub struct RouterRunHandle { /* router, incoming_tx, incoming_rx, response_rx */ }
pub async fn wire_router(graph: &mut ManagerGraph) -> RouterRunHandle;
pub fn install_signal_handler(tracker: &mut TaskTracker, shutdown: ShutdownSignal);
pub async fn build_secret_vault(config: &BayboConfig) -> anyhow::Result<Arc<SecretVault>>; // vault-only path, no manager graph
```

`gateway_cmd::start` is the boot-path caller of `build_managers` +
`wire_router` — the TUI talks to the gateway over loopback TCP and
holds no manager graph of its own. The `embedded_mcp_servers` arg lets
the gateway pre-assemble in-process MCP servers (the browser tool
sidecar's blob-upload bridge, etc.); non-gateway callers pass an empty
`Vec`. `GatewayDeps`/`AdminState` carry `llm_pool`; the admin LLM
handlers read the live pool's `default_client()` so a hot-reload is
reflected. The gateway builds a `GatewayServer` from `GatewayDeps`, binds
the admin `TcpListener` and a second loopback `TcpListener` (127.0.0.1:0)
for the channel WS, and drives them in parallel with the router via
`tokio::select!` on `shutdown.wait`. The channel listener publishes its
chosen port to `<workspace>/state/channel.port` (mode `0o600`) and the
file is unlinked on shutdown (plus a `Drop` guard covers panic exits).
`graph.channels_registry` is **populated at boot** by
`channel::boot::install_channels` (one `Channel` per enabled channel
type, including the always-on `owner` chat channel and the bundled TUI when
`cli.enabled`); incoming `/v1/channel-ws` connections then `attach` to
the channel for their type rather than installing it.

`build_secret_vault` is a narrow helper that only opens the sqlite
store far enough to construct a `SecretVault`. The TUI's remote boot
uses it to read the gateway token without touching the workspace
singleton lock; the vault-only `gateway token {show,rotate}`
subcommands use it for the same reason.

## Security and Observability

- **Secrets never logged unredacted.** Three layers: (a) `LeakDetector`
  rules registered at detector construction redact any log line that
  echoes the admin token or the per-start TUI token; (b) the admin
  auth middleware strips `?token=` from the URI before the
  `TraceLayer` span is emitted, and the channel middleware does the
  same to the channel-token query parameter; (c) the auth middlewares
  never echo header values.
- **Channel listener is loopback + same-UID.** The listener binds
  `127.0.0.1:0` and publishes the chosen port to
  `<workspace>/state/channel.port` at mode `0o600`, so a different local
  user can't even discover the port. The vault-token layer above is
  a *workspace binding*, not a defence against same-UID hostile
  processes — see the threat-model note under "Channel auth" for the
  boundary.
- **All gateway logs pass through `RedactingMakeWriter`** (defined in
  `crates/security/src/log_redact.rs`, wired into the gateway's tracing
  stack in `crates/baybo/src/tracing_init.rs`). `BAYBO_LOG_FORMAT=json`
  is honoured. Request spans carry a `listener` field (`admin` /
  `channel`) so the origin of each request is obvious in logs.
- **Conversation and board mutations go through a manager.** Those route
  handlers call `SessionManager`, `TurnLifecycle`, `CronScheduler`,
  `ProjectManager` and friends directly, and nothing that moves a
  session, a turn, a cron job or a card writes underneath them. What is
  *not* behind a manager is the state no domain crate owns a manager
  for, and it is more than one route: `/v1/agents` drives
  `AdminState.agent_profile_store`
  (`create` / `update` / `set_llm` / `set_avatar` / `delete`) plus the
  persona's `SOUL.md` / `IDENTITY.md` on disk, because the validation —
  the LLM pin, the avatar blob, the rename guard, the per-file write
  lock — lives in the handlers (see
  [`agent-profiles.md`](./agent-profiles.md)); `POST /v1/blobs` writes
  `Arc<dyn BlobStore>` straight from `channel/blobs.rs`; `/v1/push/*`
  persists APNs registrations with `secret_vault.store_secret`
  (`admin/push.rs`); and `/v1/config` and `/v1/llm/models/{name}` write
  the config file with `write_to_file` and, for the latter, an API key
  into the vault. None of those start agent work, which is why they cost
  no Trace/Turn coverage — but do not read this bullet as a chokepoint.
- **Singleton lock applies only to the gateway.** `start` acquires
  the per-workspace lock on `<workspace>/state/baybo.lock`. `baybo tui` is a
  `/v1/channel-ws` client (see [`tui.md`](./tui.md)) and **does not**
  take the lock, so one long-lived `baybo gateway` can serve many
  concurrent TUI sessions in the same workspace.

## Crate Layout

```
crates/gateway/
├── Cargo.toml               # features above, all deps via workspace = true
├── build.rs                 # three pipelines: (1) pnpm install; (2) WebUI → $OUT_DIR/webui_assets.rs;
│                            #   (3) sidecars → $OUT_DIR/sidecar_assets.rs (bun build for sidecars/channel/*,
│                            #   esbuild+node for sidecars/tool/*). All assets zstd-compressed + include_bytes!.
├── src/
│   ├── lib.rs               # re-exports GatewayServer, GatewayDeps, ChannelServer, ConfigReloader, Sidecar*, …
│   ├── config.rs            # RuntimeGatewayConfig (admin bind + shutdown grace + CORS + RuntimeCarrierConfig:
│   │                        #   the direct carriers' binds, copied from gateway.direct_udp);
│   │                        #   admin_dial_addr (where a same-host client dials the admin listener)
│   ├── server.rs            # GatewayDeps, AdminState, ChannelState, GatewayServer; build_admin_router
│   │                        #   (admin TCP + co-hosted /v1/channel-ws + /v1/blobs subrouter)
│   ├── channel_listener.rs  # ChannelServer (loopback TCP + channel.port discovery + accept loop)
│   ├── spawn.rs             # ChannelSpawner — spawn a subprocess client with a channel token
│   ├── reload.rs            # ConfigReloader trait + ReloadOutcome/ReloadError (in-process config hot-reload)
│   ├── log_buffer.rs        # LogBuffer ring + tracing Layer behind /v1/logs[/stream]
│   ├── deck_events.rs       # GatewayDeckEvents — DeckCardData/DeckChanged fan-out over the owner channel
│   ├── project_events.rs    # GatewayProjectEvents — ProjectChanged fan-out over the owner channel
│   ├── device.rs            # the gateway's long-term static Noise identity (device pairing + E2E sessions)
│   ├── push/                # A-side push dispatcher
│   │   ├── mod.rs           #   push dispatch fan-out
│   │   └── web.rs           #   direct-mode device push bindings (/v1/push/*)
│   ├── relay/               # the gateway's outbound A↔C relay control connection
│   │   ├── mod.rs
│   │   └── dial.rs          #   RelayDialer — the only relay WS dial path (egress proxy + system trust roots)
│   ├── channel/             # /v1/channel-ws WS server + /v1/blobs for sidecars, TUI, and web chat
│   │   ├── mod.rs           #   module glue + re-exports; notes every SessionEvent is sent live 1:1 (no coalescing)
│   │   ├── adapter.rs       #   Sidecar — SessionEvent→Frame translator + outbound pump; attaches to Channel
│   │   ├── api_tunnel.rs    #   gateway responder for E2E API-tunnel relay legs
│   │   ├── blobs.rs         #   POST /v1/blobs + GET /v1/blobs/{id}
│   │   ├── video_poster.rs  #   GET /v1/blobs/{id}/poster
│   │   ├── boot.rs          #   install_channels / build_channel; per-channel ChannelAskGate over AskQueues
│   │   ├── bot_reconciler.rs#   reconciles StartBot/StopBot rosters to Multiplexed sidecars
│   │   ├── carrier/         #   a relay binding's direct carriers (the binding scope's CarrierRuntime):
│   │   │                    #   runtime (offers, stop, the per-process certificate + offer gate),
│   │   │                    #   offer (freshness + the process's replay cache), punches (allowed-IP sets,
│   │   │                    #   authenticated punches), gather (host candidates, from carrier::interfaces), probe (punching,
│   │   │                    #   registration, probe routing), udp (per-family socket + rebind), quic (admission,
│   │   │                    #   connections, streams), session (DirectOpen gate + responder hand-off),
│   │   │                    #   phone (tests only: the
│   │   │                    #   phone's end of a carrier, shared by the runtime tests and relay_e2e)
│   │   ├── control.rs       #   ChannelControlRegistry (push control frames from outside the route task)
│   │   ├── device_content.rs #  gateway side of a paired device's content (chat) session over the relay
│   │   ├── device_pair.rs   #   XXpsk0 device-pairing handshake + mutual confirm (PairingHostDeps)
│   │   ├── handshake.rs     #   validate_register (Tui/Tool/Subprocess/Web/Device gating via AuthedClient)
│   │   ├── history.rs       #   TuiHistoryStore (vault-backed TUI input-history ring)
│   │   ├── links.rs         #   DeviceLinks, the link table: live legs by class + carrier, last direct offer
│   │   ├── relay_content.rs #   the gateway's relay-content control side
│   │   ├── relay_e2e.rs     #   cross-workspace E2E tests through a real C: the spliced relay path (pair +
│   │   │                    #   content) and the direct carriers (offer, rendezvous, QUIC, revoke)
│   │   ├── relay_pair.rs    #   the relay host leg `baybo device pair` opens
│   │   ├── route.rs         #   ws_handler + inbound loop (Subscribe/Message/ResolveApproval/…)
│   │   ├── session_pulse.rs #   owner-channel dispatch observer → throttled Frame::SessionActivity
│   │   ├── session_resolver.rs # ChannelSessionResolver (Multiplexed (channel,user)→session)
│   │   ├── session_title.rs #   conversation-title broadcaster
│   │   ├── slash.rs         #   slash-command manifest + sidecar slash handling
│   │   ├── state.rs         #   WsChannelState (registry, tokens, stores, pairing, …)
│   │   ├── tunnel_http.rs   #   in-process HTTP surface for E2E API-tunnel forwarding
│   │   └── work_steps.rs    #   folds buffered in-flight progress events into work-block steps
│   ├── sidecar/             # embedded JS sidecar packaging + supervision
│   │   ├── mod.rs           #   SidecarRuntime / SidecarSupervisor, BUN/NODE binary env, domains
│   │   ├── assets.rs        #   include!s $OUT_DIR/sidecar_assets.rs; materialises bundles to disk
│   │   ├── embedded_mcp.rs  #   EmbeddedMcpServer entries (browser tool blob-upload bridge, …)
│   │   ├── pipe_pump.rs     #   drains sidecar stdout/stderr NDJSON into the LogBuffer
│   │   └── supervisor.rs    #   spawn/restart lifecycle for in-tree sidecars
│   ├── auth/                # gateway auth surface (re-exports common types from mod.rs)
│   │   ├── mod.rs           #   re-exports AdminToken, AuthedClient, ChannelTokenTable, …
│   │   ├── admin.rs         #   AdminAuthState, AdminToken, require_admin_token (constant_time_eq compare)
│   │   ├── channel.rs       #   ChannelAuthState, AuthedClient {Tui,Tool,Subprocess,Web,Device}, require_channel_auth
│   │   └── token.rs         #   ChannelTokenTable (DashMap lookup) + ClientIdentity + TokenHandle, consts
│   ├── error.rs             # GatewayError : IntoResponse
│   ├── test_support.rs      # cfg(test-support) build_test_deps + TestGateway
│   ├── api/
│   │   ├── mod.rs           # health::routes()
│   │   ├── dto.rs           # shared envelopes + the CLI-parity mirror DTOs and their From<Domain> conversions
│   │   ├── openapi.rs       # GET /v1/openapi.json handler
│   │   ├── health.rs        # /healthz + /readyz (shared between listeners)
│   │   ├── webui.rs         # admin-fallback handler; include!s $OUT_DIR/webui_assets.rs
│   │   └── admin/           # mod.rs: v1_router_and_spec() → (Router, OpenApi), mounted on admin TCP
│   │       └── {status,config,turns,cron,traces,analytics,skills,tools,channels,chat,push,agents,
│   │            llm,logs,deck,projects,project_team}.rs
│   └── installer/
│       ├── mod.rs           # ServiceInstaller trait, InstallContext, ServiceStatus,
│       │                    # for_current_platform, resolve_exec_start
│       ├── systemd.rs       # cfg(all(target_os = "linux",  feature = "linux"))
│       └── launchd.rs       # cfg(all(target_os = "macos",  feature = "macos"))
└── tests/                   # all.rs aggregates the rest into one binary
    ├── auth.rs                  # admin bearer auth
    ├── admin_has_no_channels.rs # asserts 404 on /v1/sessions*/* approvals* (routes that never existed)
    ├── agents_api.rs            # /v1/agents agent-profile REST surface
    ├── channel_ws.rs            # full loopback-TCP WS round-trip via tokio-tungstenite
    ├── chat_api.rs              # /v1/chat/* web-chat session + token-mint surface
    ├── cron_api.rs              # /v1/cron pause/resume, the recycle bin, and the in-place edit
    ├── device_channel_ws.rs     # device-token auth on /v1/channel-ws against the real ChannelServer
    ├── projects_api.rs          # /v1/projects/* boards, cards, moves, ceilings, team, runs
    ├── traces_api.rs            # /v1/traces list filtering and ordering, tool sets and span context
    ├── turns_pagination.rs      # /v1/turns cursor pagination + filters
    ├── llm_endpoint.rs          # /v1/llm* models/default/usage surface
    ├── logs_endpoint.rs         # /v1/logs + /v1/logs/stream SSE
    └── openapi_spec_sync.rs     # asserts router spec == docs/openapi.json (UPDATE_OPENAPI=1 to rewrite)
```

The frontend sources live outside the crate at `app/web/` (pnpm workspace,
not a Cargo member) and produce `app/web/dist/` which `build.rs` consumes;
the in-tree JS sidecars live at `sidecars/channel/*` and `sidecars/tool/*` and are
bundled into `$OUT_DIR/sidecar_assets.rs`. Note `crates/baybo/src/runtime.rs` and
`crates/baybo/src/gateway_cmd.rs` (the boot path) live in the **binary** crate's
`src/`, not in `crates/gateway/`.

The channel-listener wire constants (`CHANNEL_TOKEN_HEADER`, the
reserved `TUI_CLIENT_LABEL`, the vault key `TUI_TOKEN_VAULT_KEY`) and
the `ChannelTokenTable` / `ClientIdentity` / `TokenHandle` types live
inline in `crates/gateway/src/auth/token.rs` and are re-exported from
both `crate::auth` and the crate root, so internal call sites can
write `use crate::auth::ChannelTokenTable` and the bin's `gateway_cmd`
/ `tui_cmd` boot paths reach them as `baybo_gateway::ChannelTokenTable`.
There is no compiled-in PSK any more — every credential is generated
at runtime and stored in the per-workspace vault.

## Collaboration

- **agent** — provides `SessionManager`, `TurnLifecycle`, `CronScheduler`,
  `SecurityGateway`, `service::{ShutdownSignal,
  TaskTracker}` used by the server's graceful shutdown path.
- **channels** — the `Channel` / `Connection` / `SessionEvent` handles,
  `IncomingMessage`, `NoticeLevel`, `ChannelRegistry`, and the
  `wire::{Frame, Message}` MessagePack types the WS route speaks. The
  per-type `Channel` is installed once at boot; every accepted
  `/v1/channel-ws` connection `attach`es a `Connection` to its channel
  and `detach`es on disconnect (the `Channel` itself stays in the
  registry for the gateway's lifetime).
- **security** — `SecretVault` for admin-token + TUI-token persistence;
  `LeakDetector` for log redaction; `SecurityGateway` for the outgoing
  reveal path. The admin token and the per-start TUI token are
  registered as `LeakDetector::Replace` rules at detector-construction
  time.
- **config** — `BayboConfig::gateway` drives admin bind address and port,
  CORS origins, and shutdown grace. The channel listener is not
  configurable: it binds loopback on an ephemeral port and publishes the
  port it got to `<workspace>/state/channel.port`.
- **project** — `ProjectManager` behind `/v1/projects/*`, and
  `GatewayProjectEvents` (`src/project_events.rs`) implementing
  `baybo_project::ProjectEvents` so board invalidations ride the owner
  channel as `Frame::ProjectChanged` like every other live signal.
- **storage** — `Store::open` for vault bootstrap in `gateway_cmd`; the
  `TraceStore` trait behind `/v1/traces/:session_id`.
- **tui** — the TUI is a `/v1/channel-ws` client like any other
  sidecar. It reads the per-start token from `gateway.tui_token` in
  the secret vault, presents it via the shared
  `x-baybo-channel-token` header, registers as `channel_type = "tui"`,
  and client-generates session UUIDs. Admin endpoints are not
  reached from the TUI.
- **cli** — `Commands::Gateway { cmd: GatewayCmd }` is defined in
  `crates/cli/src/cli.rs`; the dispatcher explicitly returns
  `UnknownCommand` because `crates/baybo/src/main.rs` intercepts the variant before
  it reaches dispatch.
- **bootstrap** — `crates/baybo/src/main.rs` intercepts `Commands::Gateway` and calls
  `gateway_cmd::run`; the long-running `start` path spins up both
  listeners against the same manager graph.

[`baybo_channels::Channel`]: ./channels.md
