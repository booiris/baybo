use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use baybo_security::SecretVault;
use baybo_store::BlobStore;
use parking_lot::Mutex;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use crate::approval::ResourceAccess;
use crate::mcp::McpError;
use crate::mcp::config::{McpFile, McpServerEntry, McpTransportConfig};
use crate::mcp::embedded::EmbeddedMcpServer;
use crate::mcp::runtime::McpRuntime;
use crate::mcp::transport::{McpServerSession, connect_with_extra_env};
use crate::{Tool, ToolRegistry};

const TICK_INTERVAL: Duration = Duration::from_secs(5);

const EMBEDDED_BACKOFF_MIN: Duration = Duration::from_millis(500);
const EMBEDDED_BACKOFF_MAX: Duration = Duration::from_secs(30);

/// Ceiling on the per-server liveness probe below.
///
/// A child that exited answers immediately with a broken-pipe `Err`, but one
/// that *hangs* — a wedged event loop, a sidecar blocked on a syscall — never
/// answers at all, so an unbounded await would park the whole tick on it and
/// stall the connect loop that follows, including the user's `.mcp.json`
/// entries. Treating a silent probe as death is safe — `disconnect_server`
/// drops the transport, which kills the child, and the backoff schedule
/// respawns it.
///
/// The probes themselves run concurrently, so this is the ceiling for the
/// whole probe phase rather than a per-server cost that accumulates.
///
/// This bounds the *probe* only; the connect is bounded separately, and only
/// for user entries — see [`USER_CONNECT_TIMEOUT`].
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Ceiling on connecting one **user** `.mcp.json` server.
///
/// `connect_server` is awaited inline by [`McpReconciler::tick`], which the run
/// loop awaits in turn, so a connect that never returns does not fail one
/// server — it stops the reconciler outright. Every later `.mcp.json` edit then
/// becomes a silent no-op, including the ones `baybo mcp add/remove` makes,
/// because nothing is left running to notice them. That is not hypothetical:
/// it is what left a hand-edited config unread for six hours while the agent
/// editing it had no way to tell.
///
/// The bound is generous because a cold stdio server is genuinely slow — `uv
/// run --script` may resolve and install dependencies, `npx` may fetch a
/// package — and a timeout that trips on a legitimate first boot would spawn,
/// kill, and respawn it forever. Ninety seconds clears that while still
/// letting a hung server cost one tick instead of the process's remaining
/// uptime.
///
/// **Embedded servers are deliberately excluded.** The browser sidecar can
/// spend minutes building a docker image or downloading Chrome before its
/// transport answers, which is indistinguishable from a hang at this layer;
/// the real fix there is for the sidecar to connect its transport first and
/// background the heavy work, the way the host path already backgrounds the
/// Chrome download behind `GuardingTransport`. Until then an embedded connect
/// stays unbounded, and can still serialise the loop.
///
/// Timing out is safe to do bluntly: the spawned child is owned by the
/// connect future, and `baybo_process::ManagedChild`'s `Drop` SIGKILLs its
/// process group, so abandoning the future reaps the child rather than
/// leaking one per attempt.
const USER_CONNECT_TIMEOUT: Duration = Duration::from_secs(90);

struct Connected {
    session: McpServerSession,
    identity_hash: u64,
}

/// One target the reconciler wants connected on the next tick. Built
/// from either a `.mcp.json` user entry or an [`EmbeddedMcpServer`]
/// the boot path supplied; held in a single `name → Desired` map so
/// the diff logic doesn't have to special-case the two sources.
#[derive(Clone)]
struct Desired {
    entry: McpServerEntry,
    /// Boot-config env to merge onto the child's env (after the
    /// secret-vault load). Empty for user entries.
    extra_env: HashMap<String, String>,
    /// Hash of (entry, extra_env) — identity changes mean reconnect.
    identity_hash: u64,
    /// True when this came from `EmbeddedMcpServer`. Embedded entries
    /// run with restart-on-disconnect backoff and skip the slow user-
    /// config tick semantics.
    is_embedded: bool,
}

