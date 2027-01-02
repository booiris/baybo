//! Owner Work assembly. Only the long-lived Gateway calls this module.
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use baybo_agent::actor::super_agent_session::SuperAgentSessionInbox;
use baybo_agent::runtime::intake::owner_material_reader;
use baybo_agent::runtime::scheduler::{
    BoundScheduler, RunningScheduler, WorkScheduler, WorkerConfig,
};
use baybo_agent::service::ShutdownSignal;
use baybo_channels::ChannelRegistry;
use baybo_config::BayboConfig;
use baybo_gateway::api::admin::super_agent::{SuperAgentApi, WorkDispatchStatus};
use baybo_gateway::auth::OWNER_USER_ID;
use baybo_model::{
    AgentFramework, AgentProfileId, ChannelType, LlmPin, WorkId, event_log::EventScope,
};
use baybo_super_agent::intake::{DEFAULT_LIMITS, Intake, IntakeConfig};
use baybo_super_agent::{
    AgentGrant, CurrentGrant, Grant, GrantDenial, GrantError, GrantResult, SuperAgentManager,
    WorkAccess,
};
use baybo_tools::{ToolRegistry, builtin::LivePermissionMode};
use baybo_workspace::WorkspaceLock;
use chrono::Utc;
use parking_lot::RwLock;
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use uuid::Uuid;

use super::{ManagerGraph, RouterRunHandle};

const OWNER_WORK_SLOTS: u32 = 42;
const ATTEMPT_LIMIT: u32 = 8;
const RETRY_LIMIT: u8 = 2;
const GRANT_LIFETIME: chrono::Duration = chrono::Duration::hours(24);

fn policy_digest(mut bindings: serde_json::Value) -> serde_json::Result<[u8; 32]> {
    bindings.sort_all_objects();
    Ok(Sha256::digest(serde_json::to_vec(&bindings)?).into())
}

/// The reload diff baseline can advance on a restart-only edit. Authority
/// follows only the bindings actually committed by the live runtime.
#[derive(Clone)]
pub(crate) struct AppliedBindings(Arc<RwLock<Option<[u8; 32]>>>);

impl AppliedBindings {
    pub fn new(config: &BayboConfig) -> Self {
        Self(Arc::new(RwLock::new(Self::digest(config))))
    }

    fn digest(config: &BayboConfig) -> Option<[u8; 32]> {
        serde_json::to_value((
            &config.llm,
            &config.default_llm,
            &config.agent.model_tiers,
            &config.web_search,
        ))
        .and_then(policy_digest)
        .ok()
    }

    pub fn commit<T>(&self, config: &BayboConfig, apply: impl FnOnce() -> T) -> T {
        let digest = Self::digest(config);
        let mut bindings = self.0.write();
        let result = apply();
        *bindings = digest;
        result
    }
}

struct OwnerWork {
    owner: &'static str,
    manager: SuperAgentManager,
    current_grant: CurrentGrant,
}

impl OwnerWork {
    async fn prepare(graph: &ManagerGraph, _lock: &WorkspaceLock) -> Result<Self> {
        let limit = NonZeroU32::try_from(OWNER_WORK_SLOTS)?;
        let instance =
            baybo_gateway::relay::load_or_create_relay_node_id(&graph.secret_vault).await?;
        let owner = OWNER_USER_ID;
        let scope = owner_scope(Uuid::parse_str(&instance)?, owner);
        // Only the built-in's framework and pins are immutable in the profile
        // store. A selectable profile would need live invalidation on edits.
        let profile = graph
            .stores
            .agent_profile
            .get(&AgentProfileId::builtin())
            .await?;
        let native = profile.is_some_and(|p| {
            p.id.is_builtin()
                && p.builtin
                && p.framework == AgentFramework::Baybo
                && p.llm.is_unpinned()
                && p.deleted_at.is_none()
                && p.team.is_none()
        });
        let policy = OwnerPolicy {
            owner,
            bindings: graph.work_bindings.clone(),
            fixed: OwnerPolicy::fixed_policy(
                &graph.config,
                graph
                    .sandbox_runner
                    .as_ref()
                    .map(|runner| format!("{:?}", runner.backend())),
            )?,
            tools_ready: graph.mcp_runtime.policy_ready(),
            scope: scope.clone(),
            workspace: graph.workspace.root().to_owned(),
            native,
            channels: graph.channels_registry.clone(),
            permission: graph.permission.clone(),
            tools: graph.tool_registry.clone(),
        };
        let current_grant: CurrentGrant = Arc::new(move |id| policy.resolve(id));
        Ok(Self {
            owner,
            manager: SuperAgentManager::new(graph.stores.work.clone(), scope, limit),
            current_grant,
        })
    }
}

#[cfg(test)]
mod dispatch_tests;

pub(crate) struct BoundOwnerWork {
    pub inbox: SuperAgentSessionInbox,
    scheduler: BoundScheduler,
    api: SuperAgentApi,
}

