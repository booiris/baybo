//! Test-only helpers for gateway crate-level tests.
//!
//! Builds a minimal [`GatewayDeps`] wired against an in-memory sqlite
//! store, plus the primitives that the `uds`, `admin_has_no_channels`,
//! and spawn-lifecycle tests share.
//!
//! Gated behind the `test-support` feature so the helpers are available
//! to downstream crate-level tests (`tests/*.rs`) without shipping in
//! release builds. See the per-crate test-support pattern in `CLAUDE.md`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use crate::auth::ChannelTokenTable;
use baybo_agent::service::ShutdownSignal;
use baybo_agent::{CronScheduler, SessionManager};
use baybo_channels::{ChannelRegistry, RouterInbound};
use baybo_config::BayboConfig;
use baybo_llm::{LlmProviderConfig, LlmProviderRegistry};
use baybo_security::{EncryptionKey, SecretVault};
use baybo_skills::SkillRegistry;
use baybo_storage::Store;
use baybo_tools::ToolRegistry;
use baybo_turn::TurnLifecycle;
use tempfile::TempDir;
use tokio::sync::mpsc;

use crate::config::{RuntimeCarrierConfig, RuntimeGatewayConfig};
use crate::log_buffer::LogBuffer;
use crate::server::GatewayDeps;

/// Canned outcome the test reloaders return so endpoints that surface a
/// `ReloadOutcome` still produce a 200.
fn canned_reload_outcome() -> crate::reload::ReloadOutcome {
    crate::reload::ReloadOutcome {
        active_model: "stub-model".into(),
        default_entry: "stub".into(),
        entries: vec!["stub".into()],
        dropped: vec![],
    }
}

/// Stub reloader for gateway crate tests — they don't exercise a real
/// reload, they just need the `config_reloader` field populated. Returns
/// a canned outcome so a test that does hit the reload endpoint gets 200.
struct StubConfigReloader;

#[async_trait::async_trait]
impl crate::reload::ConfigReloader for StubConfigReloader {
    async fn reload(
        &self,
    ) -> std::result::Result<crate::reload::ReloadOutcome, crate::reload::ReloadError> {
        Ok(canned_reload_outcome())
    }

    async fn dry_run(
        &self,
        _candidate: &baybo_config::BayboConfig,
    ) -> std::result::Result<(), crate::reload::ReloadError> {
        Ok(())
    }
}

/// Reloader whose `dry_run` always rejects the candidate. Lets a test
/// assert the C4 contract: a rejected dry-run short-circuits the handler
/// with a 400 *before* it writes, so the on-disk config is never dirtied.
pub struct RejectingDryRunReloader;

#[async_trait::async_trait]
impl crate::reload::ConfigReloader for RejectingDryRunReloader {
    async fn reload(
        &self,
    ) -> std::result::Result<crate::reload::ReloadOutcome, crate::reload::ReloadError> {
        Ok(canned_reload_outcome())
    }

    async fn dry_run(
        &self,
        _candidate: &baybo_config::BayboConfig,
    ) -> std::result::Result<(), crate::reload::ReloadError> {
        Err(crate::reload::ReloadError::LlmRebuild(
            "test: default entry unbuildable".into(),
        ))
    }
}

/// Reloader whose `reload` reports a non-hot field is pending a restart (as
/// when a prior `PUT /v1/config` edit awaits one); `dry_run` passes so the
/// admin endpoint still writes. Lets a test assert a hot LLM edit then
/// surfaces `requires_restart: true` rather than a confusing 400.
pub struct NonHotPendingReloader;

#[async_trait::async_trait]
impl crate::reload::ConfigReloader for NonHotPendingReloader {
    async fn reload(
        &self,
    ) -> std::result::Result<crate::reload::ReloadOutcome, crate::reload::ReloadError> {
        Err(crate::reload::ReloadError::NotHotReloadable(
            "gateway".into(),
        ))
    }

    async fn dry_run(
        &self,
        _candidate: &baybo_config::BayboConfig,
    ) -> std::result::Result<(), crate::reload::ReloadError> {
        Ok(())
    }
}

/// Bearer token every test gateway is wired with. Exposed so callers
/// that talk to the admin listener can authenticate without duplicating
/// the constant.
pub const TEST_ADMIN_TOKEN: &str = "test-admin-token-fixed-32-bytes!!";

