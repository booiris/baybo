//! axum server assembly and shared state for the gateway.
//!
//! The gateway exposes two listeners:
//!
//! * **Admin** — TCP on the configured bind, bearer-token
//!   authenticated. Hosts config, status, turns, cron, memory, traces,
//!   skills, tools, llm, and a read-only channel list. Also co-hosts
//!   `/v1/channel-ws` and `/v1/blobs/*`, guarded there by
//!   [`crate::auth::channel::require_channel_or_admin_token`] — the
//!   three clients that need those routes without loopback port
//!   discovery are browser web chat (admin bearer), paired devices
//!   (device bearer), and the bundled TUI (vault channel token).
//! * **Channel** — loopback TCP (`127.0.0.1:<ephemeral>`),
//!   channel-token authenticated against [`ChannelTokenTable`] (see
//!   [`crate::channel_listener`] and [`crate::auth::channel`]). Hosts
//!   `/v1/channel-ws` for subprocess and tool sidecars, which get their
//!   token by env var and the port from `<workspace>/state/channel.port`.
//!   Session CRUD lives on the admin surface; the router creates
//!   sessions lazily on first message frame.
//!
//! [`AdminState`] and [`ChannelState`] split the old monolithic
//! `ApiState` so each listener only sees the managers it needs. Both
//! are cheap to clone — every field is an `Arc` or a small value.
//!
//! [`GatewayServer`] owns the admin listener. The channel-TCP half
//! lives in [`crate::channel_listener`] and is driven by the gateway
//! CLI alongside the admin server.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use baybo_agent::LlmPoolHandle;
use baybo_agent::supervisor::AgentSupervisor;
use baybo_agent::{CronScheduler, SessionManager, service::ShutdownSignal};
use baybo_channels::{ChannelRegistry, RouterInbound};
use baybo_config::BayboConfig;
use baybo_turn::TurnLifecycle;

use crate::reload::ConfigReloader;
use axum::Router;
use axum::middleware;
use baybo_security::SecretVault;
use baybo_skills::SkillRegistry;
use baybo_storage::Store;
use baybo_store::{AgentProfileStore, BlobStore, ChannelBotStore};
use baybo_tools::ToolRegistry;
use baybo_trace::TraceStore;
use tokio::sync::mpsc;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::trace::TraceLayer;

use crate::api;
use crate::auth::admin::{AdminAuthState, require_admin_token};
use crate::auth::{ChannelTokenTable, channel as channel_auth};
use crate::channel::WsChannelState;
use crate::channel::links::DeviceLinks;
use crate::config::RuntimeGatewayConfig;
use crate::log_buffer::LogBuffer;
use crate::{GatewayError, Result};

