# process - Unified Subprocess Ownership

## Overview

`baybo-process` is the only crate allowed to call `Command::spawn` for runtime
subprocesses. It turns every Tokio child into an owned process group and returns
a `ManagedChild` guard with an explicit lifecycle. `ProcessManager` owns
registration, graceful process-wide shutdown, forced shutdown, and crash
recovery. There is no parallel `std::process::Child` ownership path; probes are
async so every live runtime child has the same guard and cancellation behavior.

The runtime creates one manager at boot and injects it into Bash/rg, MCP stdio
servers, sandbox backends, Deck, channel sidecars, and external CLI agents.
One-shot setup and CLI flows use a transient manager but still receive the same
process-group and drop guarantees.

## Lifecycle contract

Every spawn creates a new Unix process group, injects a unique
`BAYBO_PROCESS_TOKEN`, registers the group before returning, and writes a
best-effort ledger row under `<workspace>/state/processes/` for the long-running
runtime manager. The manager creates that directory once at construction;
individual spawns only create their small row, and terminal paths unlink it.
If the directory cannot be initialized, startup continues with in-memory
tracking and logs that crash recovery is disabled for that runtime.

An owner must call `wait`, `wait_with_output`, or `shutdown`. Each terminal path
reaps the leader and kills any unclaimed descendants before unregistering the
group. Dropping the child guard is the non-async backstop: it kills the whole
group and removes its ledger record. Runtime shutdown uses one deadline across
MCP protocol cleanup and `ProcessManager::shutdown_all`; a stuck reconciler is
aborted at that deadline so it cannot prevent the process sweep. The manager
sends `SIGTERM`, waits for the remaining grace period, then sends `SIGKILL`; the
force-exit watchdog calls `kill_all_now` before `process::exit`.

If Baybo dies without running destructors (SIGKILL, OOM, abort), ledger records
survive. The next manager validates the unique token against a live member's
environment before killing the recorded group, which prevents a recycled pgid
from targeting an unrelated process. Recovery uses `/proc` on Linux and
`proc_listpids` + `KERN_PROCARGS2` on macOS.

Startup retains the identities of groups it signalled and leaves their
records for the next sweep. `prior_processes_exited` rechecks those identities
off the async executor. It excludes children started during the current
boot. Both probes distinguish a verified absence from an incomplete
process list or an unreadable group member. A positive token match permits
signalling. An inconclusive probe retains the ledger entry and blocks
dispatch. A zombie has already exited even if its parent has yet to reap it.
A missing ledger, unreadable record or surviving token prevents
[owner Work](bootstrap.md#owner-work) from starting. This check covers
recorded groups only. Per-Turn Jobs and children also need local exit checks.

During a live Worker tool call, `ProcessScope` records the managed process
groups created inside that call. Owned background tasks inherit the same
scope at spawn. Once all producers finish, `exited` checks the remaining
groups through the signal-to-exit interval. The root Turn retains its
reservation until the groups disappear. Long-lived MCP servers and processes
belonging to other Work items stay outside that scope.

## Ownership boundary

`ProcessManager` owns OS process lifetime, not business restart policy or
protocol cleanup. MCP still closes JSON-RPC, the Deck supervisor still applies
backoff/quarantine, the sidecar supervisor still restarts crashed bundles, and
Docker still removes daemon-side containers. Docker drop guards enqueue removal
onto a sandbox-owned cleanup supervisor because `Drop` cannot await; runtime
shutdown drains that supervisor before the process sweep. Every command it runs
still uses `ManagedChild`, so abandoning a task or future cannot abandon its
process tree.

`scripts/check-managed-process-spawns.sh` is a CI guard: raw `.spawn()` and
`kill_on_drop` calls outside this crate fail the build. Fully-awaited leaf
commands that use `output()`/`status()` remain local to leaf crates such as
`baybo-workspace`; they do not expose a live child and cannot lose its handle.

## Constraints

- Unix only: every child is its own process-group leader.
- Never identify ownership by pid/pgid alone; crash recovery must validate the
  injected token.
- Never return the inner Tokio/std child or expose a way to disarm the guard.
- Required managers are constructor dependencies; production code must not
  create per-call managers for long-lived runtime children.
- Ledger writes are best-effort and contain only pgid, a diagnostic label, and
  the random ownership token—never argv, environment values, or secrets.

## Collaboration

| Module | Role |
|---|---|
| `bootstrap` | creates the durable manager and owns force-exit fallback |
| `tools` | Bash, rg, and stdio MCP child ownership |
| `cron` | Bash preflight checks and previews on the gateway host |
| `sandbox` | bwrap/sandbox-exec/docker CLI ownership; Docker retains container cleanup |
| `deck` | bun services, host exec, git, and tmux helper ownership |
| `agent` | Claude/Codex CLI ownership |
| `gateway` | channel-sidecar ownership and token revocation |
| `setup` / `cli` | transient ownership for one-shot probes and registration |
