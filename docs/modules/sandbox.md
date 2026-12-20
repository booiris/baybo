# sandbox - OS-Level Tool Isolation

## Overview

The `sandbox` crate (`baybo-sandbox`) provides per-invocation OS-native
isolation for shell commands. The [Bash policy](../permission.md#execution-model)
selects the sandbox route when available. Native backends use `bwrap` on
Linux and `sandbox-exec` on macOS. Docker is a fallback. A capability
declaration alone does not guarantee isolation. [Recurring checks](cron.md#execution-and-authority)
execute separately on the gateway host, including operator previews.

What the crate provides:

- A `SandboxRunner` trait and a `current_platform_runner()` factory that
  returns the right backend for the current `target_os`.
- A `SandboxSpec` describing the program, workspace root, readable
  paths, extra `writable_paths`, network policy, environment policy,
  stdin source, timeout, `resource_limits` (memory + pids caps), and
  the `FilesystemPolicy` selecting between strict workspace-only writes
  and the permissive "workspace+$HOME RW + denylist" model used by `BashTool`.
- `cfg`-free `args.rs` that renders the bwrap argv and the SBPL profile,
  so spec → invocation is unit-testable on any developer host.
- An `baybo_sandbox::probe()` entry point (returning
  `bootstrap::SandboxAvailability`) for backend diagnostics; the gateway's
  boot path itself uses `current_platform_runner()` (see "Bootstrap probe at
  startup"). The `bootstrap` module exports the `SandboxAvailability` struct
  that `probe()` returns; the function itself sits at the crate root.

Every backend receives the runtime's `baybo-process::ProcessManager`; bwrap,
sandbox-exec, and the local Docker CLI are therefore owned as process groups and
participate in graceful shutdown, forced shutdown, and crash recovery. Docker's
daemon-side container cleanup remains an additional backend responsibility.

What gets wrapped:

- Tools whose manifest declares `baybo_tools::ToolCapability::ExecCommand`.
  The `ToolExecutor` builds a `SandboxAdapter` per call and injects it into
  `ToolContext.sandbox`; the tool then routes its child through
  `ExecSandbox::spawn_command(program, args, SpawnOpts { cwd, stdin, extra_env, timeout })`.
  `extra_env` injects per-call `KEY=value` pairs (e.g. secrets resolved for a Bash
  `secret_env`) that the adapter maps to `EnvPolicy::BaselineWithExtra` — emitted via
  bwrap `--setenv` / macOS `env` args, never through the command string. In-process
  Rust tools (Read, Write, Edit, Glob, Grep, Now) are unchanged — their syscalls
  happen inside the gateway and there is nothing for the sandbox to enforce.

If startup detects that Baybo is already running inside a common outer
container/sandbox (Docker, Kubernetes, Podman/containerd, etc.), the gateway
runs with `sandbox_runner = None` and Bash silently skips the inner OS sandbox
while keeping the configured `permission` approval policy. If no sandbox
backend is available on a non-container host, Bash emits a warning notice before
it runs without the inner OS sandbox. Other tools continue to function. The
outer-container detection is best-effort only; it is an optimization to avoid
unsupported nested sandboxing, not a security proof.

## Design Decisions

### Backend per platform, with a Docker fallback

`#[cfg(target_os = "linux")]` selects `BwrapRunner`; `#[cfg(target_os =
"macos")]` selects `SandboxExecRunner`. Both are gated behind matching
Cargo features (`linux`, `macos`), mirroring the gateway's installer
pattern. Baybo is Unix-only and Windows is out of scope.

`current_platform_runner()` tries the native backend first; if its
binary is missing on `$PATH`, it falls back to `DockerRunner` (gated
on the `docker` feature, also default-on). All three features ship in
the default set so the same build works whether the operator has
`bwrap`, only `docker`, or — on a fresh macOS — only the OS-bundled
`sandbox-exec`. If none are available the factory returns
`SandboxError::NoBackendAvailable`; the gateway logs the downgrade reason and
Bash warns before running without the inner OS sandbox.

The three backends have nothing meaningful in common at the syscall
level — bwrap namespaces vs. SBPL rules vs. dockerd-managed cgroups —
so the trait surface is small: `run(spec) ->
Result<SandboxOutput, SandboxError>`, `spawn_detached(spec) -> Box<dyn
DetachedChild>` (backs the Bash timeout → background path; the caller owns
wait/timeout/kill, and the Docker impl must
`docker rm -f` the container on kill), `warm()`, `default_resource_limits()`, and `backend()` for
diagnostics. There is no shared "policy" type beyond `SandboxSpec` itself.

`DetachedChild` mirrors `baybo_tools::RunningChild` — it is declared in
`baybo-sandbox` so the crate stays free of an `baybo-tools` dependency, and
`SandboxAdapter::spawn_command_detached` (`baybo-agent`) bridges the two.
All three backends override `spawn_detached`; the default impl returns
`SandboxError::InvalidSpec`, on which the tool falls back to the blocking
`run` (kill-on-timeout). (Deck card services do **not** use this crate —
they run on the host, unsandboxed; see [`deck.md`](deck.md).)

#### Docker fallback specifics

- **Lifecycle**: `discover()` (sync) verifies the docker CLI is on
  `$PATH` and that `docker info` returns successfully — i.e. the
  daemon socket is reachable and accessible to the gateway user. A
  binary without a reachable daemon returns
  `SandboxError::BackendUnreachable` and the factory keeps falling
  through (or reports `NoBackendAvailable`).
- **`warm()` at startup**: the Docker backend overrides the default
  no-op `SandboxRunner::warm()`. It calls `docker image inspect` for
  the configured image; if absent, runs `docker pull` once; then
  resolves the image to its digest reference (`debian@sha256:…`) and
  stores it in a `OnceLock`. Every subsequent `docker run` uses that
  digest, with `--pull=never`, so the trust boundary is fixed for
  the gateway's lifetime — even if the floating tag is rotated
  upstream mid-session.
- **Default image**: `debian:stable-slim`. Hardcoded for v1; a
  `[sandbox]` config section will let operators override it.
- **Workspace bind**: `-v <workspace>:<workspace>` with the same path
  inside and outside the container so absolute paths line up for the
  `cwd` validation in `SandboxAdapter` and for any path the tool
  emits.
- **Symlinked cwd spelling**: when a caller supplies an explicit `cwd`
  whose canonical target is inside `SandboxSpec.workspace_root`, the
  backend also exposes that requested spelling inside the sandbox
  (`source = cwd.canonicalize()`, `destination = cwd`). The crate-public
  `workspace_symlink_mount_for` helper computes this `WorkspaceSymlinkMount`
  (both re-exported from the crate root); each backend consumes it. This
  is a convenience mount only; the security decision stays anchored on the
  canonical workspace root. The sandbox does not parse arbitrary shell
  command strings to discover path spellings.
- **Network**: `--network none` for `NetworkPolicy::None`, `--network
  bridge` for `All`. We avoid `--network host` because Docker Desktop
  on macOS does not expose host networking — `bridge` works
  identically on Linux and macOS.
- **User**: `--user <host-uid>:<host-gid>` so files the child writes
  back into the workspace bind are owned by the launching user, not
  root.
- **Capabilities**: `--cap-drop=ALL`. The container kernel surface is
  whatever the docker daemon chooses to expose, which is narrower
  than a bwrap-namespaced child but not zero.
- **Resource caps**: `--memory <bytes> --pids-limit <count>` are
  emitted whenever `SandboxSpec.resource_limits` carries those
  bounds (default 512 MiB / 256 pids). Setting either to `None` —
  via `ResourceLimits::unlimited()` — drops the corresponding flag,
  in which case the container inherits the daemon's defaults.
- **Container lifecycle**: every `docker run` is started with a
  unique `--name baybo-sandbox-<pid>-<nanos>-<seq>`. On timeout or
  io-error the runner issues `docker rm -f <name>` before returning,
  because `kill_on_drop` only reaps the local docker CLI client and
  the daemon-managed container would otherwise keep running with
  the workspace bind still mounted. There is a regression test in
  `tests/docker_smoke.rs::timeout_force_removes_container` that
  proves a timed-out workload cannot continue writing into the
  workspace.
- **Daemon-side launch failures** (exit 125 with stderr) are
  surfaced as `SandboxError::BackendFailure` so the agent doesn't
  mis-attribute them to the user command.

### Resource caps (memory + pids)

`SandboxSpec.resource_limits` carries `memory_max_bytes` and
`pids_max`, both `Option<u64>`. The library default is
`ResourceLimits::unlimited()` — most permissive — so a `SandboxSpec`
constructed with `..Default::default()` works on every backend.
`ResourceLimits::safe_defaults()` (512 MiB / 256 processes) is the
conservative recommendation; backends that can enforce it use it as
their `default_resource_limits`.

Per-runner enforcement (queryable through
`SandboxRunner::default_resource_limits`):

- **Docker**: direct mapping to `--memory <bytes>` / `--pids-limit
  <count>`. Always enforceable, so the runner's default is
  `safe_defaults()`.
- **bwrap with `systemd-run --user`** (probed once at `discover()`
  via `systemd-run --user --scope -- /bin/true`): caps go through
  cgroup v2 by wrapping the bwrap call in `systemd-run --user
  --scope --collect --property=MemoryMax=… --property=TasksMax=…`.
  Default is `safe_defaults()`.
- **bwrap without `systemd-run`** (daemonised hosts, containers
  without user systemd): cgroup caps are unreachable, so the
  runner's default is `unlimited()`. If a caller explicitly passes
  non-`unlimited()` limits, `BwrapRunner::run` returns
  `SandboxError::Unenforceable` rather than silently downgrading.
  Operators who need caps in daemonised setups should run baybo
  under a systemd user unit or use the Docker fallback.
- **macOS (sandbox-exec)**: SBPL has no cgroup equivalent. Default
  is `unlimited()`. Non-`unlimited()` specs return
  `SandboxError::Unenforceable`. Operators who need a hard memory
  ceiling on macOS should layer a separate launchd
  `MemoryHighWaterMark` outside baybo.

`SandboxAdapter::new` reads `runner.default_resource_limits()` so the
agent's per-call default is automatically tuned to whatever the
chosen backend can enforce. Callers can still tighten or relax via
`with_resource_limits(...)`; the runner validates and either
enforces or fails-closed.

The fail-closed posture is the headline change in the v1.1 hardening
pass: prior to it, both Linux without `systemd-run` and macOS
silently dropped the request, so `OK(...)` did not actually mean the
caps were applied. Any caller asking for caps now either gets them
or gets a clear error telling them which backend can deliver.

### Capability-driven wrapping

The `ToolExecutor` decides whether a tool needs the sandbox by checking
its manifest:

- `ToolCapability::ExecCommand` ⇒ wrap. The adapter is built with
  `FilesystemPolicy::Permissive` (see "Filesystem policy" below) and
  `NetworkPolicy::All`. Today only `BashTool` declares `ExecCommand`;
  shells almost always need git/cargo/npm reachable, so the policy is
  baked in rather than gated on a separate capability.
- Tools without `ExecCommand` get no sandbox (their syscalls happen
  in-process inside the gateway and there is nothing for the runner
  to enforce).

`FilesystemPolicy::Workspace` (the historical "deny by default" model
described below) currently has no production consumer — Bash is the
only `ExecCommand` tool today and it always opts into `Permissive`.
The variant remains on `SandboxSpec` for future tools that want a
per-call deny-by-default scope (e.g. an LLM-driven script runner).

`Http` is broad-allow when `SandboxSpec.allowed_hosts` is empty: the
tool gets `--share-net` (Linux) / `--network bridge` (Docker) /
`(allow network*)` (macOS) and can talk to anything the host can
reach. When `allowed_hosts` is non-empty the runners diverge sharply:

- **macOS**: the SBPL profile flips to `(deny network*)` followed by
  one `(allow network-outbound (remote tcp "host:port"))` line per
  entry, plus DNS over UDP and TCP port 53 so hostname rules can
  resolve. Bare hostnames default to `host:*` (any port). The kernel
  sandbox enforces this for **all TCP traffic** — there is no in-tree
  way to bypass it short of the agent breaking out of the sandbox
  entirely.
- **Linux (bwrap)**: `allowed_hosts` is currently **advisory**. The
  runner emits a `tracing::warn!` so operators see the field is
  ignored, then runs with the regular `--share-net` (full host
  network) for `NetworkPolicy::All`. The earlier in-process CONNECT
  proxy was removed in the v1.1 hardening pass — its bypass surface
  (raw TCP, plain HTTP, anything that ignored `HTTPS_PROXY`) made
  the "best-effort" gate dishonest. The proper kernel-level
  replacement (pre-provisioned netns + iptables egress filter) is
  scoped in `docs/todo/sandbox-os-isolation.md` Path A but deferred.
  Until that lands, callers who depend on host scoping should use
  the macOS backend.
- **Docker**: same as bwrap — `allowed_hosts` is **advisory**. The
  runner emits a `tracing::warn!` and runs with the regular bridge
  network. Docker has no in-tree per-host enforcement either; the
  proper fix (a routable filter that the container can't bypass)
  lives in `docs/todo/sandbox-os-isolation.md` next to the bwrap
  netns work and is deferred to the same future round.

`SandboxSpec.allowed_hosts` is still in the public API and wired to
`SandboxAdapter::with_allowed_hosts(...)` so:

- macOS callers can populate it and get real enforcement.
- Linux/Docker callers immediately surface the limitation rather
  than learning later that the boundary was advisory.
- A future pre-provisioned netns + iptables enforcer (or another
  kernel-level Linux alternative) can plug into the same field without
  an API change.

### Filesystem policy: `Workspace` vs. `Permissive`

`SandboxSpec.filesystem_policy` selects between two models. Callers
that don't set it inherit `FilesystemPolicy::Workspace` (backward
compatible default).

**`Workspace`** — the historical strict model (no current production
consumer; retained for future per-call deny-by-default tools).
Only `/usr`, `/bin`, `/sbin`, `/lib`, `/lib64`, `/etc`, and
`/run/systemd/resolve` are RO-bound (via `--ro-bind-try` so missing
entries don't fail the call). `workspace_root` is the only RW host
path. Anything outside is invisible; the bwrap tmpfs `/tmp` is the
only other writable surface. macOS SBPL mirrors this: deny default,
allow read on a curated FHS-mac equivalent + workspace, allow write
only on workspace + writable_paths.

**`Permissive { extra_root, denied_paths }`** — the model used for
`BashTool`. The agent's RW surface is exactly `workspace_root +
extra_root` (the agent layer defaults `extra_root` to `$HOME`).
`extra_root` is mounted with `--bind-try` so a missing `$HOME` (e.g.
on minimal containers) downgrades silently instead of failing the
call. FHS roots (`/usr`, `/bin`, `/sbin`, `/lib`, `/lib64`, `/etc`,
`/run/systemd/resolve`) stay RO-bound so installed binaries and
resolv.conf still work. Anything outside that union is *not* visible
inside the sandbox — there is **no full host-root bind**. `--proc` and
`--dev` overlay a fresh PID namespace and a minimal devtmpfs (no host
raw devices like `/dev/sda`); `/tmp` is the host's real `/tmp`, bound
RW (`--bind /tmp /tmp`) — see "Tempdir routing" below. Each entry in
`denied_paths` is then masked with an empty
per-call `tmpfs`, so credential vaults that physically sit inside
`extra_root` look empty inside the sandbox regardless of what was on
the host. The OS user's own permission bits stay in effect on top.
macOS SBPL emits a read-allow block over the FHS-mac equivalent +
`workspace_root` + `extra_root`, a write-allow block over
`workspace_root` + `extra_root`, then `(deny file-read*/file-write*
(subpath …))` per denied path; SBPL's last-match-wins evaluation
produces the same observable shape as the bwrap policy.

`SandboxAdapter::with_permissive_filesystem(extra_root, denied_paths)`
is the agent-side opt-in. It also relaxes the "cwd must be inside
workspace_root" check, since the writable surface is now wider than
`workspace_root`. Non-existent denied paths are filtered at adapter
build time so bwrap never sees a `--tmpfs <missing>` line.

`spec::path_visibility(policy, workspace_root, readable_paths, path)`
answers "is this host path reachable from inside?" for callers that need
to tell an unmounted path apart from a missing file — the two are
indistinguishable in the `ENOENT` a failed `execve` prints, and Bash uses
the answer to annotate `exit 127` (see [`../permission.md`](../permission.md)).
It is **three-valued**, and `None` means *cannot answer*, never "no": the
Linux and macOS read-only root lists differ, so a path under a root only
one backend exposes stays undecided rather than being wrongly reported
invisible. `LINUX_RO_SYSTEM_ROOTS` / `MACOS_RO_SYSTEM_ROOTS` in `spec.rs`
are the single source of truth, consumed by both the argv builders and
this function. The check follows bwrap's last-wins mount order, so
`workspace_root` and `readable_paths` are decided before `denied_paths`
— a work dir nested inside a masked state dir is visible, exactly as the
mount order makes it.

`SandboxAdapter::with_readable_paths(paths)` adds **read-only** re-binds
on top of that policy (filtered to existing paths at build time). The
agent layer passes the calling agent's own skill directory,
`<persona>/skills` (including the `personas/project/` layout), because the denylist masks all of
`~/.baybo` and installed skill scripts must still be executable in
place. It is re-bound RO *after* the masking tmpfs — the same last-wins
ordering that re-establishes the `work/` dir, except RO. The bind is not
optional: `SkillInstall` writes there, so without it an agent could
install a skill it could not then run. On bwrap that's
`--ro-bind-try <dir> <dir>` emitted after the `--tmpfs` masks; on macOS SBPL it's an `(allow file-read* (subpath …))`
emitted after the `(deny …)` block (no `file-write*` re-allow, so writes
still `EPERM`); Docker already binds `readable_paths` as `-v …:ro`. The
companion guard in `BashTool` (`require_command_paths_within_work_dir`)
mirrors this, and takes the same root per call: a command-argument path
under the caller's own skill directory is allowed even though it sits
outside `work/`, while `cwd` stays pinned to `work/`. Another agent's
directory is neither bound nor exempted.

Default Bash denylist (built by
`baybo_sandbox::default_sensitive_denylist`):

- `~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.gpg` — credentials and keys
- `~/.config/gh`, `~/.config/gcloud` — cloud CLI tokens
- `~/.docker`, `~/.kube` — registry / cluster auth
- **Every baybo state root** — Baybo's own state, secrets, identity files.
  The whole tree is masked, then the caller's own skill
  directory alone is re-exposed read-only via `with_readable_paths`
  (above) so skill scripts run in place; `config/`, `state/`, `.key/`,
  and the rest of `personas/` — every agent's identity and memory files,
  including those of the agent whose skills are bound — stay hidden. Note
  the RO re-bind creates its intermediate directories, so a `personas/`
  node now exists inside the sandbox; its contents remain masked.

  **Two roots, not one**, because they diverge: `default_sensitive_denylist`
  takes a `state_roots` slice, and `ToolExecutor::permissive_scope` fills it
  with the **live** workspace (`config.workspace.path`, i.e.
  `WorkspacePaths::root()` — the tree this process actually keeps
  `state/storage.db`, `.key/`, `config/` and `personas/` in) *and*
  `$BAYBO_HOME` / `~/.baybo`, where a default install keeps its own. Deriving
  the mask from the env-var location alone was a live hole whenever an
  operator pointed the workspace elsewhere under `$HOME`: the RW `$HOME` bind
  then handed every ordinary sandboxed command baybo's key material and
  provider credentials, read *and* write, with no escape, no judge and no
  approval. `crates/sandbox/tests/bwrap_smoke.rs` pins the mask against a real
  bwrap, with the un-masked spelling as the control.

Trade-offs:

- `Permissive`'s blast radius is "everything under `workspace_root +
  $HOME` the OS user can write to, minus the masked credential
  vaults". `/etc/sudoers`, `/var/log`, `/srv`, `/data` (when not the
  workspace), … stay invisible. Pair with the per-command approval
  gate (which already fires on `rm`/destructive `git`) and the
  `baybo_security` content filters for defence in depth.
- On non-FHS distros (NixOS, GoboLinux) the FHS-RO bind list still
  leaves `/nix/store` uncovered; if the agent needs binaries from
  there, prefer launching baybo with the workspace inside `$HOME` so
  the home bind covers it, or extend `BWRAP_RO_ROOTS`.
- Docker ignores the permissive *denylist / extra_root* policy and
  binds only `workspace_root` (plus `readable_paths` RO, so the skill
  directory still works) — reaching `$HOME` from inside a container would need an
  explicit bind that defeats the container model.

### Sandbox FS root vs. Baybo state directory

These are **distinct scopes**, on purpose — though not disjoint paths:
the sandbox FS root is a subdirectory of the Baybo state root.

- the workspace root is `config.workspace.path`
  (defaults to `~/.baybo`). It's where Baybo keeps its sqlite storage,
  identity files, lock file, and skill bundles. The agent reads from
  here in-process, not via subprocesses.
- The sandbox FS root passed to `ToolExecutor::new` is the workspace
  **work dir** — `<workspace>/work/` (`WorkspacePaths::work_dir()`),
  created by `baybo_workspace::ensure_layout`. The gateway
  canonicalizes it at startup (`crates/baybo/src/runtime.rs`); if
  canonicalization fails it uses the literal path and logs a warning.
- `SandboxAdapter` rejects any `cwd` that isn't a subpath of the
  sandbox FS root (after canonicalization on both sides, so macOS's
  `/tmp` → `/private/tmp` symlink doesn't trip false escape errors).

### Tempdir routing

`$TMPDIR` / `$TMP` / `$TEMP` are always set to the in-sandbox `/tmp`,
but what `/tmp` actually points at depends on the filesystem policy:

- **`Workspace`** (no current production consumer): `/tmp` is a fresh
  per-call scratch — `--tmpfs /tmp` on bwrap, `tempdir_in(workspace_root)`
  on macOS with `TMPDIR` pointed at it. The macOS scratch dir is removed
  when the call returns (best-effort — `kill -9` of the gateway
  leaves it behind, recognizable by the `.baybo-sandbox-` prefix). The
  SBPL profile still denies writes to host `/tmp` / `/private/tmp`,
  so a script that ignores `$TMPDIR` and hardcodes `/tmp` gets `EPERM`
  from the kernel on macOS; on Linux it writes into the per-call tmpfs
  which is disposed on exit. Either way, nothing leaks out of the call.

- **`Permissive`** (used by `BashTool`): `/tmp` is the host's real
  `/tmp` — bwrap binds it with `--bind /tmp /tmp`; sandbox-exec adds
  `/private/tmp` to the SBPL file-write\* allow block and points
  `TMPDIR=/tmp` directly. Files written under `/tmp` persist across
  Bash calls because the host directory itself is the persistence
  mechanism — usually a kernel tmpfs cleared on reboot. There is **no
  per-session isolation**: every Bash call across every session sees
  the same `/tmp` as the host user and any other host process.
  Credential-vault denylist entries (`~/.ssh`, `~/.aws`, …) still
  mask in their original locations; `/tmp` is not on that list.

This is a deliberate trade-off — session-scoped persistence with
per-call namespacing was rejected because the bookkeeping (mkdir,
chmod, sanitization, cleanup policy that aligns with "session data is
core data") outweighed the isolation gain. Bash is already a shared,
shell-level escape hatch; treating its `/tmp` as host-shared matches
how a developer using `/tmp` from their own terminal already expects
it to behave.

Docker is unaffected: the Docker runner does not bind host `/tmp`
into the container — the image's default `/tmp` layer applies and is
disposed when the `--rm` container exits.

### DNS resolution under `--share-net`

When network is allowed, the sandbox needs to resolve hostnames. Binding
`/etc` RO gives the child `nsswitch.conf` and `resolv.conf`;
`/run/systemd/resolve` is bound for systems using systemd-resolved's stub
resolver. Bind-mounting `/etc/resolv.conf` directly is avoided because
some setups make it a dangling symlink.

### Bootstrap probe at startup, not per-call

`crates/baybo/src/sandbox_boot.rs` calls
`baybo_sandbox::current_platform_runner()` once during gateway boot. The result
is stored on `ToolExecutor`; per-call cost is just an `Arc::clone`. A
best-effort outer-container detection becomes one warning log plus
`sandbox_runner: None` and no user notice. A missing backend on a non-container
host also sets `sandbox_runner: None`, but includes a `sandbox_bypass_reason`;
Bash reads that reason from `ToolContext`, emits a notice, and runs without the
inner OS sandbox under the configured approval policy. This keeps the rest of
the gateway running normally.

### Runner injected via `ToolContext`, not interposed by the executor

The `ExecSandbox` trait lives in `baybo-tools`. `baybo-agent` defines a
`SandboxAdapter` that implements `ExecSandbox` and wraps a
`Arc<dyn baybo_sandbox::SandboxRunner>`. The executor builds one adapter per
call (when needed) and attaches it to `ToolContext.sandbox`. The tool then
opts in by calling `ctx.sandbox.spawn_command(...)`.

This keeps the `Tool` trait shape unchanged and avoids `baybo-tools`
depending on `baybo-sandbox`. Future ExecCommand-capable tools get the
runner for free without further executor changes.

### `cfg`-free argv/profile rendering

`args::build_bwrap_argv` and `args::render_sbpl_profile` are pure
functions over `SandboxSpec`. They have no `cfg(target_os)` gating, so
their unit tests run on any host — covering the parts most likely to
break (argument ordering, network gate selection, SBPL escaping). The
backend-specific glue (`bwrap.rs`, `sandbox_exec.rs`) is `cfg`-gated and
exercised by the smoke tests in `tests/`, which skip cleanly when the
backend binary is absent.

## Constraints

- Linux + macOS only. On an unsupported target both
  `current_platform_runner()` and `probe()` return
  `SandboxError::NoBackendAvailable`.
- Per-host network allowlist enforces only on macOS (SBPL, all TCP).
  bwrap and Docker both accept the field as advisory (warn + ignore).
  The proper kernel-level Linux/Docker enforcer is deferred — see
  `docs/todo/sandbox-os-isolation.md`.
- Resource caps enforce on Docker (always) and bwrap (when
  `systemd-run --user` is usable). Non-`unlimited()` caps on
  sandbox-exec or bwrap-without-`systemd-run` return
  `SandboxError::Unenforceable`; `SandboxAdapter` defers to the
  runner's `default_resource_limits()` so default-policy callers
  pick limits the backend can actually deliver.
- Bash falls back to unsandboxed execution with a notice when the runner is
  absent; future ExecCommand tools must make their own downgrade/refusal
  semantics explicit.
- MCP stdio servers (`baybo-tools::mcp::McpReconciler`) currently spawn
  outside the sandbox. Wrapping them is on the deferred list.

## Collaboration

| Module       | Role                                                                                          |
|--------------|-----------------------------------------------------------------------------------------------|
| `tools`      | Defines `ExecSandbox` trait + `SandboxedOutput` and adds `sandbox` / `workspace_root` to `ToolContext`. `BashTool` opts in to routing.   |
| `agent`      | Builds `SandboxAdapter` per call; passes the runner and any sandbox-bypass reason into `ToolExecutor::new`. |
| `security`   | Hosts the decision-layer primitives (the SSRF floor `is_blocked_ip` consumed by WebFetch's `validate_url_with` in `baybo-tools` and by deck's host-mediated `ctx.fetch`, leak detection, secret vault). The sandbox is the enforcement layer that makes those decisions real for ExecCommand tools. |
| `deck`       | Does **not** use this crate. Resident card services and card `ctx.exec` run directly on the host (unsandboxed — trusted-author model); `deck` only shares `baybo-security`'s SSRF floor for its host-mediated `ctx.fetch`. See [`deck.md`](deck.md). |
| `bootstrap`  | `crates/baybo/src/sandbox_boot.rs` calls `current_platform_runner()` at startup; `runtime.rs` threads the result into `ToolExecutor`.                 |

## Deferred (post-v1)

Tracked in [`docs/todo/sandbox-os-isolation.md`](../todo/sandbox-os-isolation.md):

- **Per-host network allowlist on Linux** (bwrap and Docker). The
  macOS SBPL path shipped. Linux currently warns and ignores the field
  (advisory); the future enforcement layer is a pre-provisioned netns +
  iptables egress filter on bwrap (Path A in
  `docs/todo/sandbox-os-isolation.md` — privileged setup once at install
  time, zero-privilege at runtime), and the same Path-A pattern adapted
  for Docker (a pre-created network with filtered egress via `docker
  network create` + a `DOCKER-USER` iptables rule). Until that lands,
  callers wanting host scopes use macOS or run with empty
  `allowed_hosts`.
- MCP stdio sandboxing.
- `[sandbox]` config section for timeouts, memory caps, extra
  readable paths, and an explicit override for the sandbox FS root.
- Configurable Docker image (currently hardcoded to
  `debian:stable-slim`) with a digest-pinned default in source so the
  trust boundary is reproducible across fresh hosts.