/// Bundle returned by [`build_test_deps`]. Holds the deps plus the
/// auxiliary handles tests need to keep alive (the tempdir backing
/// sqlite, the shared shutdown signal for orderly teardown).
pub struct TestGateway {
    pub deps: GatewayDeps,
    pub shutdown: ShutdownSignal,
    /// Receiver paired with `deps.incoming_tx`. Exposed so tests that
    /// exercise the router-intake path (e.g. the WS channel server)
    /// can assert on frames forwarded by the gateway.
    pub incoming_rx: mpsc::Receiver<RouterInbound>,
    /// Capability table shared with `deps.channel_tokens`. Tests mint
    /// tokens here to authenticate sidecar clients.
    pub channel_tokens: ChannelTokenTable,
    pub _tempdir: TempDir,
}

/// Construct a fully-wired `GatewayDeps` against in-memory storage.
///
/// `admin_bind` is baked into the runtime config so
/// `AdminState::bind_display` matches what the `/v1/status` handler
/// returns. Use `127.0.0.1:0` when the bind address doesn't matter.
pub async fn build_test_deps(admin_bind: SocketAddr) -> TestGateway {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let db_path = tempdir.path().join("gateway-test.db");
    let stores = Store::open(&db_path)
        .await
        .expect("open tempdir-backed test store");

    let config = Arc::new(BayboConfig::default());
    let session_manager = Arc::new(SessionManager::new(
        stores.session.clone(),
        stores.session_folder.clone(),
    ));
    let turn_lifecycle = Arc::new(TurnLifecycle::new(stores.turn.clone()));

    let secret_vault = Arc::new(SecretVault::new(
        EncryptionKey::new(b"test-master-key-32-bytes-long!!!".to_vec())
            .expect("build test encryption key"),
        stores.secret.clone(),
    ));

    let shutdown = ShutdownSignal::new();
    let process_manager = baybo_process::ProcessManager::transient();
    let leak_detector = Arc::new(baybo_security::LeakDetector::with_default_rules());
    let security_gateway = Arc::new(baybo_agent::SecurityGateway::new(
        Arc::clone(&leak_detector),
        Arc::clone(&secret_vault),
    ));
    let workspace_paths = Arc::new(baybo_workspace::WorkspacePaths::new(
        tempdir.path().to_path_buf(),
    ));
    let work = workspace_paths.work_dir();
    tokio::fs::create_dir_all(&work).await.unwrap();
    let (cron_tx, _cron_rx) = mpsc::channel(16);
    let cron_scheduler = Arc::new(
        CronScheduler::new(
            stores.cron.clone(),
            cron_tx,
            Arc::new(shutdown.clone()) as Arc<dyn baybo_cron::Shutdown>,
        )
        .with_preflight(baybo_cron::PreflightRunner::new(
            Arc::clone(&process_manager),
            work.canonicalize().unwrap(),
            Arc::new(baybo_tools::builtin::LivePermissionMode::new(
                baybo_tools::builtin::PermissionMode::Auto,
            )),
            leak_detector,
            security_gateway.clone(),
        )),
    );

    let skill_registry = Arc::new(SkillRegistry::new());
    let tool_registry = Arc::new(ToolRegistry::new());
    let channel_registry = Arc::new(ChannelRegistry::new());
    let channel_control = Arc::new(crate::channel::ChannelControlRegistry::new());
    let bot_reconciler = Arc::new(crate::channel::ChannelBotReconciler::new(
        Arc::clone(&channel_control),
        stores.channel_bot.clone(),
        Arc::clone(&secret_vault),
    ));

    let registry = LlmProviderRegistry::with_default_providers();
    let llm_client = registry
        .create_client(
            &LlmProviderConfig {
                provider: "openai".into(),
                api_key: Some("sk-test-placeholder".into()),
                base_url: None,
                model: "gpt-4o-mini".into(),
                supports_vision: None,
                context_window: None,
                pricing: None,
                reasoning_effort: None,
                vault: None,
                proxy: None,
            },
            None,
            baybo_llm::CostHooks::passthrough(),
        )
        .expect("stub LLM client");

    // Wrap the stub client in a single-entry pool handle so GatewayDeps
    // hands the gateway a hot-swappable pool (matches production).
    let llm_pool: baybo_agent::LlmPoolHandle = {
        let name = baybo_model::LlmEntryName::from(llm_client.model_info().id.clone());
        let mut clients = std::collections::HashMap::new();
        clients.insert(name.clone(), llm_client);
        Arc::new(parking_lot::RwLock::new(Arc::new(
            baybo_agent::LlmClientPool::new(clients, name).expect("stub pool default present"),
        )))
    };

    let runtime_config = RuntimeGatewayConfig {
        admin_bind,
        cors_allowed_origins: Vec::new(),
        shutdown_grace: Duration::from_millis(250),
        carrier: RuntimeCarrierConfig { udp: None },
    };

    // Tests that need to observe router intake (e.g. the WS channel
    // server round-trip) pull `incoming_rx` off `TestGateway`; others
    // just drop it.
    let (incoming_tx, incoming_rx) = mpsc::channel(16);
    let channel_tokens = ChannelTokenTable::new();

    // The gateway test harness spawns no actors, so the supervisor stays
    // empty: `route` always returns false (the model-switch endpoint then
    // takes its persist-directly branch) and the response channel is
    // never driven. A throwaway sender satisfies the constructor.
    let (agent_output_tx, _agent_output_rx) = mpsc::channel(1);
    let supervisor = baybo_agent::supervisor::AgentSupervisor::new(
        agent_output_tx,
        std::sync::Arc::new(baybo_human_ask::test_support::NoLivePendingAsks),
        tokio_util::sync::CancellationToken::new(),
        baybo_agent::recovery::TurnRecovery::new(
            Arc::clone(&stores.trace),
            Arc::clone(&turn_lifecycle),
        ),
    );

    let deck_manager = baybo_deck::DeckManager::from_config(baybo_deck::DeckManagerConfig {
        store: stores.deck.clone(),
        process_manager: Arc::clone(&process_manager),
        vault: Arc::clone(&secret_vault),
        events: Arc::new(crate::deck_events::GatewayDeckEvents::new(Arc::clone(
            &channel_registry,
        ))),
        blob: stores.blob.clone(),
        deck_root: tempdir.path().join("deck"),
        scratch_root: tempdir.path().join("deck-scratch"),
        baybo_config_path: tempdir.path().join("config/baybo.json"),
    });

    let project_manager = Arc::new(baybo_project::ProjectManager::new(
        stores.project.clone(),
        stores.agent_profile.clone(),
        stores.blob.clone(),
        baybo_workspace::WorkspacePaths::new(tempdir.path().to_path_buf()),
        Arc::new(crate::project_events::GatewayProjectEvents::new(
            Arc::clone(&channel_registry),
        )),
        // The test harness has no router, so a recorded run waits.
        baybo_project::no_dispatch(),
        baybo_project::no_stopper(),
    ));

    let ask_core = Arc::new(baybo_human_ask::AskCore::new(stores.human_ask.clone()));
    let ask_queues = baybo_human_ask::AskQueues::new();
    // No router here, so an answer to a dead ask resumes nothing.
    let human_asks = Arc::new(baybo_human_ask::HumanAskManager::from_config(
        baybo_human_ask::HumanAskManagerConfig {
            core: Arc::clone(&ask_core),
            queues: ask_queues.clone(),
            resume_sink: Arc::new(baybo_human_ask::test_support::NoResume),
        },
    ));
    baybo_project::install_ask_bridge(
        &ask_core,
        &project_manager,
        Arc::clone(&human_asks),
        stores.session.clone(),
    );
    let deps = GatewayDeps {
        super_agent: None,
        video_posters: Arc::new(crate::channel::VideoPosters::new(process_manager)),
        ask_channels: baybo_human_ask::AskChannels::new(ask_core, ask_queues),
        human_asks,
        config,
        config_path: None,
        inbound_dedup: Arc::new(baybo_channels::InboundDedup::new()),
        relay_dialer: crate::relay::dial::RelayDialer::direct(),
        device_links: crate::channel::links::DeviceLinks::new(),
        workspace_paths,
        runtime_config,
        session_manager,
        turn_lifecycle,
        cron_scheduler,
        skill_registry,
        tool_registry,
        channel_registry,
        llm_pool,
        supervisor,
        config_reloader: Arc::new(StubConfigReloader),
        admin_token: TEST_ADMIN_TOKEN.to_string(),
        log_buffer: LogBuffer::new(256),
        incoming_tx,
        channel_tokens: channel_tokens.clone(),
        security_gateway,
        secret_vault,
        stores,
        channel_control,
        bot_reconciler,
        deck_manager,
        project_manager,
    };

    TestGateway {
        deps,
        shutdown,
        incoming_rx,
        channel_tokens,
        _tempdir: tempdir,
    }
}