/// Caller-supplied managers + config needed to run the gateway.
///
/// Built by the runtime (`crates/baybo/src/runtime.rs`) and handed to
/// [`GatewayServer::new`]. The gateway takes references (cloning Arcs)
/// into [`AdminState`] / [`ChannelState`]; the caller keeps the
/// originals so the same managers can be shared with the router / TUI
/// / cron loop.
pub struct GatewayDeps {
    pub super_agent: Option<crate::api::admin::super_agent::SuperAgentApi>,
    pub video_posters: Arc<crate::channel::VideoPosters>,
    pub config: Arc<BayboConfig>,
    /// Path to the on-disk `baybo.json` the gateway was loaded from, if
    /// any. Needed by `PUT/DELETE /v1/config` so remote clients can
    /// write through to the same file that `baybo config set/unset`
    /// targets. `None` when running with defaults only — mutation
    /// endpoints then reject with `ConfigPathUnset`.
    pub config_path: Option<PathBuf>,
    pub runtime_config: RuntimeGatewayConfig,
    pub session_manager: Arc<SessionManager>,
    pub turn_lifecycle: Arc<TurnLifecycle>,
    pub cron_scheduler: Arc<CronScheduler>,
    pub skill_registry: Arc<SkillRegistry>,
    pub tool_registry: Arc<ToolRegistry>,
    pub channel_registry: Arc<ChannelRegistry>,
    pub llm_pool: LlmPoolHandle,
    /// Actor registry, used by `PUT /v1/chat/sessions/{id}/model` to
    /// route an `AgentMessage::SetModel` to a live actor (re-pin in
    /// place). Cheap to clone — backed by an `Arc<DashMap>`.
    pub supervisor: AgentSupervisor,
    /// Triggers an in-process config hot-reload; held so admin endpoints
    /// and the SIGHUP handler can call it. See docs/config-hot-reload.md.
    pub config_reloader: Arc<dyn ConfigReloader>,
    /// Bearer token for the admin TCP listener. Stored in the vault as
    /// `gateway.admin_token`.
    pub admin_token: String,
    /// The ONE inbound-message dedup, shared by every channel listener
    /// (direct, relay content, loopback) AND the router. One instance,
    /// not per-listener: an outbox retry that lands on a different leg
    /// than the original (direct -> relay failover) must still dedup,
    /// and the router's gate-rejection un-record must reach the same
    /// window the record went into.
    pub inbound_dedup: Arc<baybo_channels::InboundDedup>,
    /// The ONE link table: the relay legs and the carrier runtime write it
    /// through the WS channel state built from these deps, and
    /// `GET /v1/mobile/links` reads it through the admin state.
    pub device_links: DeviceLinks,
    /// Shared ring buffer of recent tracing events surfaced by
    /// `/v1/logs`. Installed as a `tracing::Layer` at process init.
    pub log_buffer: Arc<LogBuffer>,
    /// Router intake. Cloned into the WS channel server so sidecar
    /// frames can be forwarded as `IncomingMessage`s.
    pub incoming_tx: mpsc::Sender<RouterInbound>,
    /// Per-install capability tokens. The loopback channel TCP listener
    /// passes this to the WS server for Register-frame verification.
    pub channel_tokens: ChannelTokenTable,
    /// Vault handle shared with the channel server so the WS route can
    /// build a [`crate::channel::TuiHistoryStore`] without re-opening
    /// sqlite. The gateway is the only process that writes the TUI
    /// input-history key; the TUI itself never touches the vault.
    pub secret_vault: Arc<SecretVault>,
    pub security_gateway: Arc<baybo_agent::SecurityGateway>,
    /// Cloneable bundle of every sqlite-backed store (trace, channel
    /// session/bot/pairing, …). Exposing the whole [`Store`] here means
    /// adding a new store to the gateway only touches [`Store`] itself,
    /// not every `GatewayDeps`-style wrapper. Handlers read the specific
    /// handle they need via `deps.stores.<name>.clone()`.
    pub stores: Store,
    /// Shared handle the CLI-driven reconciler uses to push control-
    /// plane frames (`StartBot` / `StopBot`) into the WS sidecar pump.
    /// The WS route task registers each sidecar on successful
    /// handshake and removes it on disconnect.
    pub channel_control: Arc<crate::channel::ChannelControlRegistry>,
    /// Reconciler handle spawned at startup. Shared with the WS route
    /// so the initial-register roster push can `seed` its tracked set
    /// (avoiding a double-send on the first tick) and so the
    /// disconnect path can `forget` the cached bots.
    pub bot_reconciler: Arc<crate::channel::ChannelBotReconciler>,
    /// Deck card manager (`/v1/deck/*`). Built by the runtime alongside
    /// the other managers; its boot/shutdown are driven by the caller.
    pub deck_manager: Arc<baybo_deck::DeckManager>,
    /// Kanban projects and their boards (`/v1/projects/*`).
    pub project_manager: Arc<baybo_project::ProjectManager>,
    /// Workspace addresses, so admin handlers resolve workspace-relative
    /// files (an agent's `SOUL.md`, its skills folder) through the same
    /// source of truth as the runtime.
    pub workspace_paths: Arc<baybo_workspace::WorkspacePaths>,
    /// Dials the relay's control connection and data legs through the egress
    /// proxy with system trust roots.
    pub relay_dialer: crate::relay::dial::RelayDialer,
    /// Builds a channel's ask queue and gate, for the lazy channel install on
    /// a sidecar's first connection.
    pub ask_channels: baybo_human_ask::AskChannels,
    /// The verbs over the ask ledger: every resolve door (the chat
    /// `ResolveApproval` frame, the board's approval endpoint) goes through it.
    pub human_asks: Arc<baybo_human_ask::HumanAskManager>,
}