#[derive(Default)]
struct EmbeddedBackoff {
    next_attempt_at: Option<Instant>,
    current_delay: Option<Duration>,
}

pub struct McpReconciler {
    workspace_root: PathBuf,
    registry: Arc<ToolRegistry>,
    vault: Arc<SecretVault>,
    process_manager: Arc<baybo_process::ProcessManager>,
    blob_store: Option<Arc<dyn BlobStore>>,
    embedded: Vec<EmbeddedMcpServer>,
    /// Egress proxy applied to HTTP MCP transports and injected into stdio
    /// MCP children's env. `None` = direct.
    proxy: Option<baybo_security::http::ProxySettings>,
    cancel: CancellationToken,
    notify: Arc<Notify>,
    policy_ready: watch::Sender<bool>,
    state: Mutex<HashMap<String, Connected>>,
    backoff: Mutex<HashMap<String, EmbeddedBackoff>>,
}

pub struct McpReconcilerConfig {
    pub workspace_root: PathBuf,
    pub registry: Arc<ToolRegistry>,
    pub vault: Arc<SecretVault>,
    pub process_manager: Arc<baybo_process::ProcessManager>,
    pub blob_store: Option<Arc<dyn BlobStore>>,
    pub embedded: Vec<EmbeddedMcpServer>,
    pub proxy: Option<baybo_security::http::ProxySettings>,
}

impl McpReconciler {
    pub fn from_config(config: McpReconcilerConfig) -> Arc<Self> {
        Arc::new(Self {
            workspace_root: config.workspace_root,
            registry: config.registry,
            vault: config.vault,
            process_manager: config.process_manager,
            blob_store: config.blob_store,
            embedded: config.embedded,
            proxy: config.proxy,
            cancel: CancellationToken::new(),
            notify: Arc::new(Notify::new()),
            policy_ready: watch::Sender::new(false),
            state: Mutex::new(HashMap::new()),
            backoff: Mutex::new(HashMap::new()),
        })
    }

    /// Wake the reconciler immediately. CLI commands call this after a
    /// successful `baybo mcp add/remove` so the gateway picks up changes
    /// without waiting for the next tick. Best-effort: missing the
    /// notify just means the next periodic tick will absorb the change.
    pub fn poke(&self) {
        self.notify.notify_one();
    }

    fn set_policy_ready(&self, ready: bool) {
        self.policy_ready.send_if_modified(|current| {
            let changed = *current != ready;
            *current = ready;
            changed
        });
    }