impl BoundOwnerWork {
    pub async fn bind(
        graph: &ManagerGraph,
        lock: &WorkspaceLock,
        router: &RouterRunHandle,
        shutdown: &ShutdownSignal,
    ) -> Result<Self> {
        ensure!(
            graph.process_manager.prior_processes_exited().await,
            "prior process exit unconfirmed"
        );
        let OwnerWork {
            owner,
            manager,
            current_grant,
        } = OwnerWork::prepare(graph, lock).await?;
        let intake = Intake::from_config(IntakeConfig {
            manager: manager.clone(),
            owner: owner.to_owned(),
            workspace: graph.workspace.root().to_owned(),
            current_grant: current_grant.clone(),
            limits: DEFAULT_LIMITS,
            attempt_limit: NonZeroU32::try_from(ATTEMPT_LIMIT)?,
            calls_per_attempt: NonZeroU32::try_from(u32::try_from(
                graph.config.agent.max_iterations,
            )?)?,
            retry_limit: RETRY_LIMIT,
        })?;
        let channel = graph
            .channels_registry
            .get(&ChannelType::owner())
            .context("missing owner channel")?;
        let build = router.cold.build_loop.clone();
        let recorder = router.cold.recorder.clone();
        let scheduler = WorkScheduler::new(WorkerConfig {
            manager,
            recovery: baybo_agent::recovery::TurnRecovery::new(
                graph.stores.trace.clone(),
                graph.turn_lifecycle.clone(),
            ),
            sessions: graph.session_manager.clone(),
            owner: owner.to_owned(),
            build_agent_loop: Arc::new(move |session| build(session, LlmPin::unpinned())),
            security: graph.security_gateway.clone(),
            build_span_recorder: Arc::new(move |id| recorder(id, owner)),
            current_grant,
            read_material: Some(owner_material_reader(intake.clone())),
        })
        .bind(
            &shutdown.cancellation_token(),
            graph.mcp_runtime.policy_ready(),
        );
        let inbox = scheduler
            .subscribe_session(
                &graph.stores.events,
                &intake,
                graph.supervisor.clone(),
                router.spawn.clone(),
                channel,
            )
            .await?;
        let stop = scheduler.control();
        let dispatch = scheduler.control();
        let api = SuperAgentApi {
            intake,
            dispatch: Arc::new(move |change| {
                if let Some(change) = change {
                    dispatch.set_dispatch_enabled(!change.paused);
                }
                WorkDispatchStatus {
                    paused: dispatch.dispatch_paused(),
                    enabled: dispatch.dispatch_enabled(),
                    pending_exits: dispatch
                        .pending_exits()
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                }
            }),
            stop: Arc::new(move |owner, id, budget| {
                let control = stop.clone();
                Box::pin(async move { control.stop(owner, id, budget).await })
            }),
        };
        Ok(Self {
            inbox,
            scheduler,
            api,
        })
    }

    pub fn start(self) -> (SuperAgentApi, RunningScheduler) {
        #[cfg(test)]
        dispatch_tests::seed(&self);
        tracing::info!(scope = %self.api.intake.scope().0, active_limit = OWNER_WORK_SLOTS, "starting owner Work scheduler");
        (self.api, self.scheduler.start(Some(self.inbox)))
    }
}

fn owner_scope(instance: Uuid, owner: &str) -> EventScope {
    EventScope(format!("super-agent/{instance}/{owner}"))
}

struct OwnerPolicy {
    owner: &'static str,
    bindings: AppliedBindings,
    fixed: [u8; 32],
    tools_ready: watch::Receiver<bool>,
    scope: EventScope,
    workspace: PathBuf,
    native: bool,
    channels: Arc<ChannelRegistry>,
    permission: Arc<LivePermissionMode>,
    tools: Arc<ToolRegistry>,
}

impl OwnerPolicy {
    fn fixed_policy(config: &BayboConfig, sandbox: Option<String>) -> serde_json::Result<[u8; 32]> {
        serde_json::to_value((
            &config.memory,
            config.security.leak_detection_enabled,
            sandbox,
            config.agent.max_subagent_depth,
            config.agent.max_subagents_per_root,
            config.skills.risk_check,
        ))
        .and_then(policy_digest)
    }

    fn resolve(&self, id: WorkId) -> GrantResult<Grant> {
        // Keep MCP registration changes outside this policy snapshot.
        let ready = self.tools_ready.borrow();
        if !*ready {
            return Err(GrantError::Unavailable);
        }
        let channel = ChannelType::owner();
        let profile = AgentProfileId::builtin();
        let basis = format!("{}/agent/{profile}/work/{id}/v1", self.scope.0);
        if !self.native
            || !self.workspace.is_absolute()
            || !self
                .channels
                .get(&channel)
                .is_some_and(|c| c.kind().is_subscribed())
        {
            return Err(GrantError::Denied(GrantDenial::Revoked));
        }
        let revision = self.revision().ok_or(GrantError::Unavailable)?;
        Ok(Grant {
            agent: AgentGrant {
                owner: self.owner.to_owned(),
                profile,
                channel,
                workspace: self.workspace.clone(),
                basis,
                access: WorkAccess::Inherit,
            },
            revision,
            expires_at: Utc::now() + GRANT_LIFETIME,
            project_run: None,
            private_draft: true,
        })
    }