/// State shared with admin TCP handlers. Cheap to clone.
#[derive(Clone)]
pub struct AdminState {
    pub super_agent: Option<crate::api::admin::super_agent::SuperAgentApi>,
    pub security_gateway: Arc<baybo_agent::SecurityGateway>,
    pub config: Arc<BayboConfig>,
    pub config_path: Option<PathBuf>,
    pub session_manager: Arc<SessionManager>,
    pub turn_lifecycle: Arc<TurnLifecycle>,
    pub cron_scheduler: Arc<CronScheduler>,
    pub trace_store: Arc<dyn TraceStore>,
    pub cost_store: Arc<dyn baybo_cost::CostStore>,
    /// Grouped full-text search over session titles and transcript prose
    /// (`docs/search.md`). A domain verb rather than a `QueryApi` method:
    /// `QueryApi` composes the analytics surface (session / turn / span /
    /// cost), and search shares none of its error shape or its callers.
    pub session_search: Arc<baybo_session::search::SessionSearch>,
    /// Pre-built `QueryApi` so `/v1/traces/{id}` and any future
    /// query-shaped endpoint don't allocate one per request.
    pub query_api: Arc<baybo_query::QueryApi>,
    pub skill_registry: Arc<SkillRegistry>,
    pub tool_registry: Arc<ToolRegistry>,
    pub channel_registry: Arc<ChannelRegistry>,
    pub llm_pool: LlmPoolHandle,
    /// Actor registry — lets the chat model-switch endpoint re-pin a
    /// live session's LLM via `AgentMessage::SetModel`.
    pub supervisor: AgentSupervisor,
    pub config_reloader: Arc<dyn ConfigReloader>,
    pub log_buffer: Arc<LogBuffer>,
    pub channel_bot_store: Arc<dyn ChannelBotStore>,
    pub agent_profile_store: Arc<dyn AgentProfileStore>,
    /// Blob metadata lookups (`stat`) so the agents endpoints can reject a
    /// dangling or non-image `avatar_blob_id` at write time. Also used by the
    /// chat transcript surface to attach persisted blob refs.
    pub blob_store: Arc<dyn BlobStore>,
    pub channel_control: Arc<crate::channel::ChannelControlRegistry>,
    pub secret_vault: Arc<SecretVault>,
    /// Deck card manager (`/v1/deck/*` — docs/modules/deck.md).
    pub deck_manager: Arc<baybo_deck::DeckManager>,
    /// Kanban projects and their boards (`/v1/projects/*` — docs/todo/kanban.md).
    pub project_manager: Arc<baybo_project::ProjectManager>,
    /// The ask ledger's verbs; the board's approval endpoint resolves
    /// through it.
    pub human_asks: Arc<baybo_human_ask::HumanAskManager>,
    /// Workspace addresses. The agents surface resolves an agent's `SOUL.md`
    /// and its private skills folder through these.
    pub workspace_paths: Arc<baybo_workspace::WorkspacePaths>,
    /// Pretty form of the admin bind address for `/v1/status`.
    pub bind_display: String,
    /// The link table `GET /v1/mobile/links` serves.
    pub device_links: DeviceLinks,
}

/// State shared with channel-TCP handlers. Cheap to clone.
///
/// After the HTTP+SSE surface was retired, all live chat traffic flows
/// through the WS endpoint and its [`WsChannelState`].
/// `ChannelState` stays around so non-WS channel-listener handlers
/// (`/healthz` is the only one at the moment) have a place to grow.
#[derive(Clone)]
pub struct ChannelState {
    pub session_manager: Arc<SessionManager>,
    pub channel_registry: Arc<ChannelRegistry>,
    pub incoming_tx: mpsc::Sender<RouterInbound>,
    pub channel_tokens: ChannelTokenTable,
}