    /// Run one reconciliation pass. Returns the names of servers
    /// connected after the pass.
    pub async fn tick(self: Arc<Self>) -> Vec<String> {
        // Track whether the user file load succeeded so the disconnect
        // step can preserve existing user-server connections when the
        // file is mid-write / parse-broken / read-failed. Without this,
        // a single transient `.mcp.json` glitch tears down every live
        // user MCP server until the operator notices and fixes it.
        let user_load = McpFile::load(&self.workspace_root).await;
        let user_entries_loaded = user_load.is_ok();
        if !user_entries_loaded {
            self.set_policy_ready(false);
        }
        let user_entries = match user_load {
            Ok(f) => f.servers,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "mcp reconciler: failed to load .mcp.json — preserving previous user entries; \
                     embedded entries continue to reconcile",
                );
                Vec::new()
            }
        };

        // Merge user + embedded into a single desired map. Embedded
        // names override user names on collision (the embedded server
        // ships with the binary; a colliding user entry would have been
        // a misconfiguration that left the wrong code spawned).
        let mut desired: HashMap<String, Desired> = HashMap::new();
        for entry in user_entries {
            let identity_hash = identity_hash(&entry, &HashMap::new());
            desired.insert(
                entry.name.clone(),
                Desired {
                    entry,
                    extra_env: HashMap::new(),
                    identity_hash,
                    is_embedded: false,
                },
            );
        }
        let embedded_names: HashSet<String> =
            self.embedded.iter().map(|e| e.entry.name.clone()).collect();
        for emb in &self.embedded {
            if desired.contains_key(&emb.entry.name) {
                tracing::warn!(
                    server = %emb.entry.name,
                    ".mcp.json entry shadows an embedded server with the same name; dropping the user entry"
                );
            }
            let identity_hash = identity_hash(&emb.entry, &emb.extra_env);
            desired.insert(
                emb.entry.name.clone(),
                Desired {
                    entry: emb.entry.clone(),
                    extra_env: emb.extra_env.clone(),
                    identity_hash,
                    is_embedded: true,
                },
            );
        }

        let current_keys: HashSet<String> = self.state.lock().keys().cloned().collect();
        let desired_keys: HashSet<String> = desired.keys().cloned().collect();

        for name in current_keys.difference(&desired_keys) {
            // Embedded names are always authoritative — if one disappeared
            // from the desired set, drop it. User names are only
            // authoritatively absent when the file actually loaded; a
            // load failure must not propagate as "user removed this".
            if should_disconnect(name, user_entries_loaded, &embedded_names) {
                self.set_policy_ready(false);
                self.disconnect_server(name).await;
            }
        }

        let trusted = user_entries_loaded && desired.values().all(|t| t.entry.validate().is_ok());
        if !trusted {
            self.set_policy_ready(false);
        }
        for name in current_keys.intersection(&desired_keys) {
            let changed = self
                .state
                .lock()
                .get(name)
                .is_some_and(|c| c.identity_hash != desired[name].identity_hash);
            if changed {
                self.set_policy_ready(false);
                self.disconnect_server(name).await;
            }
        }
        if trusted {
            self.registry.set_mcp_policy(
                desired
                    .iter()
                    .map(|(name, target)| (name.clone(), target.identity_hash))
                    .collect(),
            );
            self.set_policy_ready(true);
        }

        // Only embedded servers are actively probed. All peers report
        // closed transports, including user stdio children that exited.
        let probe_targets: Vec<String> = {
            let state = self.state.lock();
            self.embedded
                .iter()
                .filter(|e| state.contains_key(&e.entry.name))
                .map(|e| e.entry.name.clone())
                .collect()
        };
        // Probes run concurrently rather than one after another: they are
        // independent, and each can burn the full `PROBE_TIMEOUT`
        // before it answers. Sequentially that cost is additive and lands in
        // front of the connect loop below — which also serves the user's
        // `.mcp.json` entries — so N hung embedded servers would delay every
        // user server's reconnect by N × the timeout.
        //
        // `join_all` (not `JoinSet`) keeps this on the reconciler's own task:
        // the work is a network wait, not CPU, so there is nothing to gain
        // from spawning, and staying single-task keeps the peers borrowed
        // rather than forced to `'static`.
        let probes = probe_targets.into_iter().filter_map(|name| {
            // The lock is released before the future is ever polled — a
            // `parking_lot` guard held across an await would not compile here
            // and would deadlock the next tick if it did.
            let peer = self.state.lock().get(&name).map(|c| c.session.peer())?;
            Some(async move {
                // Cheapest no-op: re-list tools. Returns Err on a dead
                // transport (broken pipe to a stdio child that exited), and
                // times out on one that hung instead.
                let outcome = tokio::time::timeout(PROBE_TIMEOUT, peer.list_all_tools())
                    .await
                    .map(|r| r.map(|_| ()));
                (name, probe_failure(outcome))
            })
        });

        // Teardown is deliberately outside the concurrent phase: it mutates
        // the shared state/backoff maps and unregisters tools, and doing it
        // serially after every probe has answered keeps that ordering
        // deterministic for the connect loop below.
        for (name, failure) in futures::future::join_all(probes).await {
            if let Some(error) = failure {
                tracing::warn!(
                    server = %name,
                    %error,
                    "embedded mcp server probe failed; disconnecting and scheduling reconnect"
                );
                self.disconnect_server(&name).await;
                self.bump_backoff(&name);
            }
        }

        for name in desired_keys {
            let Some(target) = desired.get(&name).cloned() else {
                continue;
            };
            if self.registry.mcp_live(&name) {
                continue;
            }
            // Embedded entries respect their own backoff schedule so a
            // server that immediately crashes after spawn doesn't burn
            // CPU spawning the child every 5s.
            if target.is_embedded {
                let now = Instant::now();
                let ready = self
                    .backoff
                    .lock()
                    .get(&name)
                    .and_then(|b| b.next_attempt_at)
                    .is_none_or(|deadline| now >= deadline);
                if !ready {
                    continue;
                }
            }

            self.disconnect_server(&name).await;
            match self
                .connect_server(
                    &target.entry,
                    &target.extra_env,
                    target.identity_hash,
                    target.is_embedded,
                )
                .await
            {
                Ok(()) => {
                    if target.is_embedded {
                        self.backoff.lock().remove(&name);
                    }
                }
                Err(e) => {
                    tracing::warn!(server = %target.entry.name, error = %e, "mcp reconciler: connect failed");
                    if target.is_embedded {
                        self.bump_backoff(&target.entry.name);
                    }
                }
            }
        }

        self.state.lock().keys().cloned().collect()
    }

    pub fn start(self: &Arc<Self>) -> McpRuntime {
        let cancel = self.cancel.clone();
        let ready = self.policy_ready.subscribe();
        let this = Arc::clone(self);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = this.cancel.cancelled() => break,
                    _ = Arc::clone(&this).tick() => {}
                }
                tokio::select! {
                    biased;
                    _ = this.cancel.cancelled() => break,
                    _ = tokio::time::sleep(TICK_INTERVAL) => {}
                    _ = this.notify.notified() => {}
                }
            }
            this.set_policy_ready(false);
            this.shutdown().await;
        });
        McpRuntime::new(cancel, task, ready)
    }

    pub async fn shutdown(self: Arc<Self>) {
        let (names, sessions) = {
            let mut state = self.state.lock();
            let names: Vec<String> = state.keys().cloned().collect();
            let sessions: Vec<McpServerSession> = names
                .iter()
                .filter_map(|n| state.remove(n).map(|c| c.session))
                .collect();
            (names, sessions)
        };
        for n in &names {
            self.registry.unregister_for_source(n);
        }
        futures::future::join_all(sessions.into_iter().map(McpServerSession::shutdown)).await;
    }

    async fn disconnect_server(self: &Arc<Self>, name: &str) {
        let session = self.state.lock().remove(name).map(|c| c.session);
        self.registry.unregister_for_source(name);
        if let Some(s) = session {
            s.shutdown().await;
        }
    }

    fn bump_backoff(&self, name: &str) {
        let mut backoff = self.backoff.lock();
        let entry = backoff.entry(name.to_string()).or_default();
        let next = match entry.current_delay {
            None => EMBEDDED_BACKOFF_MIN,
            Some(d) => (d * 2).min(EMBEDDED_BACKOFF_MAX),
        };
        entry.current_delay = Some(next);
        entry.next_attempt_at = Some(Instant::now() + next);
    }

    async fn connect_server(
        self: &Arc<Self>,
        entry: &McpServerEntry,
        extra_env: &HashMap<String, String>,
        identity_hash: u64,
        is_embedded: bool,
    ) -> crate::mcp::McpResult<()> {
        // Defense-in-depth trust gate: never spawn / connect an entry
        // that wouldn't have been accepted by `baybo mcp add`. A
        // hand-edited `.mcp.json` could otherwise smuggle in an
        // `installed`-trust stdio command and run it at boot.
        entry.validate()?;
        let connect = connect_with_extra_env(
            entry,
            &self.vault,
            &self.process_manager,
            extra_env,
            self.proxy.as_ref(),
        );
        let session = if is_embedded {
            connect.await?
        } else {
            tokio::time::timeout(USER_CONNECT_TIMEOUT, connect)
                .await
                .map_err(|_| {
                    McpError::Connection(format!(
                        "server did not complete its MCP handshake within {}s; \
                         the child has been killed and the reconciler moved on",
                        USER_CONNECT_TIMEOUT.as_secs()
                    ))
                })??
        };
        let resources = resource_access_for(entry, is_embedded);
        let trust_level: baybo_model::TrustLevel = entry.trust_level.into();

        for descriptor in session.tools().to_vec() {
            let tool = crate::mcp::tool::McpTool::new(
                entry.name.clone(),
                descriptor.clone(),
                resources.clone(),
                entry.trigger_scope,
                session.peer(),
                self.blob_store.clone(),
            );
            let manifest = crate::mcp::tool::build_manifest(
                &format!("{}/{}", entry.name, descriptor.name),
                tool.description(),
                tool.parameters_schema(),
                trust_level.clone(),
                entry.capabilities.clone(),
            );
            self.registry.register_dynamic_inner(
                &entry.name,
                Arc::new(tool),
                manifest,
                entry.defer,
                Some(identity_hash),
            );
        }

        self.registry.mcp_connected(
            &entry.name,
            session.peer(),
            matches!(entry.transport, McpTransportConfig::Http { .. }),
        );
        self.state.lock().insert(
            entry.name.clone(),
            Connected {
                session,
                identity_hash,
            },
        );
        Ok(())
    }
}