    fn revision(&self) -> Option<u64> {
        let bindings = self.bindings.0.try_read()?;
        let mut hash = Sha256::new();
        hash.update((*bindings)?);
        hash.update(self.fixed);
        hash.update(self.tools.policy_digest()?);
        hash.update([self.permission.get() as u8]);
        let digest = hash.finalize();
        let mut bytes = [0; size_of::<u64>()];
        bytes.copy_from_slice(&digest[..size_of::<u64>()]);
        Some(u64::from_be_bytes(bytes).max(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use baybo_channels::{Channel, ChannelKind};
    use baybo_super_agent::authorized;
    use baybo_tools::builtin::PermissionMode;

    fn policy(instance: Uuid) -> OwnerPolicy {
        OwnerPolicy {
            owner: OWNER_USER_ID,
            bindings: AppliedBindings::new(&BayboConfig::default()),
            fixed: OwnerPolicy::fixed_policy(&BayboConfig::default(), None).unwrap(),
            tools_ready: watch::channel(true).1,
            scope: owner_scope(instance, OWNER_USER_ID),
            workspace: "/workspace".into(),
            native: true,
            channels: Arc::new(ChannelRegistry::new()),
            permission: Arc::new(LivePermissionMode::new(PermissionMode::Manual)),
            tools: Arc::new(ToolRegistry::new()),
        }
    }

    #[test]
    fn restart_cannot_expand_the_accepted_tool_policy() {
        let instance = Uuid::new_v4();
        let id = WorkId::new();
        let mut config = BayboConfig::default();
        config.agent.max_subagent_depth = 0;
        config.agent.max_subagents_per_root = 1;
        let restart = |config: &BayboConfig| {
            let mut live = policy(instance);
            live.channels
                .install(Arc::new(Channel::new(
                    ChannelType::owner(),
                    ChannelKind::Subscribed,
                    None,
                )))
                .unwrap();
            live.fixed = OwnerPolicy::fixed_policy(config, None).unwrap();
            live.resolve(id).unwrap()
        };
        let frozen = restart(&config);
        assert!(authorized(&frozen, &restart(&config), Utc::now()));
        let mut depth = config.clone();
        depth.agent.max_subagent_depth = 1;
        let mut fanout = config.clone();
        fanout.agent.max_subagents_per_root = 2;
        let mut skills = config;
        skills.skills.risk_check = baybo_config::RiskCheckConfig::Off;
        for expanded in [depth, fanout, skills] {
            assert!(!authorized(&frozen, &restart(&expanded), Utc::now()));
        }
    }

    #[test]
    fn authority_is_work_scoped_rebuilt_on_restart_and_tracks_live_policy() {
        let instance = Uuid::new_v4();
        let id = WorkId::new();
        let mut live = policy(instance);
        let current = |p: &OwnerPolicy| p.resolve(id).unwrap();
        assert_eq!(
            live.resolve(id),
            Err(GrantError::Denied(GrantDenial::Revoked))
        );
        live.channels
            .install(Arc::new(Channel::new(
                ChannelType::owner(),
                ChannelKind::Subscribed,
                None,
            )))
            .unwrap();
        let (ready, tools_ready) = watch::channel(false);
        live.tools_ready = tools_ready;
        assert_eq!(live.resolve(id), Err(GrantError::Unavailable));
        ready.send(true).unwrap();
        let accepted = current(&live);
        assert_eq!(accepted.agent.owner, live.owner);
        assert_eq!(accepted.agent.access, WorkAccess::Inherit);
        assert!(accepted.project_run.is_none());
        live.bindings.commit(&BayboConfig::default(), || {
            assert_eq!(live.resolve(id), Err(GrantError::Unavailable));
        });
        assert!(authorized(&accepted, &current(&live), Utc::now()));
        let permits = |grant: Grant| authorized(&accepted, &grant, Utc::now());
        let mut restarted = policy(instance);
        restarted.channels = live.channels.clone();
        assert!(permits(current(&restarted)));
        assert!(!permits(live.resolve(WorkId::new()).unwrap()));
        let mut changed = BayboConfig::default();
        changed.web_search.enabled = true;
        restarted.bindings.commit(&changed, || {});
        assert!(!permits(current(&restarted)));
        restarted.bindings.commit(&BayboConfig::default(), || {});
        assert!(permits(current(&restarted)));
        assert!(!authorized(&accepted, &current(&live), accepted.expires_at));
        restarted.scope = owner_scope(Uuid::new_v4(), OWNER_USER_ID);
        assert!(!permits(current(&restarted)));
        live.permission.set(PermissionMode::Free);
        assert!(!permits(current(&live)));
        live.permission.set(PermissionMode::Manual);
        live.native = false;
        assert_eq!(
            live.resolve(id),
            Err(GrantError::Denied(GrantDenial::Revoked))
        );
    }
}