impl AdminState {
    /// Build the admin surface's state from the boot graph.
    ///
    /// Public so tests assemble it the way production does. Every
    /// integration test used to hand-copy this initializer, which meant a
    /// new field broke eight files and — worse — let a test's state
    /// silently drift from the server's. Overrides ride struct-update
    /// syntax.
    pub fn from_deps(deps: &GatewayDeps) -> Self {
        let query_api = Arc::new(baybo_query::QueryApi::new(
            deps.session_manager.store(),
            Arc::clone(&deps.turn_lifecycle),
            deps.stores.trace.clone(),
            deps.stores.cost.clone(),
        ));
        Self {
            super_agent: deps.super_agent.clone(),
            security_gateway: Arc::clone(&deps.security_gateway),
            config: Arc::clone(&deps.config),
            config_path: deps.config_path.clone(),
            session_manager: Arc::clone(&deps.session_manager),
            turn_lifecycle: Arc::clone(&deps.turn_lifecycle),
            cron_scheduler: Arc::clone(&deps.cron_scheduler),
            trace_store: Arc::clone(&deps.stores.trace),
            cost_store: Arc::clone(&deps.stores.cost),
            session_search: Arc::new(baybo_session::search::SessionSearch::new(
                Arc::clone(&deps.stores.message_search),
                Arc::clone(&deps.stores.session),
            )),
            query_api,
            skill_registry: Arc::clone(&deps.skill_registry),
            tool_registry: Arc::clone(&deps.tool_registry),
            channel_registry: Arc::clone(&deps.channel_registry),
            llm_pool: Arc::clone(&deps.llm_pool),
            supervisor: deps.supervisor.clone(),
            config_reloader: Arc::clone(&deps.config_reloader),
            log_buffer: Arc::clone(&deps.log_buffer),
            channel_bot_store: Arc::clone(&deps.stores.channel_bot),
            agent_profile_store: Arc::clone(&deps.stores.agent_profile),
            blob_store: Arc::clone(&deps.stores.blob),
            channel_control: Arc::clone(&deps.channel_control),
            secret_vault: Arc::clone(&deps.secret_vault),
            deck_manager: Arc::clone(&deps.deck_manager),
            project_manager: Arc::clone(&deps.project_manager),
            human_asks: Arc::clone(&deps.human_asks),
            workspace_paths: Arc::clone(&deps.workspace_paths),
            bind_display: deps.runtime_config.admin_bind.to_string(),
            device_links: deps.device_links.clone(),
        }
    }
}

impl ChannelState {
    pub fn from_deps(deps: &GatewayDeps) -> Self {
        Self {
            session_manager: Arc::clone(&deps.session_manager),
            channel_registry: Arc::clone(&deps.channel_registry),
            incoming_tx: deps.incoming_tx.clone(),
            channel_tokens: deps.channel_tokens.clone(),
        }
    }
}

/// TCP admin server. Long-lived; owns its own axum `Router` built
/// from the caller-supplied [`GatewayDeps`]. The companion channel
/// listener is started separately (see
/// [`crate::channel_listener::ChannelServer`]) with the same deps.
pub struct GatewayServer {
    bind: SocketAddr,
    router: Router,
    shutdown_grace: std::time::Duration,
}

impl GatewayServer {
    pub fn new(deps: GatewayDeps) -> Self {
        let bind = deps.runtime_config.admin_bind;
        let shutdown_grace = deps.runtime_config.shutdown_grace;
        let router = build_admin_router(&deps);
        Self {
            bind,
            router,
            shutdown_grace,
        }
    }

    /// Admin TCP bind address.
    pub fn bind(&self) -> SocketAddr {
        self.bind
    }

    pub fn shutdown_grace(&self) -> std::time::Duration {
        self.shutdown_grace
    }

    /// Run the admin server to completion. Returns once
    /// [`ShutdownSignal`] fires and axum has drained in-flight
    /// requests.
    pub async fn run(self, shutdown: ShutdownSignal) -> Result<()> {
        let listener = tokio::net::TcpListener::bind(self.bind)
            .await
            .map_err(|e| GatewayError::Bind {
                addr: self.bind.to_string(),
                reason: e.to_string(),
            })?;
        tracing::debug!(bind = %self.bind, listener = "admin", "gateway listening");
        let shutdown_fut = async move {
            shutdown.wait().await;
        };
        axum::serve(listener, self.router.into_make_service())
            .with_graceful_shutdown(shutdown_fut)
            .await
            .map_err(|e| GatewayError::Internal(format!("serve error: {e}")))
    }
}