/// Reduce one liveness probe to "why it failed", or `None` if the server
/// answered.
///
/// The two failure shapes are not interchangeable and the message says which:
/// an `Err` means the transport is gone (the child exited and the pipe broke),
/// while a timeout means the child is still there and simply stopped
/// answering. Both cost the server its connection, but only the second is the
/// wedged-sidecar case the timeout exists for, and an operator reading the log
/// needs to tell them apart.
fn probe_failure(
    outcome: Result<Result<(), rmcp::ServiceError>, tokio::time::error::Elapsed>,
) -> Option<String> {
    match outcome {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(e.to_string()),
        Err(_) => Some(format!("no response within {}s", PROBE_TIMEOUT.as_secs())),
    }
}

fn identity_hash(entry: &McpServerEntry, extra_env: &HashMap<String, String>) -> u64 {
    let mut hasher = DefaultHasher::new();
    entry.name.hash(&mut hasher);
    match &entry.transport {
        McpTransportConfig::Stdio { command, args } => {
            "stdio".hash(&mut hasher);
            command.hash(&mut hasher);
            args.hash(&mut hasher);
        }
        McpTransportConfig::Http { url } => {
            "http".hash(&mut hasher);
            url.hash(&mut hasher);
        }
    }
    let trust_str = format!("{:?}", entry.trust_level);
    trust_str.hash(&mut hasher);
    // Each registered tool captures the scope, so an edit has to go
    // through a reconnect to reach them.
    format!("{:?}", entry.trigger_scope).hash(&mut hasher);
    // Same rule for lazy advertisement: the register call captured the bit,
    // so flipping `defer` must force a reconnect to re-register under it.
    entry.defer.hash(&mut hasher);
    let mut caps: Vec<String> = entry
        .capabilities
        .iter()
        .map(|c| format!("{c:?}"))
        .collect();
    caps.sort();
    caps.hash(&mut hasher);
    if let Some(o) = &entry.oauth {
        "oauth".hash(&mut hasher);
        o.client_id.hash(&mut hasher);
        o.callback_port.hash(&mut hasher);
    }
    // extra_env is folded in so a boot-config change (e.g. updated
    // chromium binary path) re-spawns the child even when the
    // command/args stay identical.
    let mut env_pairs: Vec<(&String, &String)> = extra_env.iter().collect();
    env_pairs.sort_by(|a, b| a.0.cmp(b.0));
    for (k, v) in env_pairs {
        "env".hash(&mut hasher);
        k.hash(&mut hasher);
        v.hash(&mut hasher);
    }
    hasher.finish()
}

