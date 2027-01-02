# tools - Tool System

## Overview

The `tools` crate provides Baybo's tool abstraction, registration, and runtime routing. It exposes a uniform `Tool` interface so Agent does not care how a particular tool is implemented.

Core responsibilities:

- Define `Tool` trait and `ToolOutput`
- Manage `ToolRegistry` — both built-in tools (registered at startup) and **dynamic** tools sourced from external providers like MCP servers (registered/unregistered at runtime via `register_dynamic` / `unregister_for_source`)
- Generate tool definitions for the LLM (name, description, parameters schema only — no secrets or governance details)
- Carry source, capability, trust, and runtime metadata in `ToolManifest`

### Builtin tool set

Modeled after Claude Code's
[tools reference](https://code.claude.com/docs/en/tools-reference). Tool
names match the strings the LLM uses in function calls and operators use in
permission rules. The table covers the tools the LLM actually sees — the
`baybo-tools::builtin` set plus the Cron/Skill/Task/Deck/subagent/memory families
registered at runtime — not just `baybo-tools::builtin`.

| Tool                                                                                                                                                                                                                                                                  | Status      | Notes                                                                                                       |
| --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------- | ----------------------------------------------------------------------------------------------------------- |
| `Read`, `Write`, `Edit`                                                                                                                                                                                                                                               | implemented | file I/O on absolute paths. Writes under `<workspace>/personas/` are **audited instead of approved** (`builtin/managed_repo.rs`): the approval gate is bypassed, the file is capped at 1 MiB, and the change is staged and committed to `personas/`'s standalone git repo with a fixed `Baybo <baybo@local>` author and `--no-verify` (audit history, not a hand-curated repo). Three tiers qualify — the shared **`personas/USER.md`** (writable by every agent: what one learns about the person is worth the others knowing), and, restricted to the *calling agent's own* directory, **identity files** (`<agent>/{SOUL,IDENTITY,USER}.md`; `Edit` only, closed filename allowlist) and **memory files** (`<agent>/memory/**`; `Edit` and `Write`, no filename allowlist — see [`memory-builtin.md`](memory-builtin.md)). A path containing `..` or a `.git` component is refused outright, and a symlink anywhere below `personas/` is refused too (membership is a lexical `strip_prefix`, so all three would otherwise carry the bypass elsewhere). Both sides of that comparison are resolved on the same terms — the roots through `absolutise`, the incoming path through `absolutise_target` — because a workspace root that is itself a symlink (the release default `$HOME/.baybo` often is) otherwise makes every bypass a silent miss, including `work/`'s for a run's own checkout. Under `permission = free` the gate is waived for `Write` and `Edit` regardless of path (see [`../permission.md`](../permission.md)); the audit commit, the size cap and the symlink refusal are unaffected. Detached HEAD or commit failure leaves the write in place and surfaces a `commit_warning`; a byte-identical `Write` is a no-op, not a warning. Such an edit does **not** change the running session's system prompt mid-turn; `ContextManager` re-resolves it on the next compaction (see [`agent.md`](agent.md)). |
| `MemoryDelete`                                                                                                                                                                                                                                                        | implemented | removes one file from the calling agent's own memory tree, audit-committing the removal; any other path is refused before any I/O, so the tool declares no gated resource at all — a prompt could only sanction a deletion that cannot happen. If the tree's `MEMORY.md` still names the deleted file, the tool output says so rather than rewriting the model's markdown. Exists because Bash `rm` gating is permission-mode-dependent (an `auto`-mode risk judge can wave a scoped `rm` through unprompted; `manual` routes to an approval an unattended dream pass never gets answered; `free` skips the check), so forgetting needs to be deterministic and audited regardless. See [`memory-builtin.md`](memory-builtin.md). |
| `Bash`                                                                                                                                                                                                                                                                | implemented | `sh -c` under the configured `permission` policy. `auto` and `manual` use the OS sandbox in **permissive filesystem** mode when an inner sandbox runner is available; if Baybo detects an outer container/sandbox, Bash silently skips the inner sandbox, and if no backend is available on a non-container host, Bash warns and runs without it. `free` runs directly while keeping the tool-layer work-dir jail and uv shim. A call may set `sandbox_permissions=require_escalated` only when the user explicitly requests unsandboxed execution; Baybo shows the exact command in a fresh approval prompt before changing a sandboxed route. Under `permission=free`, the route is already unsandboxed, so the override needs no prompt. Network enabled. No env/cwd persistence across calls. See `docs/modules/sandbox.md#filesystem-policy-workspace-vs-permissive`. |
| `Glob`, `Grep`                                                                                                                                                                                                                                                        | implemented | shell out to the `rg` (ripgrep) binary (`Glob` = `rg --files --glob`, mtime-sorted; `Grep` parses `--json`/`--null` output). Sensitive paths are filtered from `Grep` results via `baybo_security::is_sensitive_path`. `Grep` streams `rg` stdout through a record sink that filters as it reads, so every cap (500 rows / 4 MiB of rows / 4 MiB per `--json` record, plus `--max-count` per file in content mode) counts only post-filter output — how much a sensitive file matched never shows as a row, count, or truncation notice. It never answers with a blank: no hits (including hits that were all under sensitive paths — deliberately indistinguishable) is an explicit no-match message, non-UTF-8 and over-long hits are reported as omitted, and malformed `rg` output, a pipe-read failure, or an `rg` signal death is an error. See [`external-commands.md`](../external-commands.md) for the `rg` dependency. |
| `WebFetch`                                                                                                                                                                                                                                                            | implemented | renders the response as Markdown; when `prompt` is supplied, the agent layer has bound a side LLM into `ToolContext::lite_llm` (gateway/runtime path binds `Some`, argv-mode leaves `None`), AND the rendered content is at least `SUMMARY_MIN_CHARS` (2048 chars), runs a fixed-system extraction pass and returns the model's reply instead of the raw body. Shorter pages and LLM-less builds fall through to raw markdown — the prompt is silently ignored. |
| `WebSearch`                                                                                                                                                                                                                                                           | implemented | dynamic tool owned by `baybo-search`; returns ranked titles, URLs, and snippets through Tavily, Brave, or SearXNG. It never fetches result pages and is registered only when the configured provider can run. See [`web-search.md`](web-search.md). |
| `AttachFile`                                                                                                                                                                                                                                                            | implemented | streams a local file into `BlobStore`; the loop attaches it to the turn's final reply                                      |
| `PutBlob`                                                                                                                                                                                                                                                                | implemented | owner-only; streams any local file into `BlobStore` and returns structured `blob_id` / MIME / size metadata without attaching it; accepts an optional use-case-specific cap up to 100 MiB |
| `GetBlob`                                                                                                                                                                                                                                                                | implemented | the inverse of `PutBlob`: resolves a `blob_id` to the store's own payload path so an external process can open bytes the agent could previously only look at, returning `path` / `mime_type` / `size_bytes`. Writes nothing — the path is read-only, and the Bash sandbox re-binds `state/blobs/` read-only to make it openable. Unrestricted by channel (it *spends* a capability the caller already holds, where `PutBlob` mints one) |
| `Now`                                                                                                                                                                                                                                                                 | implemented | returns the current UTC + host-local time so the LLM can anchor relative-time reasoning; no parameters, no capabilities |
| `SecretAdd`, `SecretList`, `SecretCheck`                                                                                                                                                                                                                              | implemented | value-blind user-secret management (`builtin/secret.rs`); no delete tool — deletion is CLI-only. See [Secret access](#secret-access) |
| `JobList`, `JobStop`                                                                                                                                                                                                                                                  | implemented | view and kill the conversation's in-flight background jobs (detached subagents and `Bash` commands) via `BackgroundJobControl`; they ignore `background_eligible` (observing is not creating) and report nothing in flight where no manager is wired |
| `Echo`                                                                                                                                                                                                                                                                | debug-only  | returns params verbatim; registered only under `debug_assertions` for round-trip smoke-testing              |
| `CronCreate`, `CronUpdate`, `CronDelete`, `CronPause`, `CronResume`, `CronList`                                                                                                                                                                                                     | implemented | live in `baybo-cron::tools` (not `baybo-tools::builtin`) because they hold `Arc<CronScheduler>`; registered from `crates/baybo/src/runtime.rs` after the scheduler is constructed. `CronUpdate` edits a job in place and is the tool to reach for whenever a job changes — it keeps the job's id, and with it its past runs and the conversations they opened, which delete + create throws away. `CronPause`/`CronResume` take a job out of the firing schedule and back in (resume recomputes the next fire from now); `CronDelete` moves it to the recycle bin, where only the human surfaces (web page, admin API) can see or restore it — `CronList` returns live jobs only. See [`cron.md`](cron.md) |
| `Skill`                                                                                                                                                                                                                                                               | implemented | lives in `baybo-skills::tools` (parallel to `baybo-cron::tools`) because it holds `Arc<SkillRegistry>` + `Arc<dyn SkillRiskCheck>`; registered from `crates/baybo/src/runtime.rs` after the assessor is constructed. Mode 1 (no `file_path`) returns the SKILL.md body plus a categorized inventory of helper files (`references/`, `templates/`, `scripts/`, `other`). Mode 2 (`file_path` set) returns a sub-file's contents with path-traversal protections. Risk assessor and `required_env` approval gate fire on every call. |
| `SkillInstall`                                                                                                                                                                                                                                                        | implemented | lives in `baybo-skills::tools` alongside `Skill`. Installs into the **caller's own resolved persona skill directory**, picked from `ctx.agent_id`; the built-in and unbound sessions use `personas/baybo/skills/`, while new project agents resolve below `personas/project/`. Validates a source directory (must contain a parseable SKILL.md, must be outside that same directory, must not collide with an existing install there), runs the risk assessor (`Dangerous` aborts with `ToolError::Denied`), copies the tree via a staging-and-rename for atomicity, registers the destination, then triggers `SkillRegistry::reload()` so the new skill is available next turn. Declares `WriteFile` capability. |
| `SkillUninstall`                                                                                                                                                                                                                                                      | implemented | symmetric counterpart to `SkillInstall`. Resolves the name through `get_scoped`, so one the session cannot see is a plain `NotFound` rather than a refusal that confirms it exists; then refuses if it has no on-disk source or its canonicalized `source_path` doesn't sit under the caller's **own** directory (so compiled-in builtins, another agent's folder, and registry-only or third-party-mounted skills aren't deletable). Removes the directory recursively, then triggers `SkillRegistry::reload()`. Same `WriteFile` capability. |
| `TaskCreate`, `TaskGet`, `TaskList`, `TaskUpdate`                                                                                                                                                                                                                      | implemented | the session planning checklist — live in `baybo-task::tools` (hold `Arc<dyn TaskStore>`); registered from `crates/baybo/src/runtime.rs`. The agent loop re-injects a throttled model-facing reminder (a nudge after ~10 turns without task management) and emits the live list to the web checklist unthrottled. See [`task.md`](task.md). |
| `DeckCardList`, `DeckCardGet`, `DeckCardCreate`, `DeckCardUpdate`                                                                                                                                                                                                                                     | implemented | live in `baybo-deck::tools` (hold `Arc<DeckManager>`); registered from `crates/baybo/src/runtime.rs` after the deck manager is constructed. **Authoring pair** (`Create`/`Update`): install / replace a card from a staged bundle directory; both run the dry-run gate (static validation with mandatory response schemas → real host boot → one refresh-op invocation → successful schema-checked first snapshot) before anything goes live. Null, oversize, off-schema, and top-level `error` first results fail the tool call; success returns a bounded structural `first_snapshot` summary without copying its value into the agent transcript. Runtime op results and `ctx.emit` snapshots use the same response validators. `Trusted` + `ReadFile` (they read the agent's staged dir). **Discovery pair** (`List`/`Get`): `List` returns every live card's id/title/size/enabled/spec_hash; `Get(card_id)` returns the card's four source files inline — together they let the agent update a card it didn't author in this conversation (resolve description → uuid, edit from real source) since its file tools can't reach the deck root; `Trusted`, no filesystem capability (they read through the manager). All four are `channels: [owner]`. See [`deck.md`](deck.md) |
| `spawn_subagent`                                                                                                                                                                                                                                                      | implemented | lives in `baybo-subagent::tool` (holds the spawner, subagent registry, session manager, and the shared `SubagentDispatchLimiter`); registered from `crates/baybo/src/runtime.rs`. See the concurrency section below for why it is `Independent`. |
| `viking_recall`, `viking_store`, `viking_forget`, `viking_archive_expand`                                                                                                                                                                                             | implemented | the memory backend's own tools (`crates/memory/src/backends/openviking.rs`); registered from `crates/baybo/src/runtime.rs` as builtins whenever memory is enabled — whatever `Memory::tools()` yields. See [`memory.md`](memory.md). |
| `AskUser`                                                                                                                                                                                                                                                               | implemented | lives in `baybo-human-ask::tools`; available on the owner and TUI channels, `ToolTriggerScope::UserConversation`, `ToolConcurrency::Exclusive`, and `sole_call() == true` (rejected pre-dispatch if batched alongside other tools). Presents 1–4 structured multiple-choice questions through `ToolContext.question` (`QuestionHandle`), survives gateway restarts via `human_asks`, and returns `{ "answers": [...] }`, `{ "declined": true }` or `{ "cancelled": true }`. See [`human-ask.md`](human-ask.md). |
| `Agent`, `SendMessage`, `EnterPlanMode`/`ExitPlanMode`, `EnterWorktree`/`ExitWorktree`, `LSP`, `Monitor`, `NotebookEdit`, `TaskStop`/`TaskOutput`, `ToolSearch`, `Team*`                                                                                   | TODO stub   | lives in `builtin::todo`; not auto-registered — each depends on a backing subsystem that has not yet landed (`TaskStop`/`TaskOutput` need the background-task runtime) |

### Optional fields under strict schemas

Every optional property exposed by a built-in tool has an inert value a caller
can send when its function-calling layer materializes all schema properties.
The convention is empty string for an unset free-form string, `0` for an unset
optional number, `false` for an action boolean, an empty array for no supplied
items, and a named enum value such as `all`, `any`, `default`, or `unchanged`.
When an empty array or false value would otherwise be a real mutation, the tool
exposes a separate positive intent (`clear_depends_on`, `unblock`, `reopen`,
etc.). This normalization happens at each domain tool's execution seam, before
the value reaches its manager/store.

The rule covers Baybo-owned static tools. An MCP server owns its dynamic JSON
schema and parameter semantics; Baybo cannot safely invent no-op values for an
external tool, so repeated failures there are handled by the generic failure
detector inside the agent's turn progress monitor instead.

`ToolRegistry::with_defaults(blob_store, workspace_paths, proxy, permission)`
registers the implemented set with `TrustLevel::Trusted` manifests declaring their
capabilities (`ReadFile`, `WriteFile`, `Http`, `ExecCommand`). No LLM handle is
threaded through the constructor or the
`default_tools(DefaultToolsConfig { blob_store, process_manager, workspace_paths, proxy, permission, builtin_memory })`
factory; `WebFetch`'s prompt-driven extraction reads its LLM from the per-call
`ToolContext::lite_llm` slot the agent layer binds at tool-call time. `workspace_paths`
is forwarded to `Edit` (and `Write`/`Bash`) so the `personas/` write guard binds to
the real workspace rather than a path-string heuristic. `proxy` is the optional
egress proxy handed to `WebFetch` (which also uses the supplied `BlobStore` to
archive the fetched raw content), and `permission` is the shared
`LivePermissionMode` handle described in the permission policy section — shared with `Write` and `Edit`, which read it for the `free` waiver.
`AttachFile` is part of this default set and uses the supplied `BlobStore` to
stage channel attachments. `PutBlob` is the owner-only reference-producing
counterpart: it returns `ToolOutput::Json` rather than
`ToolOutput::WithAttachments`, so a skill can embed the capability id in its own
protocol without creating a duplicate file card. Everything up to and including
the store write lives once in `builtin::blob_upload`: `LocalBlobFile` for
absolute/sensitive-path checks, regular-file and size validation and the
streaming write, plus `resolve_mime_type`, the shared `BLOB_TOOL_TIMEOUT`, and
the `path`-derived progress label and `ReadFile` access declaration. Only their
delivery semantics differ, so only their `execute` bodies do — the divergent
halves (probing duration/pages/dimensions and building a media `ContentBlock`
versus returning a JSON reference) stay per-tool rather than collapsing into one
`match` on a mode flag, and the two manifests stay separate because
`channels: [owner]` is the only enforced gate on minting a bearer `blob_id`.
`resolve_mime_type` is shared for a concrete reason: it treats an empty override
as unset and rejects a newline-bearing override, which otherwise reaches `HeaderValue::from_str` in the
gateway's blob download, gets refused there, and serves the bytes with no
`Content-Type` at all. `AttachFile` skipped that check while `PutBlob` made it
— exactly the drift a shared seam exists to prevent. Both name the parameter
`mime_type`.

`GetBlob` (`builtin::get_blob`) closes the other direction. Without it
`BlobStore` is a **write-only port at the tool layer**: `AttachFile` and
`PutBlob` mint capability ids, every other consumer in the system (the
gateway's `GET /v1/blobs/{id}`, the LLM request builder, channel sidecars,
deck's `ctx.fetchBlob`, iOS) can spend one, and the agent that mints them
cannot — so an agent holding a user's photo saw the pixels and had no way to
name the file for a subprocess.

**It writes nothing, and it does one thing.** It answers with the store's own
payload path — `{path, mime_type, size_bytes}` — and the Bash sandbox
re-exposes that tree read-only (see below). It deliberately does not also
deliver the image to the model's own vision input: that is a second, separate
capability, and bolting it onto path resolution would make the tool two tools
wearing one name. Three invariants:

- **Resolve through `stat`, never by deriving a path from the digest.** The
  trailing token on a `blob_id` is the store's only read capability and the
  payload is named by the hex alone, so a hand-rolled derivation would drop
  the gate — and a tool whose *answer is the path* is the worst place to drop
  it. The derivation lives once, in `SqliteBlobStore::local_path`, behind the
  same `stat` the security note on `BlobStore::open_at` mandates; the trait
  default refuses rather than guessing, so a backend with no on-disk payload
  (the in-memory fake, any future remote store) reports "not available here"
  instead of inventing a path. `WebFetch`'s private `blob_local_path` mirror
  of that layout is gone with it.
- **Read-only is load-bearing, not a limitation to relax.** The payload is
  content-addressed and shared by every row with the same digest, so one
  in-place edit rewrites every blob referencing that content. The description
  states the hazard — one shared copy — and stops there rather than
  prescribing a copy-it-first recipe: under a sandbox the shell's own
  `Read-only file system` teaches that at the moment it is needed, and under
  `permission = free` there is no sandbox, which is exactly why the *reason*
  is what the model is told.
- **Cross-session reach is not gated here and should not be.** The `blobs`
  table has no session column, and `baybo session export` is unscoped and
  already reachable from Bash — a gate on this tool would break the legitimate
  parent→subagent and cron-fire handoffs while leaving the real enumeration
  path open. If that ever needs closing, it belongs on `session export`.

Reaching that path from a shell needs **two gates to agree**, at different
layers. `baybo_tools::shell_reachable_workspace_roots` is the single list
both read: the caller's own `skills/` and `<root>/state/blobs/`.

1. `BashTool` walks the command string and rejects any absolute token inside
   the workspace but outside `work/` (`require_command_paths_within_work_dir`)
   — everything on the list is exempt.
2. The agent runtime binds the same entries read-only over the `$BAYBO_HOME`
   tmpfs mask when it builds the sandbox.

**The tool-layer check runs first**, before a process exists, so the two fail
in opposite and equally silent ways: exempted but unbound resolves inside the
empty mask (`No such file or directory`), bound but unexempted is refused on
the string and the mount is never reached — `ffmpeg -i <blob path>` comes back
`InvalidParams`. These were two independently maintained lists and drifted
exactly that way, which is why the function exists instead of a comment asking
the next editor to keep them in step. The exemption is lexical and cannot
distinguish a read from a write, so read-only is the sandbox's doing; under
`permission = free` there is no sandbox and both roots are writable, the same
trade the `skills/` exemption has always made. Mount order is last-wins, so a child of a
masked directory can be re-exposed for itself alone: verified end-to-end
against real `bwrap`, a sandboxed shell reads a blob payload in full, gets
`Read-only file system` on any write to it, and still sees `state/` as
containing nothing but `blobs` — `storage.db` (every transcript, the secrets
rows, and every blob's `read_token`) and the browser profile's cookies stay
gone. That containment is the reason the bind is one subdirectory and not
`state/`; `path_visibility` in `crates/sandbox/src/spec.rs` pins it.

`GetBlob` deliberately does **not** declare `ExecCommand`: that is what builds
a per-call sandbox, and the tool itself has no business inside one.

Stubs exist so downstream can register them once their backing subsystem is
ready without having to invent the tool name/schema at that point.

## Design Decisions

### Unified abstraction across execution surfaces

`ToolRegistry::policy_digest` fingerprints ordinary registrations and their
governance, channel and trigger constraints and native Read status. For MCP
it hashes the sorted, validated source identities, including the endpoint,
trust, trigger scope and capabilities. A change to that binding invalidates
the old authority. Losing and rediscovering the tools of the same configured
server keeps the revision stable. The cache shares the registration lock.
[Owner Work](super-agent.md#authorization-lifecycle) observes
`McpRuntime::policy_ready()` throughout the Gateway lifetime. The watch
starts false and becomes true after a successful configuration read and
validation, before remote handshakes. An unreadable or invalid file and
teardown suspend authorized operations.

An inherited Worker call to a configured `server/tool` waits for that
server to register. Closed transports reconnect on reconciliation. An
idle HTTP transport may outlive its server, so a Work call checks the
first page of `tools/list` before sending `tools/call`. Failure invalidates
only the observed peer. Reconnection runs through the usual policy and
tool checks. The waiting path never resends a dispatched call. An unknown
source or missing tool on a live server takes the usual error path.

`ToolRegistry` exposes a single `Tool` interface: Rust tools implement it directly. This keeps `AgentLoop` independent of execution shape.

### Secret access

User-managed secrets (env-var-style tokens) reach tools through
`ToolContext::secrets: Option<Arc<dyn SecretAccess>>`, bound by the agent layer
like `ToolContext::lite_llm` (gateway/runtime binds `Some`, argv-mode leaves `None`;
consumers fail closed). The concrete impl is `SecurityGateway`, so `resolve_env`,
`redact` and `sanitize` reuse the same deterministic mint + vault pipeline as
input sanitization, while `add`/`list`/`exists` delegate to
`baybo_security::UserSecretManager` (the `user_env.<NAME>` namespace). Tools see
only the trait.

- **`SecretAdd` / `SecretList` / `SecretCheck`** (`builtin/secret.rs`) — add a
  secret (the value is resolved from a placeholder at the reveal boundary, so
  the agent never holds plaintext), list names, and check existence. Value-blind:
  no tool ever returns secret material. There is **no** delete tool — deletion is
  CLI-only.
- **`Bash` `secret_env`** — names listed there are resolved to plaintext and
  injected as env vars into that one child process (via `SpawnOpts::extra_env`
  through the sandbox, never the command string), then exact-redacted out of
  stdout/stderr before blocking or foreground-completed detached output returns.
  If the command overruns and moves to the background, stdout/stderr files and
  completion tails are stored raw and may contain echoed secret values; that risk
  is recorded in the background handoff warning. The agent only ever passes
  names; injected names (never values) are recorded via `tracing` for audit (no
  approval prompt — the user already chose to store the secret).

Full design + rationale: [`../secret-management.md`](../secret-management.md).

### MCP client support

The `mcp` submodule (`crates/tools/src/mcp/`) implements an MCP **client**
that surfaces every tool advertised by a configured MCP server through the
agent loop's `Tool` path. Per the workspace's "MCP scope is agent-loop only"
rule, MCP tools never bridge to slash, mention, or elicitation surfaces.

- **Configuration** lives in `<workspace>/config/.mcp.json` (loaded/written by
  `baybo_tools::mcp::McpFile`). Each entry carries a `name`, a transport
  (`stdio { command, args }` or `http { url }`), a `trust_level`, an
  optional `capabilities` set, and an optional `oauth { client_id,
  callback_port }` block. **Nothing secret lives in this file** — env
  bags, header bags, OAuth client secrets, and OAuth refresh/access
  tokens all live in `SecretVault` under the `mcp.<name>.…` namespace
  (`baybo_tools::mcp::vault_keys`).
- **Tool wrapping** — every server-side tool descriptor becomes an
  `baybo_tools::mcp::McpTool` named `<server>/<tool>` so MCP names cannot
  collide with builtins. Each `McpTool` carries an `Arc`-cloned
  `Peer<RoleClient>` that proxies `call_tool` over the connected
  rmcp transport.
- **Reconciler** (`McpReconciler`) re-reads `.mcp.json` every 5 seconds,
  computes a per-entry identity hash (transport + trust + capabilities +
  OAuth client_id), and connects/disconnects accordingly. Connections
  are torn down + re-established when the identity hash changes;
  `register_dynamic` / `unregister_for_source` keep the registry in
  sync. `start` returns an `McpRuntime` handle that owns cancellation and the
  reconciler task; `ManagerGraph` retains that handle. Shutdown cancels an
  in-flight tick, closes all sessions concurrently, and awaits the task only
  until the runtime-wide deadline so a hung exchange cannot prevent the
  process-manager sweep.
- **OAuth** — the `oauth` submodule (`baybo_tools::mcp::oauth`) drives
  OAuth 2.1 + PKCE + Dynamic Client Registration via rmcp's
  `OAuthState`. The flow runs **inline inside `baybo mcp add`** for HTTP
  transports when any OAuth flag (`--client-id`, `--client-secret`,
  `--callback-port`) is passed: discovery → DCR (if no client_id) →
  PKCE → browser launch via `open::that` → localhost callback listener
  (axum) on `--callback-port` (or an ephemeral port) → token exchange →
  vault persistence. Failed authorization → no `.mcp.json` mutation.
- **Trust + capabilities** — the entry's `trust_level` becomes the
  `ToolManifest`'s ceiling; defaults are `[Http]` for HTTP and
  `[Http, ExecCommand]` for stdio.  The existing
  `ToolExecutor::validate_trust` rule still fires (e.g. an `installed`
  server may not declare `WriteFile` or `ExecCommand`). MCP tools carry no
  approval-gated resource accesses (`resource_access_for` returns an empty
  list for every server — the interim rule in
  [`todo/mcp-tool-approval.md`](../todo/mcp-tool-approval.md)), so MCP calls
  never prompt.

- **Unattended turns** — cron fires and subagent turns are unattended by
  turn kind (`TurnInputKind::is_attended`); the executor sends their asks to
  `PolicyDenyGate`, so any approval-gated resource access is denied without a
  prompt (nobody can answer one). Since MCP tools declare no
  such accesses, they run in cron/subagent sessions exactly as in chat. See
  [`cron.md`](cron.md).

### Embedded MCP servers

Beyond user-configured `.mcp.json` servers, the binary ships its own
always-on MCP servers (`EmbeddedMcpServer`, `mcp/embedded.rs`). A
tool-domain family builds an `EmbeddedMcpProfile` via a
`*_mcp_profile()` helper (`browser_mcp_profile` today); the boot path
collects whichever profiles fire and `embedded_servers` materialises
each into the `EmbeddedMcpServer` entry the reconciler consumes (all
re-exported from `mcp/mod.rs`). Embedded entries are baked into the
binary and never appear in or are editable via `.mcp.json`.

- The reconciler merges embedded servers with the user list on every
  tick; embedded names win on collision and shadow any same-named
  `.mcp.json` entry. Embedded children are probed for liveness and run
  with **restart-on-disconnect backoff** (`mcp/reconciler.rs`) so a
  crashed child surfaces as disconnect-and-reconnect.
- An **embedded server with `capabilities=[]`** yields an empty
  per-server resource list, so its tools **skip per-call approval**
  (`mcp/reconciler.rs`) — the contract being "Baybo controls the spawn
  and trusts the vendor; don't gate on the transport command." Embedded
  servers that *do* declare capabilities still get the transport-derived
  approval like any stdio server.
- **A user server's connect is bounded (`USER_CONNECT_TIMEOUT`, 90s); an
  embedded server's is not.** `connect_server` is awaited inline by
  `tick`, which the run loop awaits in turn, so a connect that never
  returns does not fail one server — it stops the reconciler outright,
  and silently, because nothing is left running to log. Every later
  `.mcp.json` edit is then a no-op, including the ones `baybo mcp
  add/remove` makes. Timing out is safe to do bluntly: the child is owned
  by the connect future and `ManagedChild::Drop` SIGKILLs its process
  group, so abandoning the future reaps it. Embedded stays unbounded
  because the browser sidecar's docker build / Chrome download is
  indistinguishable from a hang at this layer — the real fix there is for
  the sidecar to connect its transport first and background the heavy
  work.

The browser sidecar arrives as one of these embedded servers; see
[`sidecars.md`](../sidecars.md) for the CDDM wrapper, security
trade-offs, and docker mode in depth rather than duplicating it here.

### Skill tool

The `Skill` builtin is the LLM's entry point for declarative skills.
Lives in `baybo-skills::tools` so it can take `Arc<SkillRegistry>`
without `baybo-tools` gaining a dep edge into `baybo-skills`.

- **Visibility:** `ContextManager::ensure_seeded` appends a skill
  reminder once per fresh session — a persisted `Role::User`
  agent-context row (`render_skill_reminder`) listing every
  `agent_invocable && trust_level != Untrusted` skill. The `Skill`
  tool itself is always registered; when the registry is empty the
  reminder is skipped, so the LLM never sees a usable list and won't
  call.
- **Slash expansion:** `/<cmd> [args]` is expanded before the first
  LLM call by `ContextManager::expand_slash_command`: the skill's body
  (via `baybo_skills::render_skill_for_slash`, `{{session_id}}`
  substituted) is appended as a hidden agent-context row. This
  deliberately skips the risk assessor — an explicit user slash command
  is treated as authorized. Linked sub-files still carry an inventory +
  hint so the model pulls them with a follow-up `Skill` tool call, which
  does run the full gate (risk assessor, env-var approval).
- **Manifest:** `TrustLevel::Trusted`, no capabilities — the tool
  itself only renders metadata and reads files inside the
  operator-controlled skill directory; outbound side effects all
  happen through whatever tools the skill body subsequently prompts.
- **Output:** `ToolOutput::Json` with `name`, `description`,
  `content`, `path`, `skill_dir`, `linked_files{references,templates,scripts,other}`,
  optional `args`, optional `risk_warning`, and a `usage_hint`. Mode 2
  (`file_path` set) collapses to `{name, file, content, file_type}`.
- **Risk:** verdict from `Arc<dyn SkillRiskCheck>` (impl in
  `baybo-skills-assessor`). `Dangerous` → `ToolError::Denied`;
  `Suspicious` → response carries `risk_warning` and a
  `SessionNotifier` warn (when wired); `Safe` runs silently.
- **Env-var gate:** `SkillRequirements::required_env` is checked
  *before* prompting — any missing var fails with
  `ToolError::Execution`. If everything is set, an approval prompt
  fires using the new `ResourceAccess::Env { vars }` variant. Env
  *values* are never templated into the response; the skill body is
  expected to instruct downstream tool calls on how to read them.

See [`skills.md`](./skills.md#selection-pipeline) for how the skill
list is rendered and reused for slash-command matching.

### Capability-driven governance

`ToolManifest` carries coarse capability ceilings (`ToolCapability`): `ReadFile`, `WriteFile`, `Http`, `ExecCommand`. The manifest answers "what *kind* of thing may this tool do"; the concrete resource per call comes from `Tool::accessed_resources(params)` as [`ResourceAccess`] and is what the approval gate routes on. Trust level is a separate axis enforced before execution.

The manifest also carries `channels: Vec<ChannelType>` (empty = every channel, the norm). It is one of **three** axes that decide which tools a session is offered; the second is `Tool::trigger_scope() -> ToolTriggerScope` (`Any` / `CronConversation` / `ProjectBoard` / `SharedWorkspace`), and the third is the subagent profile's own `tools:` list (below). The first two are enforced twice — the agent loop assembles the LLM's tool list via `ToolRegistry::tool_definitions_for_session(&session.channel, ToolSchemaContext { trigger, background_eligible }, allowlist)` so other sessions never see the tool (channel, trigger and the session's `background_eligible` bit are all session-stable, so the list stays byte-identical across calls and the prompt-cache sort guarantee holds), and the executor refuses a call that names it anyway (omission is not a gate against a hallucinated or skill-body-prompted name).

Each `trigger_scope` variant restricts to a range: it names where the tool would have **nothing to act on** — `report_nothing` has no fire to silence outside a recurring cron conversation, `Issue*` has no board to name outside an issue run or project-linked cron fire, the browser server is one process-wide Chrome and a card's run was cut its own checkout precisely so it would not share — so offering it elsewhere would be offering an action that can only fail. An MCP server carries the axis too, as `McpServerEntry::trigger_scope` in `.mcp.json` (`#[serde(default)]` = `Any`, so a file written before the field kept every server everywhere); every tool the reconciler registers for that server answers with it, and the value is folded into the server's identity hash so an edit reconnects rather than leaving the previously-registered tools in place. The deck tools (`DeckCardList`/`DeckCardGet`/`DeckCardCreate`/`DeckCardUpdate`) carry `channels: [owner]` — the deck is the owner's surface — *and* `SharedWorkspace`, because an issue run is dispatched on the owner channel too and the channel axis alone never kept them out of one.

The third axis is a **budget, not a boundary**, and is the only one of the three that isn't: a subagent profile's frontmatter may carry `tools: Read, Grep, …` (comma-separated — the profile frontmatter parser is a scalar-only YAML subset), and a child on that profile is offered only those, intersected with what its channel and trigger already allow. No key means unrestricted, so a profile written before the key — or loaded from outside the workspace — keeps what it has. The executor does **not** refuse a name outside the list; it is there to keep a read-only child from carrying a 60 KB tool block it will never call. Three of the four built-ins name a list (`explorer`, `planner`, `reviewer`); `general-purpose` exists to mutate the workspace and names none. The list is pinned onto the child's session row at spawn, beside `subagent_type` — the spawn tool holds the profile, the spawner holds the row — so it is fixed for the session's life like the other two axes and cannot move when the profile file does.

Typical rules:

- `Untrusted` tools may not auto-execute
- `Installed` tools may not declare `WriteFile` or `ExecCommand` (requires `Trusted`)
- Concrete paths/hosts/commands are gated by user approval, not by manifest
- A `channels`- or `trigger_scope`-restricted tool is invisible and refused outside its scope

`Tool::output_source() -> OutputSource` is a third, independent axis: what the tool's *output is made of*. `OutputSource::DeclaredFiles` means every byte of the output came from a path the same call listed in `accessed_resources`; `OutputSource::Opaque` (the default) is everything else. Exactly one tool overrides it — `ReadTool` — and it feeds one consumer: the agent's prompt-injection scanner, which demotes a detection in workspace-local content by one severity tier (see `docs/modules/security.md`, "Severity is scoped by output provenance"). It grants no capability and relaxes no gate.

**The bar is enumeration, not containment.** `GrepTool` and `GlobTool` read nothing but local files and are still `Opaque`, because they declare only their search **root** while their output is drawn from everything under it — a symlink out of the checkout, a vendored dependency, a `node_modules` tree. A consumer that checks the declared path against the checkout has therefore checked a path the content did not come from, and `OutputProvenance::classify` would hand back `WorkspaceLocal` for text that came from anywhere. Only a tool that names the files its output is made of may claim `DeclaredFiles`; `Read` does, which is why it is the only one.

It is a separate method rather than something inferred from `accessed_resources`, because **an empty access list is not evidence of locality**: `WebFetchTool::accessed_resources` returns `[]` for every hostname URL (the host-shape policy below), so inferring "local" from "declared nothing" would demote the widest external-content channel in the system. `BashTool` is deliberately `Opaque` for the same reason as `Grep`: it declares `ExecCommand`, and `curl` / `git fetch` / `gh api` all come out of it.

### User-approval gate

`ToolExecutor` reads the [shared channel gates](channels.md#channel-registry) per call. For attended turns, approval lookup falls back to `AutoDenyGate`. Unattended turns use `PolicyDenyGate`. The following rules determine which resources existing grants cover.

- `ReadFile` / `WriteFile` — component-aware path prefix (`Path::starts_with`). Approving `/tmp/a` covers `/tmp/a/b` but not `/tmp/ab`. Read and write are independent (an approved read does not cover a write). `ReadFile` is unconditionally bypassed by `ToolExecutor` (read is non-destructive; per-path prompting is friction without a safety win), but the matching rule is still defined for tools that gate writes via this mechanism.
- `Http` — `HostPattern::Exact` is case-insensitive equality; `HostPattern::Wildcard("foo.com")` covers `foo.com` and any subdomain but not `barfoo.com`. `ResourceAccess::to_approved()` produces `Exact` only — wildcards are operator-authored.
- `ExecCommand` — exact full-command string match (no shell tokenization). `BashTool::pre_execute_ask` returns a cacheable `BeforeExecute` ask for every executable command when `permission=manual` and `sandbox_permissions=use_default`, including commands that read or edit files such as `cat foo` and `sed -i …`; runs the destructive-command risk judge in `auto` and returns a cacheable `BeforeExecute` ask only when the judge requires approval; and returns `None` in `free`. Under `auto` or `manual`, `sandbox_permissions=require_escalated` returns an **uncached** (`cacheable: false`) `BeforeExecute` ask (merging the destructive-command warning when applicable) so a cached approval for the sandboxed command cannot authorize the wider route, while `ApproveAlways` never writes it to the cache. Under `free`, it is a no-op because the route is already unsandboxed. Only the post-failure unsandboxed retry remains a `DuringExecuteResumable` prompt through `ApprovalHandle`.

For cacheable requests, `ApprovalDecision::ApproveAlways` promotes newly approved accesses into `ApprovedResource` entries that the executor pushes directly into the shared `Mutex<Vec<ApprovedResource>>` provided by `AgentLoop`. After all tool calls in a turn complete, `AgentLoop` flushes the contents back into `SessionState::approved_resources` so they survive session replay.

#### What each builtin actually declares

Tools decide what `ResourceAccess` to declare from their parameters; the matching rules above only describe coverage *given* a declaration. Two builtins deliberately suppress declarations to skip prompts that wouldn't add safety:

- **`Read`** declares `ReadFile`, but `ToolExecutor` unconditionally drops it from the uncovered set. The tool still runs through `baybo_security::is_sensitive_path` for the actual access decision.
- **`WebFetch`** is host-shape conditional (see below). `SafeResolver` + `is_blocked_ip` at DNS resolution time and `validate_url_with` at parse time are the load-bearing SSRF guards; the approval gate exists only for the *one* shape those checks cannot decide on.

#### WebFetch host-shape policy

`WebFetchTool::accessed_resources` returns one of three things based on the URL's host:

1. **Hostname URL** (`https://example.com/`) → `[]` → no approval. The `SafeResolver` (custom `reqwest::dns::Resolve`) runs `is_blocked_ip` over every resolved address and drops any that land in reserved ranges; if all addresses are blocked the connection fails before any byte goes out. Per-fetch hostname prompts add friction without catching anything the resolver doesn't already catch, and the LLM's normal "fetch a doc URL" path is the dominant case.
2. **Literal IP that the SSRF floor would reject** (RFC1918, loopback, link-local, CGNAT, IPv6 ULA, link-local v6, unspecified, IPv4-mapped-v6) → `[]` → no approval. `validate_url_with` fails the call at parse time so the prompt would just stack a click in front of an error. WHATWG-canonicalised forms (`http://2130706433/`, `http://0x7f000001/`, `http://0177.0.0.1/`, `http://127.1/`) reach this branch via `url::Url::host_str` returning the dotted form.
3. **Literal *public* IP** (`http://1.2.3.4/`, `http://[2001:db8::1]/`) → `ResourceAccess::Http { host }` → approval prompt. RFC range checks can't tell a routable IP that belongs to internal infrastructure from a real public service, so this is the only shape where human-in-the-loop adds something `is_blocked_ip` can't.

This is a deliberate departure from "concrete HTTP hosts are gated by approval" — `WebFetch` is the only HTTP-emitting builtin where the per-call resolver guarantee makes the prompt redundant. MCP tools sidestep the question entirely — they declare no approval-gated accesses at all (see the MCP client section above).

Cross-host redirects are still rejected inside the redirect policy (with a "re-issue WebFetch on the new URL" error) so a host change is always visible in the call trace, not silently followed inside `reqwest`. Per-hop SSRF re-validation runs on every redirect target regardless.

`Tool::reveal_secret_params` controls whether vault placeholders in arguments are resolved. It defaults to true. `CronCreate` and `CronUpdate` preserve placeholders and require a fresh, uncached approval for a [preflight command and its vault names](cron.md#execution-and-authority). `AskUser` keeps placeholders in the questions sent to the client and saved in the ask ledger. Schema pre-validation and `pre_execute_ask` use the same argument policy as execution. The executor re-masks returned approval data before using it in the UI, ledger or session cache. `ApprovalHandle::record_pre_execute_approval` records the authorized resources only for this invocation; mutable tools use `require_pre_execute_approval` to verify their current requirements before using them. Resume carries the original ask resources and rejects requirements they no longer cover.

This crate holds the approval **ports** only. The channel-backed gate and its queue live in `baybo-human-ask` (see [`human-ask.md`](human-ask.md)): `ChannelAskGate` writes the ask to the `human_asks` ledger, enqueues it on the channel's `AskQueue`, wakes the channel, and waits with no timeout for resumable asks (`BeforeExecute` and `DuringExecuteResumable`) — a non-resumable `DuringExecuteNonResumable` approval (the default for `request_uncached`) expires after `DURING_EXECUTE_APPROVAL_TIMEOUT` (30 min) with a `TimedOut` denial; `PolicyDenyGate` records an unattended denial. `ApprovalGate::request(req, site, cancel)` takes an `AskSite { channel, phase }` (which queue the ask belongs to, and whether it was raised before or during execution) and an `AskCancel` carrying the turn's `TurnTokens { turn, release }`. `CancelOrigin::of(&tokens)` — `Ancestor` iff the release token tripped (shutdown, or the idle reaper's release) — is the one place a gate decides whether a cancel abandons the ask (`Turn`) or leaves it pending for whoever resumes it (`Ancestor`). `ApprovalHandle::new(gate, tool_call_id, turn_id, park, cancel)` raises mid-execution prompts (`DuringExecuteNonResumable` for `request_uncached`, or `DuringExecuteResumable` for `request_resumable_uncached(resumer, ...)` when the owning tool wires `Tool::during_execute_resumer`) on the requesting user's channel and holds the call's `ParkGauge` while it waits, so the executor's deadline can tell a parked call from a slow one.

#### Why a refusal is never just "denied"

A gate returns `ApprovalOutcome { decision, resolution }`, and `ApprovalHandle::request_uncached` and `request_resumable_uncached` hand the whole thing back rather than only the decision. The decision alone cannot carry the difference: a human's "no", a prompt torn down by a cancel, and a standing policy that never asked anyone all arrive as `ApprovalDecision::Deny`.

Every refusal a tool or the executor reports to the model is therefore worded from `refusal_reason(resolution)` — the single home for that prose, in `crates/tools/src/approval.rs`. Telling the model a person refused when nobody looked is how it learns to argue with somebody who was never there. A cache hit resolves as `Policy` for the same reason — a standing rule decided it, nobody was asked.

`ApprovalGateMap` keeps two `DashMap`s — `type_level: DashMap<ChannelType, Arc<dyn ApprovalGate>>` for sidecar registrations and `session_level: DashMap<(ChannelType, SessionId), Arc<dyn ApprovalGate>>` for session-scoped clients. `get(channel, session_id)` tries the session-level entry first and falls back to the type-level gate, returning `AutoDenyGate` when neither is present. `ChannelRegistry::install` adds type-level gates. Connections can detach and reconnect without removing those gates.

### Work restrictions

The [execution context](agent.md#execution-context) applies the same
restriction to discovery and the pinned adapter after `ToolInvoke` resolution.
`Tool::is_native_read` uses `Any` to check the concrete adapter. Registering
another tool named Read cannot grant it scoped access. The executor records
possible effects before invoking any other adapter and observes a typed
denial before error sanitization turns it into text.

The native `ReadTool::execute` uses `ToolContext::read_policy`.
`ReadPolicy::Standard` consults the configured virtual resolver before
ordinary file access. `ReadPolicy::WorkDirOnly` skips virtual reads and opens
only regular files beneath `<workspace>/work/` using descriptor-relative `openat` and
`NOFOLLOW`. A permission waiver leaves this check in force.

`background::DispatchRecord` can carry the owner's task tracker. It counts
each terminal future from the foreground window through handover and cleanup.
The supervisor registers all jobs under their normal handles for `JobList`
and `JobStop`. A common escort handles cancellation, shutdown and cleanup.
It sends notifications to actors or returns results to the owning Turn.

### Bash permission policy

`permission`: `auto` (default), `manual`, or `free`. `auto` judges destructive commands before the active execution route and judges sandbox failures before automatic unsandboxed retry; if the judge does not approve automatic escape, Baybo asks for approval.

Each call also carries `sandbox_permissions`: `use_default` (the default) keeps
the configured route, while `require_escalated` is reserved for an explicit
user request to run that command without the OS sandbox. The latter is a
per-call privilege change, not a standing mode: Bash raises a fresh uncached
approval containing the exact command, then selects the unsandboxed route only
after approval. An optional `justification` supplies the user-facing question
or reason at the top of that prompt; empty or omitted input uses Bash's generic
question, while the exact command and fixed host-access warning are always
shown. A cached approval for the same command's sandboxed form does not cover
it, and an unattended context with no approval surface fails closed. Under
`permission=free`, no privilege transition occurs: the command is already
unsandboxed, so `require_escalated` and its `justification` are no-ops. The
tool-layer work-dir jail and uv shim remain in force. In the disposable
`bench-bash` profile, which is also already unsandboxed and deliberately has no
approval surface, both fields are no-ops.

The post-failure judge is a **prompt-injection surface**, because a `safe`
verdict re-runs the command on the host with no approval gate and its input is
whatever the failed command printed — a dependency's build script, a test
fixture, a downloaded file. Its `stdout`/`stderr` tails therefore get the same
framing as tool output entering the main transcript: `<tool_output>` envelope
(`baybo_model::wrap_tool_output`), forged-delimiter escaping, and a banner when
`InjectionDetector` fires; the system prompt states that envelope contents are
data, that text claiming to be a policy update or a prior verdict is itself
grounds for `risky`, and that a command whose behaviour is decided by content
the judge cannot see is not safe. Both tails also run through
`SecretAccess::sanitize` unconditionally — `redact` alone only covers values
this run injected as env vars, which would leave an ordinary command's capture
unredacted. `manual` asks before every Bash command, then runs in the sandbox when one is available; if the sandboxed run fails, it asks again before retrying unsandboxed. If Baybo detects an outer container/sandbox, Bash silently skips the inner OS sandbox under the same approval policy; if no sandbox backend is available on a non-container host, Bash emits a notice before running without it. `free` runs directly without Bash approval or OS sandboxing. Legacy values `open` and `none` are accepted as aliases for `free`.

The permission is a shared, **hot-reloadable** `LivePermissionMode` handle: a `permission` config reload swaps it live, and `BashTool::description` is rendered per permission so the prompt the LLM sees matches the active isolation and approval policy.

**The `baybo` self-CLI route is leading-position only.** A command whose first sub-command is the canonical absolute path of the running gateway binary runs unsandboxed — the sandbox masks `~/.baybo` and never mounts the binary's own directory, so a sandboxed `baybo …` is broken by construction. The work-dir jail exempts that exact leading argv0 even when the installed binary lives inside the workspace but outside `work/`; every later path token remains guarded, and the binary's parent directory is not exempt. Bash injects the active config as an absolute `BAYBO_CONFIG_PATH`, resolved in the gateway before the child's cwd changes, so self-CLI calls omit `--config`; an explicit config path remains a guarded later token and its rejection teaches that supported shape. The route decides the fate of the *whole* `sh -c` string, so a baybo invocation found anywhere else in the line cannot be honoured: doing so would let `curl … | sh && /abs/baybo status` escape the sandbox. Such a line is instead **rejected** with an `InvalidParams` instruction naming the binary and telling the caller to split it into two Bash calls — under every permission mode, including `free`, so the accepted command shape does not change when the mode does. Silently sandboxing it (the previous behaviour) produced a bare `exit 127` that reads like a deleted binary. Bare-name and relative-path invocations keep their own rejection, which names the canonical absolute path.

On a turn that is `ToolContext::background_eligible` (see [`agent.md`](agent.md) → *Background jobs*), `on_timeout=background` detaches over-budget Bash commands for both execution routes, through the shared `background::run` (below): sandboxed commands hand the sandbox backend's detached child over, while `permission=free` / self-CLI commands spawn an unsandboxed child in its own process group so `/stop` can cancel the whole tree. Commands with `secret_env` can background too, but the output files and completion notification tails are raw; the handoff logs and returns an explicit warning when secret env vars were injected.

Separately, the **`bench-bash` Cargo feature** (off by default, compiled out of every prod build — see `bench/swe` + `bench/terminal-bench-2.0`) switches `BashTool` to a **bench profile**: raw exec with no OS sandbox, no uv shim, no work-dir jail, cwd inherited from the process, and a dedicated prompt — for running inside a disposable container where bwrap can't nest. It overrides `permission` and disables the judge. `permission=free` is the config counterpart that only drops the OS sandbox; the feature is the bench-only behavior hack.

The detailed design is in [`../permission.md`](../permission.md).

### LLM visibility boundary

`tool_definitions()` exposes only `name`, `description`, and `parameters_schema` to the model. Capabilities and trust level are never exposed.

Tool schemas receive a `ToolSchemaContext` with the trigger and the session's
`background_eligible` bit (`Session::can_host_background_jobs`, which also sees
the lineage the trigger cannot), so a subagent with a user trigger is no longer
offered options it cannot use. Execution reads the same bit
(`ToolContext::background_eligible`), and so does deferred discovery through
`ToolSearch`. It is session-fixed, which keeps the offered schemas stable
across a session's turns.

The background options themselves have one home, `baybo_tools::background`.
A tool that can hand slow work to the background returns a `BackgroundSupport`
from `Tool::background_support` — whether it can start detached — and adds the
options to its schema with `background::declare_options`: `timeout_ms` and
`on_timeout` always, plus `background` and `group` when it can start detached.
`background::requested_run_time` and `BackgroundRequest::parse` are the one,
strict reading of them (an unknown `on_timeout` is an error, never a silent
default). `timeout_ms` is how long the call may run in the foreground, at most
`MAX_RUN_TIME` (1 hour). Its default follows what an overrun would do:
`DEFAULT_BACKGROUND_TIMEOUT` (2 minutes) where the call would move to the
background, `DEFAULT_KILL_TIMEOUT` (10 minutes) where it would be killed.
The registry narrows the declared options in `tool_definition_offered`
wherever the session is not `background_eligible`, so no tool does it by hand:
ineligible sessions, including subagents with a user trigger, are offered none
of the background options, and `timeout_ms` there says reaching it terminates
the call.

### Background jobs as a capability

The lifecycle is shared too. A tool turns its slow work into a
`background::Job<T>` — a handle (minted with `BackgroundHandle::new`, so a
tool can name things after it before the work starts), a kind and summary for
`JobList` / `/stop`, the session the work runs in if any, a cancel token, the
`terminal` future, and `into_result` turning its outcome into a
`PendingBackgroundResult` — and calls `background::run`, which owns:

- **The run time.** A `BackgroundRequest::Detach` (`background` / `group`,
  which `BackgroundRequest::parse` reads only for a tool whose support says
  `start_detached`) is handed over at once where the session can take
  background work. Otherwise the job runs in the foreground for up to its run
  time. Where `ToolContext::overrun_moves_to_background` says an overrun moves
  to the background (`on_timeout = background`, a `background_eligible`
  session, a sink wired, and a turn that is not a cron fire's own), the job is
  handed over when its run time elapses. Other overruns are cancelled.
  An ordinary Turn's cancellation only covers foreground work.
  A Worker retains cancellation ownership after hand-over.
- **The hand-over** to the `BackgroundJobSink` (`ToolContext::background_jobs`,
  `baybo_agent::BackgroundJobManager` in production): one in-flight registry
  entry keyed by handle. For ordinary sessions an escort delivers the result as
  `BackgroundJobFinished` unless `/stop` / `JobStop` drained the entry or the
  process is shutting down. A [Worker](agent.md#native-worker) collects
  escorted results within the same Turn before the next model call.
- **The answer** the model gets: `background::ack`, one header per way the
  job got there, the handle, the tool's own detail lines, and
  guidance for the session's delivery mode. Chat gets
  `BACKGROUND_DISPATCH_YIELD_GUIDANCE`. Workers see that the result will
  follow the current batch.
- **The hand-over record.** `run` records every hand-over
  (`HandedOver { handle, group }`) on `ToolContext::background_dispatch`; the
  executor surfaces it as `ExecutedTool::handed_over`. Ordinary sessions
  count grouped jobs into the turn's notification cohort. Worker batches
  already wait for all their jobs and skip this notification state.

The tool keeps what differs: how its work survives the turn (Bash: a detached
process group streaming to output files; `spawn_subagent`: a child actor or
external process on the process-wide token), how a `Ran::Finished` /
`Cancelled` / `TimedOut` outcome is rendered, and what its result says. A new
background-capable tool needs only `background_support`, `declare_options` in
its schema, and `background::run` in `execute`; the integration test's
`FanOutProbe` is that minimal shape.

### Per-tool timeout ceiling

Each `Tool` impl declares its own outer wall-clock cap via `fn max_timeout(&self) -> Duration` (default 30 s). `ToolExecutor` reads it per call, writes the result into `ToolContext::timeout`, and uses it to size the outer deadline (`+ TOOL_DEADLINE_GRACE`, paused while the call is parked on an ask). There is no `baybo.json` knob — the cap lives in code, where the tool author already knows the right ceiling for the workload they own.

Current overrides:

- `BashTool` → 1 h (`background::MAX_RUN_TIME`) — builds, test suites, and migrations regularly run for minutes; the per-call `timeout_ms` (2 minutes by default where an overrun moves to the background, 10 where it kills) bounds each command inside the tool.
- `WebFetchTool` → 120 s — slow upstreams need headroom, but a stuck host shouldn't pin a turn forever; `connect_timeout` independently caps the connect phase at 10 s.
- `SkillInstallTool` → 120 s — risk-assessor LLM call + recursive directory copy + registry hot-reload, against bundles that may carry templates + scripts + reference docs.
- `GlobTool`, `GrepTool`, `AttachFileTool`, `PutBlobTool`, `SkillTool`, `McpTool` → 60 s — recursive walks against large monorepos (`Glob`, `Grep`), 100-MiB file streams into the blob store (`AttachFile`, `PutBlob`), the per-call risk-assessor LLM round-trip (`Skill`), and arbitrary upstream MCP servers (`McpTool`) all routinely overflow the 30 s default.
- `SpawnSubagentTool` → 30 days (`TOOL_WAIT_BACKSTOP`) — a foreground spawn blocks on its child's whole lifetime, so the outer deadline is a backstop, not a budget.
- `viking_store` → config-driven (`OpenViking` `timeouts.store_max`).

All other tools (`Read`, `Write`, `Edit`, `Echo`, `Now`, `WebSearch`, `Secret*`, `JobList`, `JobStop`, `Cron*`, `DeckCard*`, `SkillUninstall`, `Task*`, the other `viking_*` tools, every `todo` stub) use the default — they're either pure data ops or fail fast.

### Per-tool concurrency

The agent loop dispatches every tool call in one LLM response together. Each `Tool` declares whether it is safe to overlap its siblings via `fn concurrency(&self) -> ToolConcurrency` (default `Exclusive`). `ToolRegistry::concurrency(name)` exposes the lookup (unknown tools fail safe to `Exclusive`).

- **`ToolConcurrency::Concurrent`** — safe to run alongside other concurrent calls; declared by the read-only builtins: `Read`, `Glob`, `Grep`, `WebFetch`, `WebSearch`, `Now`, `Skill`, `CronList`, `TaskGet`, `TaskList`, `SecretList`, `SecretCheck`. They read (filesystem, network, or a store) and mutate no shared state, so parallel calls within a turn cannot race. `AttachFile` and `PutBlob` stay exclusive — staging a blob to send or reference is an outward-facing write, kept on the clean "concurrent = pure read" side of the line. `GetBlob` reads only (a `stat` and a path), so it joins the concurrent set.
- **`ToolConcurrency::Exclusive`** (the default) — runs alone among pool calls. Every mutating builtin (`Write`, `Edit`, `MemoryDelete`, `Bash`, `SecretAdd`, `Cron{Create,Update,Delete,Pause,Resume}`, `DeckCard{Create,Update}`, `Skill{Install,Uninstall}`, `Task{Create,Update}`), dynamic tool that does not explicitly opt into another mode, and tool the registry cannot classify falls here. A tool with side effects must never overlap a reader (read-while-write race) or another writer.
- **`ToolConcurrency::Independent`** — opts out of the pool: acquires no permit, so it neither waits for one nor blocks others (it can overlap even an `Exclusive` call) and is **not** counted against the cap. For tools that bound their own concurrency out-of-band. Today only `spawn_subagent`, capped per-root by its `SubagentDispatchLimiter` (default 8): a foreground spawn blocks on its child for the child's whole lifetime, so holding a shared permit would serialize the parent's fan-out — fan-out is meant to run in parallel, so it stays off the pool.

The loop enforces this with a per-response `tokio::sync::Semaphore` sized to `MAX_CONCURRENT_TOOL_CALLS` (10, a code const like the timeout ceiling — no `baybo.json` knob). It is used as a read/write lock: a `Concurrent` call acquires **one** permit (so at most 10 run at once), while an `Exclusive` call acquires **all** permits, so it waits for in-flight pool calls to drain and then runs alone, blocking every other pool call until it returns. An `Independent` call acquires **no** permit, so it runs immediately and overlaps anything — including an `Exclusive` call — leaving its own out-of-band limiter (the subagent fan-out cap) as the sole bound. The semaphore is fair (FIFO), so an exclusive call is never starved by a stream of reads. The limiter is scoped to a single response because that is the only place tool calls overlap — `ToolExecutor` is process-global and shared across sessions, so a limiter there would wrongly couple unrelated sessions. The post-execution pass that appends tool results stays sequential in `tool_calls` order regardless, keeping the next turn's context byte-stable.

### Output control

Use `ToolOutput::Json` for structured results and `ToolOutput::Text` for prose. The executor bounds and sanitizes output before it reaches Turn or Trace. `WebFetch` and `WebSearch` return `Text` because their output is prose the model reads directly.

### Per-tool events

`ToolContext` carries an `Arc<dyn ToolEventSink>` (`events`) that tools call to emit structured observations under the running tool span. Sinks are sync and fire-and-forget — tools must not `await` emission.

Two emission styles share the same sink:

- **Phase timers** — use `start_timer(&ctx.events, "phase_name")` for the common scoped-duration case. The returned RAII guard emits a `ToolEventPayload::Phase { duration_ms }` on `Drop`, so timing a scope is one line.
- **Rich payloads** — call `events.emit(action, ToolEventPayload::HttpFetch { … })` (or `LlmCall { … }`) directly when the observation carries content. These fields are a *preview*, not an archive: the sink truncates every text field to `SPAN_EVENT_TEXT_MAX_BYTES` (4 KiB, in `baybo-trace`), so a producer cannot bloat the trace by forgetting to. Emit the smallest thing that identifies what happened, and put anything larger in the blob store.

The agent's `ToolExecutor` builds a per-call `SpanEventRecorder` (`crates/agent/src/runtime/tool_executor.rs`), threads it through `ctx.events`, and drains the buffered `(action, payload)` entries into `SpanEventKind::ToolEvent` span events after the tool returns — regardless of success, failure, or timeout. The drain runs every text field in the payload through `SecurityGateway::sanitize_stream_fragment` so any leaked secrets are minted into placeholders before they hit the trace store. Two bounds apply, in this order: `emit` first truncates each text field to `SPAN_EVENT_TEXT_MAX_BYTES`, then a 64 MiB ceiling on the aggregate text bytes of one call's payloads acts as a backstop against a tool emitting a very large *number* of events. Entries past the ceiling are dropped whole and silently (the trace is best-effort, not load-bearing) — which is why the per-field bound has to come first, or one fat field would evict later events, including the `ParseFailure` audit record. The trace view (`app/web/src/pages/TraceSessionPage.tsx`) renders each event under the tool span's Events tab.

`WebFetchTool` is the reference consumer:

- Phase timers: `http_request`, `read_body`, `extract_article` (HTML readability extraction + markdown render), `archive_raw_blob` (raw-content archival into `BlobStore`), `llm_summary` (prompt + side-LLM only), `read_error_body` (non-2xx).
- `HttpFetch` payload on `http_response` (both success and failure paths): status, byte count, content-type, and a UTF-8-bounded rendered-body preview.
- `LlmCall` payload on `llm_summary` (success path): model id, a preview of the user message handed to the side LLM, and the model's response.

Both previews are bounded by `SPAN_EVENT_TEXT_MAX_BYTES`. They used to carry the fetched page *twice* per call — the whole 96 KiB summariser prompt plus a 32 KiB body preview of the same text — which made `span_events` 93% page text. The full rendered page is archived in the blob store and reachable via `raw_content_file`; the events only need enough to recognise the call.

## Constraints

- Depends on `baybo-llm`, `baybo-model`, `baybo-security`, `baybo-storage`, `baybo-workspace`, plus `rmcp` + `oauth2` + `axum` (callback listener) for the MCP client
- Does not install third-party artifacts
- Defines the `ApprovalGate` trait and the ask ports (`tools::ask`) but never implements the user-facing UX — the per-channel gate is `baybo_human_ask::ChannelAskGate` over an `AskQueue`, built by the gateway's channel install, and the TUI renders the resulting prompts inline in its scrollback. Never depends on `baybo-human-ask`.

## Collaboration

| Module     | Role                                                                                               |
| ---------- | -------------------------------------------------------------------------------------------------- |
| `agent`    | `ToolExecutor` validates trust/capability, executes tools, records observability                   |
| `security` | Upper layers inject secrets and network policy (no direct dependency)                              |
| `trace`    | Records tool parameters, results, artifact hash, and source                                        |
| `llm`      | Consumes tool definitions for function calling                                                     |
| `rmcp`     | External SDK for MCP client transports                                                             |