/// Spawn the relay-**content** control manager and return its join handle for the
/// caller to track under the shared shutdown drain.
///
/// Holds an outbound A→C control link so a phone can reach this (possibly NAT'd)
/// gateway for chat via the relay. The manager self-gates on the approved device
/// row (idle until one is paired), reading the relay URL + admission key from it —
/// there is no `relay` config block. While a binding exists it also runs the
/// binding's direct carriers (`gateway.direct_udp`). It dials through
/// [`GatewayDeps::relay_dialer`]. Spawned alongside the other gateway managers so
/// it rides the same `ShutdownSignal` + task tracker and is drained on shutdown.
pub fn spawn_relay_content(
    deps: &GatewayDeps,
    shutdown: ShutdownSignal,
) -> tokio::task::JoinHandle<()> {
    crate::channel::relay_content::spawn(
        WsChannelState::from_deps(deps),
        deps.runtime_config.carrier.clone(),
        shutdown,
    )
}

fn build_admin_router(deps: &GatewayDeps) -> Router {
    let state = AdminState::from_deps(deps);
    let auth_state =
        AdminAuthState::new(deps.admin_token.clone()).with_device_store(deps.stores.device.clone());

    let cors = build_cors(&deps.runtime_config.cors_allowed_origins);

    let (admin_router, _admin_spec) = api::admin::v1_router_and_spec();
    let admin_router = admin_router.with_state(state);

    // TraceLayer goes *inside* the auth middleware so it sees the
    // URI AFTER the auth layer has stripped `?token=…`. If TraceLayer is
    // on the outside it would log the raw URI (token and all) before auth
    // rewrites it — tower middleware runs outer-to-inner, so "outer" =
    // "logs first".
    let admin_router = Router::new()
        .merge(admin_router)
        .layer(TraceLayer::new_for_http())
        .layer(middleware::from_fn_with_state(
            auth_state.clone(),
            require_admin_token,
        ));

    // Browser/direct-device-facing `/v1/channel-ws` + `/v1/blobs`, plus the
    // bundled TUI. Same handlers the loopback channel listener serves, but
    // mounted here so web chat, direct device clients and `baybo tui` reach
    // them without discovering the ephemeral loopback port. It carries its
    // own auth: these routes admit a TUI channel token as well as the
    // admin/device bearer, which `require_admin_token` alone cannot do.
    let channel_v1 = channel_auth::attach_co_hosted(
        build_channel_v1_subrouter(WsChannelState::from_deps(deps))
            .layer(TraceLayer::new_for_http()),
        channel_auth::CoHostedAuthState::new(
            channel_auth::ChannelAuthState::new(deps.channel_tokens.clone()),
            auth_state,
        ),
    );

    Router::new()
        .merge(api::health::routes().layer(TraceLayer::new_for_http()))
        .merge(admin_router)
        .merge(channel_v1)
        .fallback(api::webui::serve)
        .layer(cors)
}

#[cfg(any(test, feature = "test-support"))]
pub fn build_admin_router_for_tests(deps: &GatewayDeps) -> Router {
    build_admin_router(deps)
}

fn build_channel_v1_subrouter(state: WsChannelState) -> Router {
    Router::new().nest("/v1", crate::channel::routes().with_state(state))
}

/// Build the router served on the channel TCP listener. Called by
/// [`crate::channel_listener::ChannelServer::run`]. The auth
/// middleware is applied to the `/v1` routes only — health lives
/// outside so orchestrators can poll it without an auth handshake.
pub fn build_channel_router(
    deps: &GatewayDeps,
    auth_state: channel_auth::ChannelAuthState,
) -> Router {
    let _channel_state = ChannelState::from_deps(deps);
    let channel_v1 = build_channel_v1_subrouter(WsChannelState::from_deps(deps))
        .layer(TraceLayer::new_for_http());
    let channel_v1 = channel_auth::attach(channel_v1, auth_state);
    Router::new()
        .merge(api::health::routes().layer(TraceLayer::new_for_http()))
        .merge(channel_v1)
}

fn build_cors(origins: &[String]) -> CorsLayer {
    if origins.is_empty() {
        return CorsLayer::new();
    }
    let parsed: std::result::Result<Vec<_>, _> = origins
        .iter()
        .map(|o| o.parse::<axum::http::HeaderValue>())
        .collect();
    match parsed {
        Ok(list) => CorsLayer::new().allow_origin(AllowOrigin::list(list)),
        Err(e) => {
            tracing::warn!(error = %e, "invalid CORS origin in config; defaulting to none");
            CorsLayer::new()
        }
    }
}