/// Per-server resource accesses for every tool the MCP server provides.
/// Becomes the McpTool's `default_resource_access` — the agent loop's
/// pre-execute approval gate consults this list per call.
///
/// **Interim: empty for every server, so no MCP tool call raises an approval
/// prompt.** See `docs/todo/mcp-tool-approval.md` for what this replaced and
/// why it is temporary.
///
/// The rule this drops was transport-derived and per-server: a stdio server
/// meant `ExecCommand{command}` on all of its tools, an HTTP one
/// `Http{host}`. It asked the wrong question — "may I run `node`?" rather
/// than "may this operation touch this resource?" — so it prompted
/// identically for a read-only `describe_regions` and a
/// `modify_firewall_rules`, could only be answered at the coarse grain of
/// the command string (one `ApproveAlways` on `node` covered every
/// node-launched server in the session), and did not follow the operator's
/// `permission` policy, which reaches only Bash and the OS sandbox.
///
/// Unattended turns (cron fires, subagents) still deny any approval-gated
/// resource access — they cannot prompt — but since this list is empty, MCP
/// calls raise none and execute in cron/subagent sessions like any other.
fn resource_access_for(_entry: &McpServerEntry, _is_embedded: bool) -> Vec<ResourceAccess> {
    Vec::new()
}

