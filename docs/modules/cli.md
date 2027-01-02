# cli - Command Layer and Slash Dispatcher

## Overview

The `baybo-cli` crate is the **operator-facing command layer** for Baybo. It does two things and only two things:

1. **Argv mode** — `baybo <command>` executes a one-shot command against the running (or freshly-loaded) domain graph and exits. Example: `baybo config show`, `baybo turn list`, `baybo session export <id>`.
2. **Slash mode** — `CliSlashHandler` offers a subset of the parser and handlers to in-process callers. The shipped clients use their own [chat shortcuts](#slash-integration).

`baybo-cli` adds no business logic. Every command is a thin adapter that turns parsed flags into an existing manager call (`SessionManager`, `TurnLifecycle`, `ToolRegistry`, `SkillRegistry`, `CronScheduler`, `SecretVault`, `WorkspacePaths`, `BayboConfig`). When a subsystem is not yet implemented, its command family is omitted — the CLI never surfaces a "zombie" command that prints `not implemented`.

The command taxonomy is organized by subsystem: one family per manager exposed in `crates/baybo/src/main.rs`. Some capabilities, including the [browser sidecar](../sidecars.md), are configured through setup without a dedicated command family.

## Design Decisions

### Single parser, two entry points

`Argv` and `Slash` share one `clap::Command` tree built by the `#[derive(Parser)]` types in `cli.rs`. Slash input is shell-tokenized (`shell-words`), the leading `/` is stripped, and the tokens are fed to `Cli::try_parse_from`. The resulting `Commands` enum goes through the same `dispatch::run(ctx, cmd)` async function. `slash_admissible` restricts the operations available to this handler. Interactive setup, process control and unbounded log streaming require a shell.

### Slash commands do not touch agent context

An operator command handled by `CliSlashHandler` never becomes a `ChatMessage`, is never seen by the LLM, and is never appended to the session history. It is a side-channel into the domain graph. This is a hard invariant: dispatching `/config set …` in the middle of a conversation must not pollute the model's context with operator chatter.

The TUI handles `/quit`, `/exit` and `/clear` locally.

### `CommandContext` is the only handle

Every command receives a `CommandContext` carrying `Arc` clones of the managers plus the loaded `BayboConfig`, the requested `OutputFormat`, and the `Invocation` (argv vs slash). The same struct is used in both modes; rendering is the caller's job — argv prints `out.render(format)`, slash wraps it in a `ContentBlock::Text`. Commands never reach for globals, never construct their own `Arc`s, and never take `&mut` to any manager — concurrency safety is the manager's responsibility.

### Explicit mutation confirmation in slash mode

Confirmation is per-subcommand: every mutating subcommand carries a `--yes` (or `-y`) flag in the clap tree, and its handler checks the invocation — over slash, without `--yes` (or a pre-confirmed `ctx.confirmed`), it returns `CliError::ConfirmationRequired` and the response explains what would have happened. Argv mode allows interactive prompts; slash mode does not (there is no TTY guarantee on non-CLI channels). This keeps mis-typed `/turn cancel foo` from firing silently while a user is chatting.

### Output format is structured, not just printed

Commands return `CommandOutput`, not `String`. The caller decides how to render:

- `OutputFormat::Human` → pretty text / ANSI tables / sectioned summaries
- `OutputFormat::Json` → `serde_json::to_string_pretty` for scripts
- `OutputFormat::Plain` → uncolored single-block text, what slash renders when sending back over a channel

`--json` and `--plain` are global flags and work identically in both modes — `/turn list --json` returns a JSON-formatted text block.

### Shell completion is built-in

`baybo completion <shell>` uses `clap_complete` to emit bash/zsh/fish/powershell/elvish scripts. No extra scaffolding is needed because clap already owns the tree.

### No new error enum

`CliError` (thiserror) carries CLI-specific variants (`Parse`, `ConfirmationRequired`, `UnknownCommand`, `AgentSendForbiddenInSlash`, `NotAvailableInSlash`) plus catch-all wrapper variants (`Config`, `Io`, `Serialization`, `Manager`). `From` impls cover `std::io::Error`, `serde_json::Error`, `baybo_config::ConfigError`, and `baybo_setup::SetupError`; every other domain error is wrapped via `.to_string()` so `baybo-cli` does not take a hard dependency on every domain crate's error enum.

### `SlashHandler` lives in `channels`

The trait that lets a channel adapter intercept `/` input is defined in `baybo-channels` (not `baybo-cli`). `baybo-cli` _implements_ the trait but does not own it. This matters for dependency direction: an in-process adapter can accept an `Arc<dyn SlashHandler>` without depending on `baybo-cli`. Sidecars get their command manifest over the channel WebSocket.

## Command Reference

**Global flags** (apply to every command in both modes):
`--config <path>` · `--json` · `--plain` · `--no-color`

(`-V`/`--version` is clap's root `baybo --version`, derived on the top-level `Cli`, not a `GlobalArgs` member.)

`--config` is UX sugar: `main` writes its value into `BAYBO_CONFIG_PATH`
once at startup, and every downstream reader goes through the env var.
So both `baybo --config /foo/baybo.json …` and
`BAYBO_CONFIG_PATH=/foo/baybo.json baybo …` hit the same code path, and
installed services (systemd/launchd) that only have env available work
without special cases.

### `BAYBO_HELP_AGENT` (extended help)

When `BAYBO_HELP_AGENT` is set to any non-empty value, `baybo --help` (and
every `baybo <subcmd> --help`) surfaces the flags and subcommands hidden
from the default view. The goal is to keep the headline surface focused
on what most operators reach for and keep agent / log / trace inspection
one env var away for the moments it matters.

The mechanism lives in `baybo_cli::cli::parse_args`: it checks the env
var, swaps in an unhidden clap `Command` *before* parsing, and then
clap's own `--help` machinery prints the extended view. There is no
custom help printer to keep in sync.

Hidden by default — only listed when `BAYBO_HELP_AGENT` is set:

- Subcommands: `config`, `session`, `turn`, `cron`, `log`, `cost`

`session` is the unified "everything about a session" surface: metadata
(`show`), chat transcript (`history`), and full execution-trace JSON
(`export`). The earlier separate `trace` family was folded back into
`session` — operators kept hitting the "which command shows me what
happened in session X" branch and the split bought nothing. The
execution-trace summary (turns / steps / spans counts) is now appended
to `session show` directly when the trace graph is wired.

`log` is a distinct family because it reads the **rolling tracing
files on disk** (`logs/baybo.log.<date>`, `logs/channel/<ch>.log.<date>`),
not the structured `TraceStore`. Different store, different read
shape — kept top-level.

The hide policy lives next to the clap tree in
`crates/cli/src/cli.rs`: each hidden surface carries `hide = true` (args)
or `#[command(hide = true)]` (subcommands), and `unhide_recursive`
walks the `Command` flipping `hide(false)` when the env var is set.
Add a new debug-only surface by setting `hide = true` on its
arg/variant — `unhide_recursive` picks it up automatically.

**Agent-side opt-in**: `baybo-tools::builtin::bash::inject_baybo_env`
prefixes any tool command containing the literal token `baybo` with
`export BAYBO_HELP_AGENT=1; export BAYBO_CONFIG_PATH=<absolute path>;`
before the subshell runs. The agent gets:

* the full help inventory out of the box (`BAYBO_HELP_AGENT`);
* the same config the parent process is reading — reads
  `BAYBO_CONFIG_PATH` from the parent env, falling back to
  `baybo_workspace::paths::default_config_file` so the child `baybo`
  never silently looks at a different workspace. The path is
  resolved to absolute via `std::path::absolute` so a relative
  debug-mode default still points at the right place after the
  bash tool changes cwd.

The substring match is loose; non-baybo processes inherit the
variables and ignore them, so a false-positive injection is a no-op.

"Status" shows what actually ships today. Rows marked **deferred** are kept here so future contributors can see the target surface; the missing backing APIs land with their subsystems — the original mass-tracker (the since-removed `cli-write-commands.md` todo) was completed, archived, and then deleted; see git history. Handlers for deferred subcommands do not exist — the clap tree in `crates/cli/src/cli.rs` only exposes the shipped rows.

| Family       | Subcommands                                                                                               | Backing module                                                               | Mutation                                                                                           | Status                                            |
| ------------ | --------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------- | ------------------------------------------------- |
| `config`     | `show [section]` · `file` · `schema` · `validate`                                                         | `BayboConfig` + `boot::load_config`                                           | read-only                                                                                          | shipped                                           |
| `config`     | `get <path>` · `set <path> <value>` · `unset <path>`                                                      | `BayboConfig::{set_at_path, unset_at_path, write_to_file}`                    | `set`/`unset` write `baybo.json`; take effect after restart (hot-reload deferred — see `config.md`) | shipped                                           |
| `skills`     | `list` · `info <name>`                                                                                    | `SkillRegistry`                                                              | read-only                                                                                          | shipped                                           |
| `skills`     | `search [query]` · `check [name]`                                                                         | `SkillRegistry::search` / `validate_all`                                     | read-only; `check` validates declared `required_bins` on `$PATH`, `required_env` in env, and basic declarative shape; `required_models` is reported as a note only | shipped                                           |
| `channel`    | `list` · `add` · `remove`                                                                                 | `ChannelBotStore` + vault                                                    | `add`/`remove` mutate; `list` is read-only                                                         | shipped                                           |
| `channel`    | `status` · `logs [channel]`                                                                               | `ChannelRegistry` / adapter logs                                             | read-only                                                                                          | deferred — needs per-adapter status + log drain   |
| `mcp`        | `add <name> <command-or-url> [...]` · `list` · `get <name>` · `remove <name>`                              | `baybo-tools::mcp` (config: `<workspace>/config/.mcp.json`) + `SecretVault` (tokens) | `add`/`remove` mutate `.mcp.json` + vault; `add` runs the OAuth flow inline when an OAuth flag is passed for an HTTP server. The running gateway's `McpReconciler` picks up changes within ~5s. | shipped                                           |
| `llm`        | `status`                                                                                                  | `LlmClient`                                                                  | read-only                                                                                          | shipped                                           |
| `llm`        | `probe [name]` · `live-model [name]`                                                                      | `LlmProviderRegistry::list_live_models` / `LlmClient::probe`                 | `probe` issues a minimal chat request                                                              | shipped                                           |
| `llm`        | `add` · `edit` · `remove` · `default`                                                                     | Interactive editors that write the active config + vault                     | mutates `baybo.json` and per-entry vault keys                                                       | shipped                                           |
| `memory`     | `status` · `setup` · `test` · `disable`                                                                   | `baybo-memory` backends + `UserSecretManager` (`user_env.<NAME>` shared with `baybo secret`) | `status` / `test` are read-only (test runs the backend's startup health probe); `setup` is interactive (single-select provider picker + endpoint for openviking) and persists to `baybo.json`; the actual API-key value goes through `baybo secret add <NAME>` (defaults: `MEM0_API_KEY` / `OPENVIKING_API_KEY`); `disable` flips `provider = noop` and clears `extra`. Memory config is **not** hot-reload, so each mutating command prints a restart hint. | shipped                                           |
| `external-agent` | `status` · `setup` · `disable`                                                            | `baybo-agent::external_agent` CLI backends (Claude Code / Codex)     | Both kinds are `enabled` by default and registered at boot when their binary is on `PATH`, so these commands are for adjusting that, not for turning the feature on. `status` re-probes each kind offline (read-only); `setup` is an interactive wizard that probes a binary path and writes the resolved **absolute** `external_agents.<kind>.binary_path` to `baybo.json` (empty input = PATH lookup, still recorded as a concrete path); `disable` is a multi-select that flips `external_agents.<kind>.enabled = false` for the checked kinds (no-op success when nothing is enabled) — the way to withhold an installed backend | shipped                                           |
| `session`    | `list` · `show <id>` · `history <id> [--include-superseded \| --superseded-only]` · `search <query…> [--channel <c>] [--session <id>] [--include-hidden] [--include-archived] [--include-cron-workspaces] [--all] [-n <limit>] [--per-session <n>] [--scan <n>]` · `export <id> [--out <path>]` | `SessionManager` + `baybo_session::search::SessionSearch` + `QueryApi::replay` | read-only. `show` returns metadata + message count + (when `QueryApi` is wired) turns/steps/spans counts from the trace store. `history` defaults to the *active* (non-superseded) transcript; `--include-superseded` walks the full log and tags each row `[active]` or `[→ #N]`, `--superseded-only` keeps just the dropped rows. `search` is full-text search over session titles and transcript prose (sqlite FTS5, [`docs/search.md`](../search.md)), grouped by session with a per-session excerpt cap and a scan window per index (`truncated` when either fills); results are newest first (sessions by their newest match — a title match dates from the session's last activity — and hits inside a session newest first); sessions whose title matches print a `[title match]` marker on the group line (the header counts them), and a title-only group prints no hit lines. The default search covers every channel, including Worker roots and all subagents. `scope.include_workers` is true for both shell and agent invocations. `--include-*` or `--all` adds hidden, archived and private cron sessions. `--channel` and `--session` narrow results. Prints `#<ordinal>` per hit, the `ordinal` of the row `history --include-superseded --json` returns, and flags both a full scan window and a session-cap cut in the header. `--json` mirrors `GET /v1/chat/search`'s `groups`/`truncated`/`title_match` names plus `query`/`scope`/`limits`/`sessions_matched`/`channel`/`score`, with every key present (null rather than omitted). `export` writes the full call tree as pretty JSON (stdout, or `--out <path>` with `--yes` required in slash mode). | shipped                                           |
| `turn`       | `list [--status]` · `show <id>` · `cancel <id>`                                                           | [Gateway or local `TurnLifecycle`](#turn-cancellation) | `cancel` mutates                                                                                   | shipped                                           |
| `cron`       | `list` · `show <id>`                                                                                      | `CronScheduler::list_all_jobs` / `get_job`                                   | read-only operator view. `show` returns the full job row (prompt body + `origin_session_id` + timestamps); cron jobs are bound to `user_id + channel`, not to a session, so a session's audit trail of cron creations is better viewed via `session export` than a cron-side filter. Cron mutations are driven through the LLM tools (`CronCreate`, `CronUpdate`, `CronDelete`, `CronPause`, `CronResume`, `CronList`) registered by `baybo-cron::tools::agent_tools`, and through the admin `/v1/cron` API + web cron page, which additionally own the recycle bin (list deleted / restore). | shipped                                           |
| `log`        | `main [--date <YYYY-MM-DD>] [-n <limit>] [-f/--follow]` · `tui [--date] [-n] [-f]` · `channel <channel> [--date] [-n] [-f]` | Workspace `logs/` files (`logs/baybo.log.<date>`, `logs/channel/<ch>.log.<date>`) written by the tracing appender | read-only. Tails the last `--limit` lines (default 200) by seeking backwards from EOF; `--follow` polls for appended bytes until Ctrl-C (incompatible with `--json`). | shipped                                           |
| `secret`     | `add [NAME] [--force]` · `list` · `delete [NAME] [--yes]`                                                 | `baybo_security::UserSecretManager` over `SecretVault` (`user_env.<NAME>`)    | `add`/`delete` mutate the vault. `add` reads the value via masked TTY input (never an argument that would hit shell history) and is terminal-only (rejected in slash); `list` shows a masked first/last-char preview; `delete` with no NAME is an interactive single-select picker and needs `--yes` in slash mode. Agent-side counterparts are the `SecretAdd`/`SecretList`/`SecretCheck` tools — there is no agent delete. | shipped |
| `security`   | `audit` · `leaks check <file>`                                                                            | `SecurityGateway::audit` / `LeakDetector::check_file`                        | read-only; `audit` would return rule count by action + vault master-key flag (never secret material); `leaks check` would report blocked/hits via the shared detector | deferred — no `Security` variant in the clap tree yet |
| `cost`       | `show [--user <u> \| --session <id> \| --turn <id>] [--since <YYYY-MM-DD>] [--until <YYYY-MM-DD>]`       | `QueryApi::cost_summary` (`CostScope::{User, Session, Turn, TimeRange}`)     | read-only. Scopes are mutually exclusive: `--user` is bounded by `--since`/`--until` (default = current UTC day); `--session`/`--turn` ignore the time range. Output reports total micro-USD + token aggregates (input / output / cached input / cache writes). | shipped (requires the full domain graph; returns a `Manager` error in argv-light boots that lack `QueryApi`) |
| `status`     | `[--live]`                                                                                                | Static: registries + `LlmClient`. Live: `TurnLifecycle::list` + `QueryApi::cost_summary` | `--live` adds in-flight turn count, failed-turns-last-24h, and today's spend (USD + token counts). Each live counter degrades to `(unavailable)` when its manager isn't wired in the current invocation. | shipped (live block populated where managers are wired)  |
| `gateway`    | `start` · `install [--system] [--exec-start <p>] [--run-as <user>]` · `enable` · `restart` · `disable` · `uninstall` · `status` · `token {show, rotate}` · hidden `preflight` (run by `install` under the service manager) | `baybo-gateway` installer + `AdminToken`                                      | `start` runs the long-lived server; `enable` enables autostart and starts it; `restart` restarts it; `disable` disables autostart and stops it; `install`/`uninstall` and `token rotate` also mutate; `status`/`token show` are read-only | shipped (intercepted in `crates/baybo/src/main.rs` before dispatch, runs in `crates/baybo/src/gateway_cmd.rs`) |
| `vault`      | `rotate [--yes]`                                                                                          | `baybo_security::key_file` over `SecretVault`                                 | Re-encrypts every vault entry under a fresh master key and replaces the key file. Terminal-only (rejected in slash). Gated three ways: the workspace singleton lock is *held* for the whole run so a gateway can neither be running nor start midway; the operator must type the outgoing key (masked) rather than answer a `[y/N]`; and the outgoing key plus the current `secrets` rows are written to a backup directory first. | shipped |
| `pair`       | `list [--pending\|--approved]` · `approve <code>` · `revoke <channel-type> <bot-id> <user-id>`            | `baybo_store::ChannelPairingStore`                                            | `approve`/`revoke` mutate                                                                          | shipped                                           |
| `device`     | `pair [--proxy-url <url>] [--push-url <url>] [--remote-api-key <key>]` · `list [--approved]` · `status` · `revoke <device-id>` | `baybo_pairing::DevicePairingService` (device store); `status` also asks the running gateway (`GET /v1/mobile/links`, with the vault's admin token) | `pair`/`revoke` mutate; `pair` records independent relay and push endpoints, while `remote_api_key` is relay-only; `status` lists each approved device's live legs by class and carrier and its last direct offer, and prints the rows alone, saying why, when the gateway does not answer ([`direct-carriers.md`](mobile/direct-carriers.md#observability)); the interactive mutual-confirm flow is terminal-only (the whole family is rejected in slash) | shipped |
| `prompt`     | `[PROMPT] [--session <id>] [-y/--dangerously-allow-all] [--timeout <secs>]`                               | Hybrid: WS into a live gateway, else in-process `runtime::build_managers` + `wire_router` | runs one agent turn — persists the session row + transcript + traces + cost like any conversation | shipped (intercepted before dispatch, runs in `crates/baybo/src/prompt_cmd.rs`) |
| `tui`        | `[--session <id>]`                                                                                        | WS client into the gateway's channel listener                                | read-only                                                                                          | shipped (intercepted before dispatch, runs in `crates/baybo/src/tui_cmd.rs`) |
| `setup`      | —                                                                                                         | Interactive first-run wizard (`baybo-setup`)                                  | bootstraps workspace + master key + default `baybo.json`                                            | shipped (intercepted before dispatch, runs in `crates/baybo/src/setup_cmd.rs`) |
| `doctor`     | —                                                                                                         | Checks config path presence, `security.encryption_key_file` readability, LLM client wired (no live probe), and ≥1 registered channel | read-only                                                                                          | shipped                                           |
| `completion` | `<shell>`                                                                                                 | `clap_complete`                                                              | stdout only                                                                                        | shipped                                           |

### Turn cancellation

For a Worker, this command interrupts one attempt. Work may retry after a
safe interruption. To stop future attempts, cancel the Work through
`POST /v1/super-agent/work/{id}/cancel` with its Work ID.

`baybo turn cancel <id>` tries to acquire the workspace lock. With the lock
held throughout the local operation it can cancel an offline row. Without
the lock it sends an authenticated `POST /v1/turns/{id}/cancel` to the
configured Gateway. The command uses the vault and direct admin connection
shared with `device status`. Missing credentials, an unavailable listener
(including a standalone prompt holding the lock), rejection or an invalid
response fail the command. There is no local write fallback. A timeout can
leave the outcome unknown. Repeating the request is safe.

The returned `status` reports the winning terminal state. It does not confirm
[execution exit](turn.md#cancellation-and-exit-confirmation). Adapters that
install `CliSlashHandler` must supply the owning lifecycle for in-process
`/turn cancel <id> --yes`. The shipped chat clients keep their own `/stop`.

### `prompt` — headless one-shot turns

`baybo prompt [PROMPT]` runs a single agent turn non-interactively: stream
the assistant's answer to stdout, then exit. It is the non-interactive
sibling of `tui` — same agent, no UI. With no `PROMPT` argument the text
is read from stdin (`git diff | baybo prompt "review this"`, `cat task.md |
baybo prompt`); an argument *plus* piped stdin are concatenated. Lives in
`crates/baybo/src/prompt_cmd.rs`, intercepted in `main.rs` before the generic argv
dispatch (same as `tui`).

**Hybrid runtime, keyed off the singleton lock.** A running gateway holds
the `<workspace>/state/baybo.lock` flock for its lifetime (`crates/workspace/src/singleton.rs`),
so `prompt` uses lock acquisition as a gateway-presence probe:

- **Lock held** (a gateway is up) → connect over the same `/v1/channel-ws`
  + `WsTransport` path the TUI uses and run the turn through the existing
  gateway. One owner of the session state, no contention.
- **Lock free** (no gateway) → acquire it and build the agent runtime
  in-process for the single turn via `runtime::build_managers` +
  `wire_router`, then tear it down. This is what lets `baybo prompt` work
  standalone with no separate `baybo gateway` process. The lock is held for
  the whole turn, so a concurrent `prompt` or a gateway start can't race
  the same workspace (the "session data has a single owner" invariant).
  Output is collected by attaching an in-process `ConnectionSink` to the
  `tui` channel and subscribing it to the session — the in-process mirror
  of the gateway's WS sink.

A gateway-backed `baybo prompt` cancels structured questions because the command has no interactive form. In-process turns run without a question gate. `--dangerously-allow-all` controls tool approvals only.

**Output.** stdout carries only the assistant's answer (streamed as it
generates); reasoning / tool / status events are dropped and notices go to
stderr, so `baybo prompt … > out.txt` captures just the answer. Tracing
goes to stderr too (`TracingMode::Stderr`, default `warn`). `--json`
instead buffers and emits one object on stdout: `{"session_id",
"response"}` on success, or `{"session_id", "error"}` (with a non-zero
exit and nothing on stderr) on failure — so a JSON consumer always gets a
parseable result *and* the session id, whichever way the turn goes.

**Session id & resume.** The *client* pins the session id — either an
explicit `--session <id>` (pick a memorable one up front) or a fresh UUID
minted per run. A run started without `--session` exposes its id **only**
via `--json` (`sid=$(baybo prompt "…" --json | jq -r .session_id)`);
plain-text output is just the answer, so capture the id with `--json` (or
choose your own up front with `--session`) when you intend to resume.

Resume with `baybo prompt --session <id> "next turn"`: the agent rehydrates
that session's context (server-side under a gateway, from the durable row
in-process) and only the new turn's output is printed — the prior
transcript is not replayed (Subscribe never replays history; the durable
transcript is a REST concern). This mirrors Claude Code's
`claude -p --output-format json` → `--resume <id>`, except Baybo's client
(not the server) assigns the id.

**Tool approvals** have no human to answer them. Default is `Deny`
(fail-closed — the turn continues and the model adapts to the denial);
`-y`/`--dangerously-allow-all` switches to `Approve`. The WS path
auto-resolves the gateway's approval prompt over the wire; the in-process
path installs a session-scoped auto gate that resolves instantly without
fanning a prompt out to a UI that isn't there.

**Persistence.** A `prompt` turn persists exactly like any conversation:
the session row (created lazily on the first message), the user +
assistant transcript, trace steps/spans, and cost records. Per the
"session data is core data — never delete" rule, each `prompt` without
`--session` leaves a permanent session row. Because the in-process path
exits seconds after the answer, it awaits `CostManager::drain` before
teardown to flush the fire-and-forget `cost_records` write that the
long-running gateway would otherwise outlive.

**Bounding the wait.** A rejected `handle_incoming` — rate-limit, budget
(`CostManager::check`), or security — returns an error the router only
*logs* (`router/mod.rs`); nothing is dispatched to the client, so the
consume loop would otherwise block forever waiting for a reply that never
comes. `--timeout <secs>` (default 300; `0` = wait indefinitely) caps the
wait for the turn's reply: on expiry the turn errors out (surfaced as the
`error` field under `--json`). Raise it for genuinely long agentic turns.

### Deferred command families

Listed so future contributors see the gap explicitly. Each one waits for its subsystem to land:

- **Service lifecycle**: `daemon` — service installation lives under `baybo gateway`; no separate `daemon` surface.
- **Node fabric**: `nodes` — no multi-node peer concept in Baybo today. (Per-user channel pairing ships as `baybo pair`; iOS-companion device pairing ships as `baybo device` — see the table row.)
- **IDE / external bridges**: `acp`, `mcp serve`, `dashboard` — out of scope until the corresponding subsystems exist. The MCP **client** ships as `baybo mcp {add,list,get,remove}` (see the row above); only the *server-side* `mcp serve` family remains deferred.
- **Rich media**: `browser`, inference over image/audio/video/tts — the browser tool ships as a sidecar (see [`sidecars.md`](../sidecars.md)) configured via `baybo setup`, with no dedicated CLI family; the rest have no Baybo counterpart.
- **Plugin distribution & installer**: `plugins`, `backup`, `update`, `onboard`, `reset` — release-engineering concerns, not runtime.
- **Auxiliary directories**: `directory`, `wiki`, `webhooks`, `dns` — deferred until each subsystem lands.

Each family is added under the same naming scheme when its subsystem ships.

## Slash Integration

### Shipped clients

Run operator commands such as `baybo config show` in the shell. The binary does
not install `CliSlashHandler` or `CliDashboardProvider` in chat. Sending an
unrecognized slash command can pass the text on to the agent.

| Surface | Commands and routing |
| --- | --- |
| Channel sidecars | The [gateway manifest](../../crates/gateway/src/channel/slash.rs) advertises `/new`, `/compact` and `/stop`. |
| Web chat | [Completion](../web-chat.md#slash-commands--input-history) uses `GET /v1/chat/slash-manifest`. New chat has its own button, leaving `/compact` and `/stop` in the menu. |
| Terminal | [`TuiSlashHandler`](../../crates/tui/src/client/slash.rs) handles local commands and view shortcuts. `/stop` interrupts the current turn through the gateway. See [TUI commands](tui.md#slash-commands). |

Persistent TUI input history is owned by the gateway, not `baybo-cli`. The TUI loads and appends the ring over the channel WS via `Frame::HistorySnapshot` and `Frame::HistoryAppend`; see [`tui.md`](./tui.md) and [`security.md`](./security.md). This keeps the TUI decoupled from `baybo-security` and ensures a single writer (the gateway) owns the encrypted blob, so concurrent `baybo tui` clients can't clobber each other.

### In-process CLI handler

The following shortcuts describe `CliSlashHandler` for an adapter that explicitly installs it.

#### Dashboard shortcut

Bare dashboard commands — `/skills`, `/turns`, `/sessions` with no further tokens — bypass the clap path and return `SlashOutcome::OpenView(ViewKind::_)`. Interactive adapters swap into a table view backed by `DashboardProvider::snapshot(kind)`; line-mode adapters treat the outcome as a no-op. Commands with arguments (e.g. `/skills info foo`) still go through clap as `SlashOutcome::Handled`.

#### Skill shortcut

`CliSlashHandler::commands()` also surfaces every user-invocable skill (`SkillDefinition::command.is_some()`) so an adapter can list `/<skill>` alongside built-in commands. Clap subcommands win on name collisions. When `handle` sees `/<token>` whose first token matches a registered user-invocable skill, it returns `SlashOutcome::PassThrough` so the adapter can forward the raw line to the agent as a normal user message — `SkillRegistry::select` then narrows on the exact-match branch. This is the one sanctioned exception to the "slash ≠ chat message" invariant below: skill invocations are explicit user intent to run a skill, not operator chatter, so they belong in the conversation.

### Output rendering over channels

`CliSlashHandler::handle` renders `CommandOutput` (Plain, or Json when the invocation carried `--json`) into a single `ContentBlock::Text`. Tables are rendered as monospace text. Images and files are never produced by CLI commands.

### Mutation feedback

When a mutating command runs in slash mode, its response includes the affected id (turn id, server name, config path, …), so the user sees an auditable handle. This aligns with the observability constraint in CLAUDE.md.

## Constraints

- `baybo-cli` holds no mutable state; all managers are `Arc`. The crate is `Send + Sync + 'static`.
- Slash input **must not** be forwarded to the agent when it parses as a known CLI command. Unknown `/` input (parse error `UnknownCommand`) falls back to `PassThrough` only if the dispatcher explicitly says so — never by default. The skill shortcut is the one sanctioned `PassThrough` path: a `/<token>` whose first token matches a user-invocable skill is forwarded to the agent as a normal chat message.
- Commands that mutate must route their effect through the manager (never touching a store directly), so traces fire naturally.
- The `SecretVault` value of any secret is never rendered; `mcp get` renders vault-backed env/headers/credentials as `********`, and `secret list` / `memory status` show only masked previews.
- No `unwrap` / `expect` in command handlers. Parser-level `expect` on derive macros is acceptable.
- Shipped command families are expected to carry at least one parser test and one dispatch test; several (`pair`, `secret`) currently carry neither, and the dispatch smokes cover `mcp` only. Deferred families do not appear in the clap tree at all until their subsystem lands, so there is nothing to test yet.

## Collaboration

| Module                                                                                                              | Role                                                                                                                                                             |
| ------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `bootstrap` — the `baybo` binary in **`crates/baybo`** (`crates/baybo/src/main.rs`, `crates/baybo/src/boot.rs`, `crates/baybo/src/runtime.rs`, `crates/baybo/src/gateway_cmd.rs`, `crates/baybo/src/tui_cmd.rs`, `crates/baybo/src/setup_cmd.rs`), not `crates/cli` (`baybo-cli` is lib-only, no `main.rs`) | Promotes `--config` into `BAYBO_CONFIG_PATH`, then routes to a per-subcommand entry: `gateway_cmd::run` for `gateway`, `setup_cmd::run` for `setup`, `tui_cmd::run` for `tui`, and the lightweight argv path (`baybo_cli::dispatch::run` against a `CommandContext`) for everything else. The TUI side (`tui_cmd`) wires `baybo-tui`'s WS-backed `TuiSlashHandler` / `TuiDashboardProvider`, not the in-crate `CliSlashHandler`. |
| `config`                                                                                                            | `config` family directly reads/writes `BayboConfig`; `doctor` reads the loaded config (path + `security.encryption_key_file`).                                    |
| `agent`                                                                                                             | Supplies all manager `Arc`s.                                                                                              |
| `channels`                                                                                                          | Owns `SlashHandler`, `SlashOutcome`, `DashboardProvider`, `ViewKind`; `TuiAdapter` is the first consumer of all four.                                            |
| `turn` / `cron` / `skills` / `tools` / `session` / `security` / `llm` | Each exposes the read/write APIs that a command family calls. CLI contains no business logic — it is a parameter adapter only.                                   |

## Verification

**Phase 1 (document)** — complete.

1. `docs/modules/cli.md` exists with the seven sections above.
2. `docs/modules/README.md` lists `cli` in its module groups and Reading Order.
3. Every command family in the table maps to a manager already present in `crates/baybo/src/main.rs`; the remaining "deferred" rows are added as their subsystems land.

**Phase 2a — read-only commands** — complete.

- `cargo fmt && cargo clippy --all --benches --tests --examples --all-features` — zero warnings.
- `cargo test -p baybo-cli` — 14 parser tests + 11 dispatch smoke tests pass.
- `baybo --help` / `baybo <family> --help` render; slash `/config file`, `/skills list`, `/channel list` return the same payloads as their argv twins.
- `baybo completion zsh > /tmp/_baybo && zsh -c 'source /tmp/_baybo'` loads without error.
- `baybo doctor` reports an error when `security.encryption_key_file` is missing or unreadable, and when no LLM client is configured.

**Phase 2b — write-mutating commands** — complete. Tracked in the since-removed `cli-write-commands.md` todo (completed, archived, then deleted — see git history). Each shipped family landed with the following:

- Parser snapshot test in `crates/cli/tests/parser.rs` (aggregated via `crates/cli/tests/all.rs`).
- Dispatch smoke tests in `crates/cli/tests/mcp_e2e.rs` (also reached via `all.rs`).
- Slash-mode confirmation test (missing `--yes` returns `CliError::ConfirmationRequired`).