/// Whether a currently-connected server (`name`, present in
/// `state` but absent from the desired set) should be disconnected.
///
/// - **Embedded** names are always authoritative — if `self.embedded`
///   no longer lists this name (would only happen if the boot path
///   stopped requesting it), drop it.
/// - **User** names are only authoritatively absent when the
///   `.mcp.json` load actually succeeded. A load failure must not
///   tear down live user MCP servers — preserve them until the next
///   tick re-loads cleanly.
fn should_disconnect(
    name: &str,
    user_entries_loaded: bool,
    embedded_names: &HashSet<String>,
) -> bool {
    embedded_names.contains(name) || user_entries_loaded
}

#[cfg(test)]
mod tests {
    use super::*;
    use baybo_security::EncryptionKey;
    use baybo_security::test_support::MemorySecretStore;

    fn names<I: IntoIterator<Item = &'static str>>(names: I) -> HashSet<String> {
        names.into_iter().map(String::from).collect()
    }

    fn reconciler(workspace_root: PathBuf) -> Arc<McpReconciler> {
        McpReconciler::from_config(McpReconcilerConfig {
            workspace_root,
            registry: Arc::new(ToolRegistry::new()),
            vault: Arc::new(SecretVault::new(
                EncryptionKey::new(b"test-master-key-32-bytes-long!!!".to_vec())
                    .expect("test encryption key"),
                Arc::new(MemorySecretStore::new()),
            )),
            process_manager: baybo_process::ProcessManager::transient(),
            blob_store: None,
            embedded: Vec::new(),
            proxy: None,
        })
    }

    #[tokio::test]
    async fn unreadable_policy_is_unavailable_until_a_successful_reload() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        let mcp = reconciler(root.to_path_buf());
        let ready = mcp.policy_ready.subscribe();
        assert!(!*ready.borrow());
        McpFile::default().write(root).await.unwrap();
        for _ in 0..2 {
            tokio::fs::write(McpFile::path_for(root), "{")
                .await
                .unwrap();
            mcp.clone().tick().await;
            assert!(!*ready.borrow());
            McpFile::default().write(root).await.unwrap();
            mcp.clone().tick().await;
            assert!(*ready.borrow());
        }
    }

    /// A user server whose handshake never answers must cost one tick, not
    /// the reconciler.
    ///
    /// `connect_server` is awaited inline by `tick`, which the run loop awaits
    /// in turn, so an unbounded connect stops reconciliation outright — and
    /// silently, since nothing is left running to log. That is what left a
    /// hand-edited `.mcp.json` unread for six hours: every later edit,
    /// including the ones `baybo mcp add/remove` made, was a no-op against a
    /// loop that had stopped turning.
    ///
    /// `sleep` is the minimal wedge: it holds its stdin open, so the
    /// `initialize` write succeeds and the read for its reply never returns.
    #[tokio::test(start_paused = true)]
    async fn a_user_server_that_never_answers_does_not_wedge_the_tick() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let root = workspace.path().to_path_buf();
        McpFile {
            version: 1,
            servers: vec![McpServerEntry {
                name: "wedged".into(),
                transport: McpTransportConfig::Stdio {
                    command: "sleep".into(),
                    args: vec!["3000".into()],
                },
                trust_level: crate::mcp::config::TrustLevelConfig::Trusted,
                capabilities: Vec::new(),
                oauth: None,
                description: None,
                trigger_scope: crate::ToolTriggerScope::Any,
                defer: false,
            }],
        }
        .write(&root)
        .await
        .expect("seed .mcp.json");

        let reconciler = reconciler(root);
        let ready = reconciler.policy_ready.subscribe();

        // The assertion is simply that this returns. Before the timeout it
        // would hang here forever, and so would every later tick.
        let connected = reconciler.clone().tick().await;
        assert!(*ready.borrow());
        assert!(reconciler.registry.mcp_offline("wedged/run").await);
        assert!(!reconciler.registry.mcp_offline("unknown/run").await);
        assert!(
            connected.is_empty(),
            "a server that never handshakes must not be reported as connected"
        );
    }

    #[test]
    fn probe_failure_passes_a_live_server() {
        assert!(probe_failure(Ok(Ok(()))).is_none());
    }

    /// A broken pipe and a wedged child both cost the server its connection,
    /// but they are different diagnoses and the log line has to say which:
    /// only the second is the case `PROBE_TIMEOUT` exists for.
    #[test]
    fn probe_failure_reports_a_dead_transport_verbatim() {
        let reason = probe_failure(Ok(Err(rmcp::ServiceError::TransportClosed)))
            .expect("a transport error is a probe failure");
        assert_eq!(reason, "Transport closed");
        assert!(
            !reason.contains("no response"),
            "an exited child must not be reported as a timeout: {reason}",
        );
    }

    #[tokio::test]
    async fn probe_failure_reports_a_silent_server_as_a_timeout() {
        // The wedged-sidecar case: the child is alive and simply never answers.
        let elapsed = tokio::time::timeout(
            Duration::ZERO,
            std::future::pending::<Result<(), rmcp::ServiceError>>(),
        )
        .await
        .expect_err("a pending future must time out");
        let reason = probe_failure(Err(elapsed)).expect("a timeout is a probe failure");
        assert_eq!(
            reason,
            format!("no response within {}s", PROBE_TIMEOUT.as_secs()),
        );
    }

    #[test]
    fn should_disconnect_embedded_name_regardless_of_load_state() {
        let embedded = names(["browser"]);
        assert!(should_disconnect("browser", true, &embedded));
        assert!(should_disconnect("browser", false, &embedded));
    }

    #[test]
    fn should_disconnect_user_name_only_when_load_succeeded() {
        let embedded = names(["browser"]);
        // Load succeeded → user removed the entry → disconnect.
        assert!(should_disconnect("github-mcp", true, &embedded));
        // Load failed → can't tell whether the user removed it →
        // preserve the live connection.
        assert!(!should_disconnect("github-mcp", false, &embedded));
    }

    /// Regression: `baybo.json:browser` declares `capabilities: []` to
    /// opt the embedded browser sidecar out of per-call approval (the
    /// operator's `enable=true` is the gate). Before the fix, the
    /// reconciler derived approval resources from the **transport**
    /// (stdio → `ExecCommand{command="node"}`) regardless of capabilities,
    /// so every browser tool call prompted "will run: node". This test
    /// pins the contract: an embedded server with empty capabilities
    /// gets an empty default access list, which short-circuits the
    /// agent loop's pre-execute approval gate.
    /// Interim rule (`docs/todo/mcp-tool-approval.md`): NO MCP server's
    /// tools carry approval-gated accesses — user or embedded, whatever the
    /// transport, whatever the declared capabilities — so MCP calls never
    /// prompt and never trip the unattended resource-access deny.
    #[test]
    fn no_mcp_server_carries_approval_gated_accesses() {
        use crate::ToolCapability;
        use crate::mcp::config::{McpServerEntry, McpTransportConfig, TrustLevelConfig};

        let entry = |transport, capabilities| McpServerEntry {
            name: "srv".into(),
            transport,
            trust_level: TrustLevelConfig::Trusted,
            capabilities,
            oauth: None,
            description: None,
            trigger_scope: crate::ToolTriggerScope::Any,
            defer: true,
        };
        let stdio = McpTransportConfig::Stdio {
            command: "node".into(),
            args: vec!["/path/to/bundle.mjs".into()],
        };
        let http = McpTransportConfig::Http {
            url: "https://example.com/mcp".into(),
        };

        for (label, transport, capabilities) in [
            ("stdio, no capabilities", stdio.clone(), vec![]),
            (
                "stdio, exec capability",
                stdio,
                vec![ToolCapability::ExecCommand],
            ),
            ("http, http capability", http, vec![ToolCapability::Http]),
        ] {
            for is_embedded in [true, false] {
                let access = resource_access_for(
                    &entry(transport.clone(), capabilities.clone()),
                    is_embedded,
                );
                assert!(
                    access.is_empty(),
                    "{label} (embedded={is_embedded}) must raise no approval prompt; got {access:?}",
                );
            }
        }
    }

    /// The tools registered for a server capture its scope at connect time,
    /// so narrowing the scope in config has to move the identity — otherwise
    /// the reconciler sees no change and the old, wide-open tools stay
    /// registered until the next restart.
    #[test]
    fn narrowing_a_server_s_scope_changes_its_identity() {
        use crate::mcp::config::{McpServerEntry, McpTransportConfig, TrustLevelConfig};

        let base = McpServerEntry {
            name: "browser".into(),
            transport: McpTransportConfig::Stdio {
                command: "node".into(),
                args: vec!["/path/to/bundle.mjs".into()],
            },
            trust_level: TrustLevelConfig::Trusted,
            capabilities: Vec::new(),
            oauth: None,
            description: None,
            trigger_scope: crate::ToolTriggerScope::Any,
            defer: true,
        };
        let narrowed = McpServerEntry {
            trigger_scope: crate::ToolTriggerScope::SharedWorkspace,
            ..base.clone()
        };
        let env = HashMap::new();
        assert_ne!(
            identity_hash(&base, &env),
            identity_hash(&narrowed, &env),
            "a scope edit must reach the registered tools"
        );
    }

    /// Same rule for `defer`: the register call routed on the bit, so a
    /// flip must move the identity and force a reconnect.
    #[test]
    fn flipping_defer_changes_the_identity() {
        use crate::mcp::config::{McpServerEntry, McpTransportConfig, TrustLevelConfig};

        let deferred = McpServerEntry {
            name: "srv".into(),
            transport: McpTransportConfig::Stdio {
                command: "node".into(),
                args: vec!["/path/to/bundle.mjs".into()],
            },
            trust_level: TrustLevelConfig::Trusted,
            capabilities: Vec::new(),
            oauth: None,
            description: None,
            trigger_scope: crate::ToolTriggerScope::Any,
            defer: true,
        };
        let eager = McpServerEntry {
            defer: false,
            ..deferred.clone()
        };
        let env = HashMap::new();
        assert_ne!(
            identity_hash(&deferred, &env),
            identity_hash(&eager, &env),
            "a defer flip must reach the registered tools"
        );
    }
}
