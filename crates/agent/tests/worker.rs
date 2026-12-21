use std::{num::NonZeroU32, path::Path, sync::Arc, time::Duration};

use baybo_agent::runtime::worker::{Delivery, Material, MaterialReader, Worker, WorkerConfig};
use baybo_agent::{
    AgentLoop, AgentSupervisor, BackgroundJobManager, ToolExecutor, agent_loop::AgentLoopConfig,
};
use baybo_agent::{LlmClientPool, LlmPoolHandle, SecurityGateway, SessionManager};
use baybo_context::{ContextManager, ContextManagerConfig, HeuristicTokenizer};
use baybo_cost::{CostManager, cost_hooks};
use baybo_human_ask::{AskCore, AskQueues, HumanAskManager, HumanAskManagerConfig, PolicyDenyGate};
use baybo_llm::{BillableLlm, LlmResponse, ToolCallInfo, test_support::StubLlm};
use baybo_model::event_log::{EventFact, EventScope};
use baybo_model::{
    ChatMessage, ContentBlock, EventId, IssueEventId, IssueId, IssueRunId, LlmEntryName, ProjectId,
    SessionId, TriggerSource, WorkId,
};
use baybo_security::{EncryptionKey, LeakDetector, SecretVault, test_support::MemorySecretStore};
use baybo_storage::Store;
use baybo_store::project::{IssueRunOutcome, IssueRunSettled};
use baybo_super_agent::*;
use baybo_tools::{
    ChannelGates, ToolRegistry,
    builtin::{DefaultToolsConfig, LivePermissionMode, PermissionMode},
};
use baybo_trace::SpanRecorder;
use baybo_turn::{TurnError, TurnIdle, TurnInputKind, TurnOutput};
use baybo_workspace::WorkspacePaths;
use chrono::Utc;
use parking_lot::RwLock;
use serde_json::json;
use tempfile::tempdir;

const WAIT: Duration = Duration::from_secs(2);
const OWNER: &str = "owner";
const PRIVATE: &str = "draft for owner only";
const MATERIAL: &str = "scoped material";
fn grant() -> Grant {
    Grant {
        agent: None,
        revision: 1,
        expires_at: Utc::now() + chrono::Duration::days(1),
        project_run: Some(IssueRunId::from("watch")),
        private_draft: true,
    }
}

fn pool(stub: &Arc<StubLlm>, cost: &Arc<CostManager>) -> Arc<LlmClientPool> {
    let llm = BillableLlm::new(stub.clone(), cost_hooks(cost));
    let name = LlmEntryName::from("test");
    Arc::new(LlmClientPool::new([(name.clone(), llm)].into(), name).unwrap())
}

struct Fixture {
    store: Store,
    paths: WorkspacePaths,
    permission: Arc<LivePermissionMode>,
    memory: Option<Arc<dyn baybo_memory::Memory>>,
    calls: u32,
    delegated: Arc<baybo_tools::test_support::RecordingTool>,
    skills: Arc<baybo_skills::SkillRegistry>,
    sessions: Arc<SessionManager>,
    manager: SuperAgentManager,
    turns: Arc<baybo_turn::TurnLifecycle>,
    policy: Arc<RwLock<Grant>>,
    stub: Arc<StubLlm>,
    models: LlmPoolHandle,
    cost: Arc<CostManager>,
}

impl Fixture {
    async fn open(path: &Path) -> Self {
        let store = Store::open(path).await.unwrap();
        let cost = CostManager::new(store.cost.clone(), Default::default(), Default::default());
        let stub = Arc::new(StubLlm::new());
        let paths = WorkspacePaths::new(path.parent().unwrap().to_path_buf());
        std::fs::create_dir_all(paths.work_dir()).unwrap();
        Self {
            paths,
            memory: None,
            calls: 12,
            skills: Arc::new(baybo_skills::SkillRegistry::new()),
            delegated: Arc::new(baybo_tools::test_support::RecordingTool::new("mail/send")),
            permission: Arc::new(LivePermissionMode::new(PermissionMode::Free)),
            sessions: Arc::new(SessionManager::new(
                store.session.clone(),
                store.session_folder.clone(),
            )),
            manager: SuperAgentManager::new(
                store.work.clone(),
                EventScope(OWNER.into()),
                NonZeroU32::MIN,
            ),
            turns: Arc::new(baybo_turn::TurnLifecycle::new(store.turn.clone())),
            policy: Arc::new(RwLock::new(grant())),
            models: Arc::new(RwLock::new(pool(&stub, &cost))),
            store,
            cost,
            stub,
        }
    }

    fn config(&self, read: MaterialReader) -> WorkerConfig {
        self.config_with_tools(read, |_| {})
    }

    fn config_with_tools(
        &self,
        read: MaterialReader,
        configure: impl FnOnce(&mut ToolRegistry),
    ) -> WorkerConfig {
        let policy = self.policy.clone();
        let trace = self.store.trace.clone();
        let security = Arc::new(SecurityGateway::new(
            Arc::new(LeakDetector::new()),
            Arc::new(SecretVault::new(
                EncryptionKey::new(vec![1; 32]).unwrap(),
                Arc::new(MemorySecretStore::new()),
            )),
        ));
        let mut registry = ToolRegistry::with_defaults(DefaultToolsConfig {
            workspace_paths: self.paths.clone(),
            blob_store: self.store.blob.clone(),
            process_manager: baybo_process::ProcessManager::transient(),
            proxy: None,
            permission: self.permission.clone(),
            builtin_memory: false,
        });
        let profiles = Arc::new(baybo_subagent::SubagentRegistry::new());
        profiles.register_builtins();
        let limiter = Arc::new(baybo_subagent::FanOutLimiter::new());
        let slot = Arc::new(std::sync::OnceLock::new());
        let (tool, manifest) =
            baybo_subagent::tool::make(baybo_subagent::tool::SpawnSubagentToolConfig {
                spawner: slot.clone(),
                registry: profiles.clone(),
                sessions: self.sessions.clone(),
                dispatch_limiter: limiter.clone(),
                max_depth: 2,
                max_subagents_per_root: 3,
            });
        registry.register(tool, manifest);
        registry.register_dynamic_deferred(
            "mail",
            self.delegated.clone(),
            self.delegated.manifest(),
        );
        let skills = self.skills.clone();
        let (tool, manifest) =
            baybo_skills::build_skill_tool(skills.clone(), Arc::new(baybo_skills::AlwaysPass));
        registry.register(tool, manifest);
        configure(&mut registry);
        let registry = Arc::new(registry);
        let core = Arc::new(AskCore::new(self.store.human_ask.clone()));
        let asks = Arc::new(HumanAskManager::from_config(HumanAskManagerConfig {
            core: core.clone(),
            queues: AskQueues::new(),
            resume_sink: Arc::new(baybo_human_ask::test_support::NoResume),
        }));
        let supervisor = AgentSupervisor::new(
            tokio::sync::mpsc::channel(16).0,
            asks.clone(),
            Default::default(),
            baybo_agent::recovery::TurnRecovery::new(trace.clone(), self.turns.clone()),
        );
        let jobs = Arc::new(BackgroundJobManager::new(
            supervisor.clone(),
            self.sessions.clone(),
        ));
        let executor = Arc::new(ToolExecutor::new(
            registry.clone(),
            ChannelGates::new(),
            security.clone(),
            self.paths.work_dir(),
            self.paths.clone(),
            None,
            None,
            Some(Arc::new(baybo_agent::SessionTranscriptReader::new(
                self.sessions.clone(),
                self.paths.clone(),
            ))),
            Some(jobs.clone()),
            Some(jobs),
            None,
            Arc::new(PolicyDenyGate::new(core)),
        ));
        let models = self.models.clone();
        let workspace = Arc::new(self.paths.clone());
        let sessions = self.sessions.clone();
        let tasks = self.store.task.clone();
        let memory = self.memory.clone();
        let config = WorkerConfig {
            manager: self.manager.clone(),
            turns: self.turns.clone(),
            sessions: self.sessions.clone(),
            owner: OWNER.into(),
            security: security.clone(),
            build: Arc::new(move |session| {
                AgentLoop::from_config(AgentLoopConfig {
                    llm_pool: models.clone(),
                    initial_llm: None,
                    initial_model: None,
                    initial_effort: None,
                    tool_registry: registry.clone(),
                    tool_executor: executor.clone(),
                    context_manager: ContextManager::from_config(ContextManagerConfig {
                        tokenizer: Arc::new(HeuristicTokenizer),
                        workspace: workspace.clone(),
                        agent: session.state.agent_id.clone(),
                        keep_recent: 50,
                        compression_threshold: 0.95,
                        max_active_tokens: 0,
                        skill_registry: skills.clone(),
                        channel: session.channel.clone(),
                        shape: baybo_context::prompts::soul::PromptShape::for_trigger(
                            &session.trigger,
                        ),
                        session_id: session.id.clone(),
                        sessions: sessions.clone(),
                        subagent_profile: session
                            .state
                            .subagent_type
                            .clone()
                            .map(|name| (profiles.clone(), name)),
                        builtin_memory: false,
                        deferred_tool_servers: vec![],
                    }),
                    max_iterations: 20,
                    security_gateway: security.clone(),
                    sessions: Some(sessions.clone()),
                    memory: memory.clone(),
                    task_store: tasks.clone(),
                    title_sink: None,
                    asks: asks.clone(),
                })
            }),
            recorder: Arc::new(move |id| {
                SpanRecorder::new(id.clone(), OWNER.into(), trace.clone(), Default::default())
            }),
            policy: Arc::new(move |_| policy.read().clone()),
            read,
        };
        let build = Arc::downgrade(&config.build);
        let recorder = config.recorder.clone();
        let sessions = self.sessions.clone();
        let turns = self.turns.clone();
        let workspace = Arc::new(self.paths.clone());
        let ledger = baybo_cron::CronDeliveryLedger::new(self.store.cron.clone());
        let children = baybo_agent::runtime::subagent_spawner::ActorSubagentSpawner::from_config(
            baybo_agent::runtime::subagent_spawner::SubagentSpawnerConfig {
                session_manager: sessions.clone(),
                dispatch_limiter: limiter,
                cost_manager: self.cost.clone(),
                turn_lifecycle: turns.clone(),
                actor_root_token: supervisor.root_token(),
                external_agents: Arc::new(baybo_agent::external_agent::ExternalAgentRegistry::new()),
                llm_pool: self.models.clone(),
                workspace_paths: workspace.clone(),
                actor_spawner: Arc::new(move |session, _, registry, response_tx, actor_token| {
                    let resources = baybo_agent::state::VolatileResources {
                        agent_loop: build.upgrade().unwrap()(&session),
                        response_tx,
                        turn_lifecycle: turns.clone(),
                        span_recorder: Arc::new(recorder(&session.id)),
                        actor_token,
                        supervisor: registry,
                        session_manager: sessions.clone(),
                        cron_ledger: ledger.clone(),
                        workspace: workspace.clone(),
                    };
                    let actor = baybo_agent::actor::AgentActor::from_parts(
                        baybo_agent::state::DurableActorState::new(session),
                        resources,
                    );
                    supervisor.spawn_actor(actor, 16)
                }),
            },
        );
        assert!(slot.set(Arc::new(children)).is_ok());
        config
    }

    fn worker_with(&self, read: MaterialReader) -> Worker {
        Worker::from_config(self.config(read))
    }

    fn worker(&self) -> Worker {
        self.worker_with(Arc::new(|_, _| Box::pin(async { Some(MATERIAL.into()) })))
    }

    async fn has_effect(&self, request: &ExecutionRequest) -> bool {
        self.store
            .work
            .load(&EventScope(OWNER.into()), request.work_id)
            .await
            .unwrap()
            .unwrap()
            .effect_turn
            == Some(request.attempt.turn_id)
    }

    async fn source(&self) -> EventId {
        let key = WorkId::new().to_string();
        self.store
            .events
            .publish_for_test(EventFact {
                scope: EventScope(OWNER.into()),
                dedup_key: key.clone(),
                cause: None,
                occurred_at: Utc::now(),
                event: IssueRunSettled {
                    project_id: ProjectId::parse("demo").unwrap(),
                    issue_id: IssueId::from("item"),
                    run_id: IssueRunId::from("watch"),
                    timeline_id: IssueEventId::from(key),
                    outcome: IssueRunOutcome::Failed,
                },
            })
            .await
            .unwrap()
            .id
    }

    async fn claim(&self) -> ExecutionRequest {
        let id = WorkId::new();
        let policy = self.policy.read().clone();
        self.manager
            .create(
                id,
                WorkSpec {
                    goal: self.source().await,
                    required: Deliverable::PrivateDraft,
                    grant: policy.clone(),
                    home: SessionId::from("home"),
                    notify: true,
                    attempt_limit: 3,
                    calls_per_attempt: NonZeroU32::new(if policy.agent.is_some() {
                        self.calls
                    } else {
                        1
                    })
                    .unwrap(),
                    retry_limit: 1,
                },
                Utc::now(),
            )
            .await
            .unwrap();
        self.manager
            .claim(id, &policy, Utc::now())
            .await
            .unwrap()
            .unwrap()
    }
}

fn ready(req: &ExecutionRequest) -> serde_json::Value {
    json!({"version":OUTPUT_VERSION, "report": WorkerReport {
        version: REPORT_VERSION, work_id: req.work_id, session_id: req.session_id.clone(),
        attempt: req.attempt, grant_revision: req.grant.revision,
        outcome: Outcome::Ready{result:req.attempt.turn_id,deliverable:req.required},
    }, "body": PRIVATE})
}

fn reply(value: serde_json::Value) -> LlmResponse {
    LlmResponse {
        content: value.to_string(),
        content_blocks: vec![],
        tool_calls: vec![],
        usage: Default::default(),
        thinking: Some("private thinking".into()),
    }
}

#[tokio::test]
async fn one_billed_call_then_reconcile_from_the_same_turn_after_restart() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let req = {
        let db = Fixture::open(&path).await;
        let req = db.claim().await;
        let worker = db.worker();
        db.stub.push_response(reply(ready(&req)));
        let (a, b) = tokio::join!(worker.deliver(&req), worker.deliver(&req));
        let deliveries = [a.unwrap(), b.unwrap()];
        assert_eq!(
            deliveries
                .iter()
                .filter(|d| **d == Delivery::Executed)
                .count(),
            1
        );
        assert_eq!(db.stub.captured_requests().len(), 1);
        db.cost.drain().await;
        assert_eq!(db.cost.metrics().recorded(), 1);
        let cost = db
            .store
            .cost
            .query_turn(&req.attempt.turn_id)
            .await
            .unwrap();
        assert_eq!(cost.record_count, 1);
        assert_eq!(cost.total_cost_usd, baybo_model::MicroUsd::ZERO);
        let spans = db
            .store
            .trace
            .list_spans_by_turn(&req.attempt.turn_id)
            .await
            .unwrap();
        assert_eq!(spans.len(), 1);
        for sensitive in [MATERIAL, PRIVATE, "private thinking"] {
            assert!(!spans[0].data.contains(sensitive));
        }
        assert!(worker.result(req.work_id).await.is_err());
        req
    };
    let db = Fixture::open(&path).await;
    let worker = db.worker();
    let restored = db.manager.running_request(req.work_id).await.unwrap();
    assert_eq!(restored, req);
    let turn = db.turns.get(&req.attempt.turn_id).await.unwrap().unwrap();
    assert!(turn.matches_spec(&req.turn_spec()));
    assert_eq!(turn.input_kind(), TurnInputKind::SuperAgentRun);
    assert!(turn.into_public().final_result.is_none());
    assert_eq!(worker.deliver(&restored).await.unwrap(), Delivery::Terminal);
    let mut conflict = req.clone();
    conflict.call_limit = NonZeroU32::new(2).unwrap();
    assert!(matches!(
        worker
            .deliver(&conflict)
            .await
            .unwrap_err()
            .downcast_ref::<TurnError>(),
        Some(TurnError::IdentityConflict(_))
    ));
    assert!(worker.settle(&conflict, WAIT).await.is_err());
    assert_eq!(
        worker.settle(&req, WAIT).await.unwrap(),
        Some(Settlement::Applied(Decision::Completed))
    );
    assert_eq!(
        worker.settle(&req, WAIT).await.unwrap(),
        Some(Settlement::Duplicate(Decision::Completed))
    );
    assert_eq!(worker.result(req.work_id).await.unwrap(), PRIVATE);
    db.policy.write().private_draft = false;
    assert!(worker.result(req.work_id).await.is_err());
    assert!(db.stub.captured_requests().is_empty());
}

#[tokio::test]
async fn stop_fences_late_delivery_and_keeps_the_slot_while_a_scope_is_live() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    let worker = db.worker();
    let req = db.claim().await;
    assert_eq!(
        worker.stop(req.work_id, WAIT).await.unwrap(),
        Some(TurnIdle::Exited)
    );
    assert_eq!(worker.deliver(&req).await.unwrap(), Delivery::Terminal);
    let req = db.claim().await;
    let baybo_turn::TurnStart::Started(guard) = db
        .turns
        .begin_turn(req.attempt.turn_id, req.turn_spec(), &Default::default())
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(worker.deliver(&req).await.unwrap(), Delivery::Active);
    assert_eq!(
        worker
            .stop(req.work_id, Duration::from_millis(10))
            .await
            .unwrap(),
        Some(TurnIdle::TimedOut)
    );
    assert!(matches!(
        db.manager.snapshot(req.work_id).await.unwrap().state,
        WorkState::Stopping { .. }
    ));
    drop(guard);
    assert_eq!(
        worker.stop(req.work_id, WAIT).await.unwrap(),
        Some(TurnIdle::Exited)
    );
    assert_eq!(
        db.manager.snapshot(req.work_id).await.unwrap().state,
        WorkState::Cancelled
    );
    assert!(db.stub.captured_requests().is_empty());
}

#[tokio::test]
async fn forged_material_and_revocation_cannot_reach_inference() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    let req = db.claim().await;
    let mut forged = req.clone();
    forged.inputs[0].source_event_id = db.source().await;
    let policy = db.policy.clone();
    let (id, goal) = (req.work_id, req.goal);
    let worker = db.worker_with(Arc::new(move |work, object| {
        assert_eq!(work, id);
        assert_eq!(object, Material::Input(goal));
        policy.write().revision += 1;
        Box::pin(async { Some(MATERIAL.into()) })
    }));
    assert!(worker.deliver(&forged).await.is_err());
    assert!(db.turns.get(&req.attempt.turn_id).await.unwrap().is_none());
    assert!(worker.deliver(&req).await.is_err());
    assert_eq!(
        worker.settle(&req, WAIT).await.unwrap(),
        Some(Settlement::Applied(Decision::Failed(Failure::Permission)))
    );
    assert!(db.stub.captured_requests().is_empty());
}

#[tokio::test]
async fn need_input_ends_execution_and_reload_never_imports_compacted_context_or_runs_tools() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    let req = db.claim().await;
    let worker = db.worker();
    let mut ask = ready(&req);
    ask["report"]["outcome"] = json!(Outcome::NeedInput {
        question: Question::Material
    });
    ask["body"] = json!(null);
    db.stub.push_response(reply(ask));
    worker.deliver(&req).await.unwrap();
    assert_eq!(
        worker.settle(&req, WAIT).await.unwrap(),
        Some(Settlement::Applied(Decision::WaitingUser))
    );
    let root = db.sessions.get(&req.session_id).await.unwrap().unwrap();
    assert_eq!(
        root.trigger,
        TriggerSource::SuperAgentWork {
            work_id: req.work_id
        }
    );
    assert!(root.can_host_background_jobs() && !root.trigger.can_pin_its_own_llm());
    assert!(
        db.sessions
            .get_or_create(&root.id, root.user.clone(), root.channel.clone())
            .await
            .is_err()
    );
    assert!(
        db.sessions
            .set_last_model(&root.id, Some("other"))
            .await
            .is_err()
    );
    let foreign = ChatMessage::user(vec![ContentBlock::Text("foreign transcript".into())]);
    db.store
        .session
        .append_session_message(&root.id, &foreign)
        .await
        .unwrap();
    db.store
        .session
        .apply_session_compaction(&root.id, &[foreign])
        .await
        .unwrap();
    assert!(db.sessions.transcript_from(&root.id, 0).await.is_err());
    assert!(
        db.store
            .session
            .dream_candidates(chrono::DateTime::UNIX_EPOCH, Utc::now())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        db.store
            .message_search
            .search_messages(
                "foreign",
                &baybo_store::SearchScope {
                    session: Some(root.id.clone()),
                    include_hidden: true,
                    include_archived: true,
                    include_cron_workspaces: true,
                    ..Default::default()
                },
                10
            )
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        db.sessions
            .worker_root(&root.id, WorkId::new(), OWNER)
            .await
            .is_err()
    );
    let new_model = Arc::new(StubLlm::new());
    *db.models.write() = pool(&new_model, &db.cost);
    db.manager
        .answer(
            req.work_id,
            req.attempt.attempt_id,
            db.source().await,
            Utc::now(),
        )
        .await
        .unwrap();
    let next = db
        .manager
        .claim(req.work_id, &grant(), Utc::now())
        .await
        .unwrap()
        .unwrap();
    let mut response = reply(ready(&next));
    for name in [
        "Read",
        "Bash",
        "mcp__mail",
        "spawn_subagent",
        "MemoryWrite",
        "Notify",
    ] {
        response.tool_calls.push(ToolCallInfo {
            id: name.to_string(),
            name: name.into(),
            arguments: json!({"background":true}),
            signature: None,
        });
    }
    new_model.push_response(response);
    worker.deliver(&next).await.unwrap();
    let calls = new_model.captured_requests();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].tools.is_empty());
    let brief = serde_json::to_string(&calls[0].messages).unwrap();
    assert!(!brief.contains("foreign transcript"));
    assert!(brief.contains(MATERIAL));
    assert_eq!(
        worker.settle(&next, WAIT).await.unwrap(),
        Some(Settlement::Applied(Decision::Failed(Failure::Blocked)))
    );
    assert!(worker.result(req.work_id).await.is_err());
}

#[tokio::test]
async fn a_corrupt_persisted_result_is_never_a_completion() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    let worker = db.worker();
    for mutator in [
        "empty",
        "version",
        "identity",
        "extra",
        "range",
        "type",
        "verification",
        "wrong_run",
    ] {
        let req = db.claim().await;
        let mut value = ready(&req);
        match mutator {
            "empty" => value["body"] = json!(" "),
            "version" => value["version"] = json!(99),
            "identity" => value["report"]["work_id"] = json!(WorkId::new()),
            "extra" => value["report"]["retry_safe"] = json!(true),
            "verification" => {
                value["body"] = json!(null);
                value["report"]["outcome"] = json!(Outcome::NeedInput {
                    question: Question::VerifyEffects
                });
            }
            "wrong_run" => {
                value["body"] = json!(null);
                value["report"]["outcome"] = json!(Outcome::Wait {
                    run_id: IssueRunId::from("other")
                });
            }
            "range" => value["report"]["attempt"]["through_seq"] = json!(99),
            _ => value["report"]["outcome"]["deliverable"] = json!("Summary"),
        }
        let turn = req.attempt.turn_id;
        let baybo_turn::TurnStart::Started(guard) = db
            .turns
            .begin_turn(turn, req.turn_spec(), &Default::default())
            .await
            .unwrap()
        else {
            panic!()
        };
        db.turns
            .complete(&turn, TurnOutput::Structured { value })
            .await
            .unwrap();
        drop(guard);
        assert_eq!(
            worker.settle(&req, WAIT).await.unwrap(),
            Some(Settlement::Applied(Decision::Failed(
                Failure::InvalidReport
            ))),
            "{mutator}"
        );
    }
    assert!(db.stub.captured_requests().is_empty());
}

#[tokio::test]
async fn stopping_interrupts_a_pending_read_and_redelivery_never_calls_the_model() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    let req = db.claim().await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let started = entered.clone();
    let worker = db.worker_with(Arc::new(move |_, _| {
        started.notify_one();
        Box::pin(std::future::pending())
    }));
    let stop = async {
        entered.notified().await;
        assert_eq!(worker.deliver(&req).await.unwrap(), Delivery::Active);
        assert!(worker.settle(&req, WAIT).await.unwrap().is_none());
        assert_eq!(
            worker.stop(req.work_id, WAIT).await.unwrap(),
            Some(TurnIdle::Exited)
        );
    };
    let (result, ()) = tokio::join!(worker.deliver(&req), stop);
    assert!(result.is_err());
    assert_eq!(worker.deliver(&req).await.unwrap(), Delivery::Terminal);
    assert_eq!(
        db.manager.snapshot(req.work_id).await.unwrap().state,
        WorkState::Cancelled
    );
    assert!(db.stub.captured_requests().is_empty());
}

#[tokio::test]
async fn wider_policy_cannot_add_a_project_and_late_input_keeps_the_draft_private() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    db.policy.write().project_run = None;
    let req = db.claim().await;
    db.policy.write().project_run = Some(IssueRunId::from("not-granted"));
    db.manager
        .assign(req.work_id, db.source().await, Utc::now())
        .await
        .unwrap();
    let goal = req.goal;
    let worker = db.worker_with(Arc::new(move |_, material| {
        assert_eq!(material, Material::Input(goal));
        Box::pin(async { Some(MATERIAL.into()) })
    }));
    db.stub.push_response(reply(ready(&req)));
    worker.deliver(&req).await.unwrap();
    assert_eq!(
        worker.settle(&req, WAIT).await.unwrap(),
        Some(Settlement::Applied(Decision::Queued))
    );
    assert!(worker.result(req.work_id).await.is_err());
    let state = db.manager.snapshot(req.work_id).await.unwrap();
    assert_eq!((state.consumed_seq, state.input_seq), (1, 2));
    assert_eq!(db.stub.captured_requests().len(), 1);
}

#[tokio::test]
async fn verification_precedes_the_batch_even_beyond_its_upper_bound() {
    for (added, evidence) in [(0, None), (0, Some("confirmed")), (63, Some("confirmed"))] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("db");
        let db = Fixture::open(&path).await;
        let first = db.claim().await;
        let id = first.work_id;
        for _ in 0..added {
            db.manager
                .assign(id, db.source().await, Utc::now())
                .await
                .unwrap();
        }
        db.manager
            .settle(
                id,
                first.attempt,
                Execution::UncertainEffects,
                &grant(),
                Utc::now(),
            )
            .await
            .unwrap();
        let answer = db.source().await;
        db.manager
            .answer(id, first.attempt.attempt_id, answer, Utc::now())
            .await
            .unwrap();
        let req = db
            .manager
            .claim(id, &grant(), Utc::now())
            .await
            .unwrap()
            .unwrap();
        let verification = req.verification.clone().unwrap();
        assert_eq!(verification.answer.source_event_id, answer);
        assert_eq!(
            verification.answer.input_seq > req.attempt.through_seq,
            added == 63
        );

        let worker = db.worker_with(Arc::new({
            let seen = std::sync::atomic::AtomicBool::new(false);
            move |work, object| {
                assert_eq!(work, id);
                let response = if !seen.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    assert_eq!(object, Material::Verification(verification.clone()));
                    evidence
                } else {
                    assert_ne!(object, Material::Input(answer));
                    assert!(evidence.is_some());
                    Some(MATERIAL)
                };
                Box::pin(async move { response.map(str::to_owned) })
            }
        }));
        db.stub.push_response(reply(ready(&req)));
        worker.deliver(&req).await.unwrap();
        let calls = db.stub.captured_requests();
        assert_eq!(calls.len(), usize::from(evidence.is_some()));
        if let Some(text) = evidence {
            assert!(
                serde_json::to_string(&calls[0].messages[1])
                    .unwrap()
                    .contains(text)
            );
        }
        drop(worker);
        drop(db);
        let db = Fixture::open(&path).await;
        let worker = db.worker();
        let mut forged = req.clone();
        forged.verification = None;
        assert!(worker.deliver(&forged).await.is_err());
        assert_eq!(worker.deliver(&req).await.unwrap(), Delivery::Terminal);
        let decision = match (evidence, added) {
            (None, _) => Decision::WaitingUser,
            (Some(_), 0) => Decision::Completed,
            _ => Decision::Queued,
        };
        assert_eq!(
            worker.settle(&req, WAIT).await.unwrap(),
            Some(Settlement::Applied(decision))
        );
        if decision == Decision::Completed {
            assert_eq!(worker.result(id).await.unwrap(), PRIVATE);
        } else if evidence.is_none() {
            let snapshot = db.manager.snapshot(id).await.unwrap();
            assert_eq!(snapshot.consumed_seq, 0);
            assert!(matches!(
                snapshot.state,
                WorkState::WaitingUser {
                    question: Question::VerifyEffects,
                    ..
                }
            ));
        }
        assert!(db.stub.captured_requests().is_empty());
    }
}

impl Fixture {
    fn authorize(&self, access: WorkAccess) {
        self.policy.write().agent = Some(AgentGrant {
            owner: OWNER.into(),
            profile: baybo_model::AgentProfileId::builtin(),
            channel: baybo_model::ChannelType::tui(),
            workspace: self.paths.root().to_owned(),
            basis: "profile-policy-v1".into(),
            access,
        });
    }

    fn tool(&self, name: &str, arguments: serde_json::Value) {
        self.stub.push_response(LlmResponse {
            content: String::new(),
            thinking: None,
            content_blocks: Vec::new(),
            tool_calls: vec![ToolCallInfo {
                id: name.to_string(),
                name: name.into(),
                arguments,
                signature: None,
            }],
            usage: Default::default(),
        });
    }
}

#[tokio::test]
async fn ordinary_agent_and_unrestricted_worker_read_edit_test_and_revise() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    db.authorize(Default::default());
    let req = db.claim().await;
    let path = db.paths.work_dir().join("answer.txt");
    let tested = db.paths.work_dir().join("tested.txt");
    for ordinary in [true, false] {
        std::fs::write(&path, "initial").unwrap();
        std::fs::write(&tested, "").unwrap();
        db.tool("Read", json!({"file_path":path}));
        db.tool(
            "Edit",
            json!({"file_path":path,"old_string":"initial","new_string":"intermediate"}),
        );
        db.tool("Bash", json!({"command":format!("grep intermediate '{}' > '{}'",path.display(),tested.display())}));
        db.tool("Read", json!({"file_path":path}));
        db.tool(
            "Edit",
            json!({"file_path":path,"old_string":"intermediate","new_string":"final"}),
        );
        db.stub.push_response(reply(ready(&req)));
        let config = db.config(Arc::new(|_, _| Box::pin(async { Some(MATERIAL.into()) })));
        if ordinary {
            let channel = baybo_model::ChannelType::tui();
            let user = baybo_model::User {
                id: OWNER.into(),
                name: None,
                channel: channel.clone(),
            };
            let mut session = db.sessions.create_session(user, channel).await.unwrap();
            let mut agent = (config.build)(&session);
            let content = vec![ContentBlock::Text(MATERIAL.into())];
            db.sessions
                .append_session_message(&session.id, &ChatMessage::user(content.clone()))
                .await
                .unwrap();
            agent.restore_transcript_from_store().await;
            let recorder = Arc::new((config.recorder)(&session.id));
            Box::pin(agent.run(
                &mut session,
                baybo_turn::TurnInput::UserChat(baybo_turn::ContentInput { content }),
                &db.turns,
                &recorder,
                None,
                None,
                baybo_tools::TurnTokens {
                    turn: Default::default(),
                    release: Default::default(),
                },
                None,
                None,
            ))
            .await
            .unwrap();
        } else {
            let worker = Worker::from_config(config);
            worker.deliver(&req).await.unwrap();
            assert_eq!(worker.deliver(&req).await.unwrap(), Delivery::Terminal);
            assert_eq!(
                worker.settle(&req, WAIT).await.unwrap(),
                Some(Settlement::Applied(Decision::Completed))
            );
            assert_eq!(worker.result(req.work_id).await.unwrap(), PRIVATE);
        }
        assert_eq!(
            std::fs::read_to_string(&tested).unwrap(),
            "intermediate\n",
            "ordinary={ordinary}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "final");
    }
    let calls = db.stub.captured_requests();
    assert_eq!(calls.len(), 12);
    let names = |index: usize| {
        calls[index]
            .tools
            .iter()
            .map(|t| t.name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(0), names(6));
    assert!(names(6).iter().any(|t| t == "Bash"));
    assert!(db.has_effect(&req).await);
}

#[tokio::test]
async fn scoped_read_pins_the_file_and_denies_other_adapters_even_with_free_permission() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    db.authorize(WorkAccess::ReadOnly);
    let path = db.paths.work_dir().join("note");
    let outside = dir.path().join("other");
    let link = db.paths.work_dir().join("link");
    std::fs::write(&path, "allowed-contents").unwrap();
    std::fs::write(&outside, "forbidden-contents").unwrap();
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    let worker = db.worker();
    let req = db.claim().await;
    db.tool("Read", json!({"file_path":path}));
    db.stub.push_response(reply(ready(&req)));
    worker.deliver(&req).await.unwrap();
    assert_eq!(
        worker.settle(&req, WAIT).await.unwrap(),
        Some(Settlement::Applied(Decision::Completed))
    );
    let requests = db.stub.captured_requests();
    assert_eq!(requests[0].tools.len(), 1);
    assert_eq!(requests[0].tools[0].name, "Read");
    assert!(
        serde_json::to_string(&requests[1].messages)
            .unwrap()
            .contains("allowed-contents")
    );
    for (tool, args) in [
        ("Write", json!({"file_path":path,"content":"changed"})),
        (
            "Edit",
            json!({"file_path":path,"old_string":"allowed-contents","new_string":"changed"}),
        ),
        (
            "Bash",
            json!({"command":format!("echo denied > '{}'",path.display())}),
        ),
        (
            "ToolInvoke",
            json!({"name":"Write","params":{"file_path":path,"content":"changed"}}),
        ),
        (
            "ToolInvoke",
            json!({"name":"mail/send","params":{"to":"other"}}),
        ),
        (
            baybo_model::SPAWN_SUBAGENT_TOOL_NAME,
            json!({"prompt":"write","background":true}),
        ),
        ("Read", json!({"file_path":outside})),
        ("Read", json!({"file_path":link})),
        (
            "Read",
            json!({"file_path":db.paths.work_dir().join("../other")}),
        ),
    ] {
        let req = db.claim().await;
        db.tool(tool, args);
        worker.deliver(&req).await.unwrap();
        assert_eq!(
            worker.settle(&req, WAIT).await.unwrap(),
            Some(Settlement::Applied(Decision::Failed(Failure::Blocked))),
            "{tool}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "allowed-contents");
        assert!(!db.has_effect(&req).await);
    }
}

#[tokio::test]
async fn replacing_read_by_name_does_not_grant_the_adapter_scoped_access() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    let replacement = Arc::new(baybo_tools::test_support::RecordingTool::new(
        baybo_tools::READ_TOOL_NAME,
    ));
    let worker = Worker::from_config(db.config_with_tools(
        Arc::new(|_, _| Box::pin(async { Some(MATERIAL.into()) })),
        |registry| registry.register(replacement.clone(), replacement.manifest()),
    ));
    for access in [WorkAccess::ReadOnly, WorkAccess::Inherit] {
        db.authorize(access);
        let req = db.claim().await;
        db.tool(baybo_tools::READ_TOOL_NAME, json!({}));
        if access == WorkAccess::Inherit {
            db.stub.push_response(reply(ready(&req)));
        }
        worker.deliver(&req).await.unwrap();
        let decision = if access == WorkAccess::Inherit {
            assert_eq!(replacement.invocations().len(), 1);
            Decision::Completed
        } else {
            assert!(replacement.invocations().is_empty());
            assert!(db.stub.captured_requests()[0].tools.is_empty());
            Decision::Failed(Failure::Blocked)
        };
        assert_eq!(
            worker.settle(&req, WAIT).await.unwrap(),
            Some(Settlement::Applied(decision))
        );
        assert_eq!(db.has_effect(&req).await, access == WorkAccess::Inherit);
    }
}

#[tokio::test]
async fn unattended_approval_denial_blocks_without_executing_or_claiming_success() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    db.permission.set(PermissionMode::Manual);
    db.authorize(WorkAccess::Inherit);
    let worker = db.worker();
    let req = db.claim().await;
    let path = db.paths.work_dir().join("forbidden");
    db.tool(
        "Bash",
        json!({"command":format!("touch '{}'",path.display())}),
    );
    db.stub.push_response(reply(ready(&req)));
    worker.deliver(&req).await.unwrap();
    assert_eq!(
        worker.settle(&req, WAIT).await.unwrap(),
        Some(Settlement::Applied(Decision::Failed(Failure::Blocked)))
    );
    assert!(!path.exists());
    assert_eq!(db.stub.captured_requests().len(), 1);
}

#[tokio::test]
async fn failed_turn_reopens_for_verification_after_write_but_retries_after_native_read() {
    for effect in [true, false] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("db");
        let db = Fixture::open(&path).await;
        db.authorize(WorkAccess::Inherit);
        let worker = db.worker();
        let req = db.claim().await;
        let file = db.paths.work_dir().join("test");
        if effect {
            db.tool("Write", json!({"file_path":file,"content":"written once"}));
        } else {
            std::fs::write(&file, "read only").unwrap();
            db.tool("Read", json!({"file_path":file}));
        }
        db.stub
            .push_response_err(baybo_llm::LlmError::Auth("interrupted".into()));
        assert!(worker.deliver(&req).await.is_err());
        assert!(
            matches!(
                db.turns
                    .get(&req.attempt.turn_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                baybo_turn::TurnStatus::Failed(_)
            ),
            "cleanup must preserve the provider failure"
        );
        if effect {
            assert_eq!(std::fs::read_to_string(file).unwrap(), "written once");
        }
        drop(worker);
        drop(db);
        let db = Fixture::open(&path).await;
        *db.policy.write() = req.grant.clone();
        let worker = db.worker();
        assert_eq!(worker.deliver(&req).await.unwrap(), Delivery::Terminal);
        let expected = if effect {
            Decision::WaitingUser
        } else {
            Decision::Queued
        };
        assert_eq!(
            worker.settle(&req, WAIT).await.unwrap(),
            Some(Settlement::Applied(expected))
        );
        if effect {
            assert!(matches!(
                db.manager.snapshot(req.work_id).await.unwrap().state,
                WorkState::WaitingUser {
                    question: Question::VerifyEffects,
                    ..
                }
            ));
        }
        assert!(db.stub.captured_requests().is_empty());
    }
}

#[tokio::test]
async fn native_child_contributes_to_the_same_budget_and_returns_only_to_parent() {
    for limit in [2, 3] {
        let dir = tempdir().unwrap();
        let mut db = Fixture::open(&dir.path().join("db")).await;
        db.calls = limit;
        db.authorize(WorkAccess::Inherit);
        let worker = db.worker();
        let req = db.claim().await;
        db.tool(
            baybo_model::SPAWN_SUBAGENT_TOOL_NAME,
            json!({
                "subagent_type":"explorer","description":"review small patch","prompt":"child-only"
            }),
        );
        db.stub
            .push_stream(vec![baybo_llm::StreamEvent::Text("child-evidence".into())]);
        db.stub.push_response(reply(ready(&req)));
        tokio::time::timeout(WAIT, worker.deliver(&req))
            .await
            .unwrap()
            .unwrap();
        let calls = db.stub.captured_requests();
        assert_eq!(calls.len(), limit as usize);
        assert!(
            serde_json::to_string(&calls[1].messages)
                .unwrap()
                .contains("child-only")
        );
        assert!(
            !serde_json::to_string(&calls[1].messages)
                .unwrap()
                .contains(&req.attempt.turn_id.to_string()),
            "child inherited the root report template"
        );
        let expected = if limit == 3 {
            assert!(
                serde_json::to_string(&calls[2].messages)
                    .unwrap()
                    .contains("child-evidence")
            );
            Decision::Completed
        } else {
            Decision::Failed(Failure::Blocked)
        };
        assert_eq!(
            worker.settle(&req, WAIT).await.unwrap(),
            Some(Settlement::Applied(expected))
        );
    }
}

#[tokio::test]
async fn detached_bash_result_is_reviewed_within_the_same_turn() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    db.authorize(WorkAccess::Inherit);
    let worker = db.worker();
    let req = db.claim().await;
    db.tool(
        "Bash",
        json!({"command":"sleep 0.25 && printf done-from-job","timeout_ms":40}),
    );
    db.stub.push_response(reply(ready(&req)));
    db.stub.push_response(reply(ready(&req)));
    tokio::time::timeout(WAIT, worker.deliver(&req))
        .await
        .unwrap()
        .unwrap();
    let calls = db.stub.captured_requests();
    assert_eq!(calls.len(), 3);
    assert!(
        serde_json::to_string(&calls[2].messages.last())
            .unwrap()
            .contains("done-from-job")
    );
    assert_eq!(
        worker.settle(&req, WAIT).await.unwrap(),
        Some(Settlement::Applied(Decision::Completed))
    );
}

#[tokio::test]
async fn stop_and_revocation_reap_a_detached_command_before_releasing_the_slot() {
    for revoke in [false, true] {
        let dir = tempdir().unwrap();
        let db = Fixture::open(&dir.path().join("db")).await;
        db.authorize(WorkAccess::Inherit);
        let worker = db.worker();
        let req = db.claim().await;
        let pid_file = db.paths.work_dir().join("pid");
        db.tool("Bash",json!({"command":format!("echo $$ > '{}'; exec sleep 30",pid_file.display()),"timeout_ms":40}));
        db.stub.push_response(reply(ready(&req)));
        let stop = async {
            while db.stub.captured_requests().len() < 2 || !pid_file.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            if revoke {
                db.policy.write().revision += 1;
            } else {
                assert_eq!(
                    worker.stop(req.work_id, WAIT).await.unwrap(),
                    Some(TurnIdle::Exited)
                );
            }
        };
        let (delivery, ()) =
            tokio::time::timeout(WAIT * 2, async { tokio::join!(worker.deliver(&req), stop) })
                .await
                .unwrap();
        assert!(delivery.is_err());
        if revoke {
            assert_eq!(
                worker.settle(&req, WAIT).await.unwrap(),
                Some(Settlement::Applied(Decision::Failed(Failure::Permission)))
            );
        }
        let pid = std::fs::read_to_string(pid_file).unwrap();
        let status = std::process::Command::new("kill")
            .arg("-0")
            .arg(pid.trim())
            .output()
            .unwrap();
        assert!(
            !status.status.success(),
            "background process is still running"
        );
        assert!(worker.result(req.work_id).await.is_err());
    }
}

#[derive(Default)]
struct TestMemory(parking_lot::Mutex<Vec<String>>);

#[async_trait::async_trait]
impl baybo_memory::Memory for TestMemory {
    async fn recall(
        &self,
        _: &baybo_memory::MemoryContext,
        query: &[ContentBlock],
    ) -> baybo_memory::Result<Vec<baybo_memory::RecalledMemory>> {
        self.0
            .lock()
            .push(baybo_llm::multimodal::extract_text(query));
        Ok(vec![baybo_memory::RecalledMemory {
            content: "recalled-note".into(),
        }])
    }
    async fn on_turn_complete(
        &self,
        _: &baybo_memory::MemoryContext,
        _: &[ContentBlock],
        output: &[ContentBlock],
    ) -> baybo_memory::Result<()> {
        self.0
            .lock()
            .push(baybo_llm::multimodal::extract_text(output));
        Ok(())
    }
}

#[tokio::test]
async fn memory_sees_validated_answer_only_and_is_absent_from_material_only_work() {
    for access in [WorkAccess::Inherit, WorkAccess::MaterialsOnly] {
        let dir = tempdir().unwrap();
        let mut db = Fixture::open(&dir.path().join("db")).await;
        let memory = Arc::new(TestMemory::default());
        db.memory = Some(memory.clone());
        db.authorize(access);
        let worker = db.worker();
        let req = db.claim().await;
        db.stub.push_response(reply(ready(&req)));
        worker.deliver(&req).await.unwrap();
        let messages = serde_json::to_string(&db.stub.captured_requests()[0].messages).unwrap();
        let observed = memory.0.lock();
        if access == WorkAccess::Inherit {
            assert!(messages.contains("recalled-note"));
            assert_eq!(observed.len(), 2);
            assert!(observed[0].contains(MATERIAL));
            assert_eq!(observed[1], PRIVATE);
        } else {
            assert!(!messages.contains("recalled-note"));
            assert!(observed.is_empty());
        }
    }
}

#[tokio::test]
async fn deferred_target_obeys_the_frozen_ceiling_even_if_live_permissions_expand() {
    for access in [WorkAccess::ReadOnly, WorkAccess::Inherit] {
        let dir = tempdir().unwrap();
        let db = Fixture::open(&dir.path().join("db")).await;
        db.authorize(access);
        let req = db.claim().await;
        db.authorize(WorkAccess::Inherit);
        let worker = db.worker();
        let destination = json!({"to":"owner"});
        db.tool(
            "ToolInvoke",
            json!({"name":"mail/send","params":destination}),
        );
        db.stub.push_response(reply(ready(&req)));
        worker.deliver(&req).await.unwrap();
        let expected = if access == WorkAccess::Inherit {
            assert_eq!(db.delegated.invocations(), vec![destination]);
            Decision::Completed
        } else {
            assert!(db.delegated.invocations().is_empty());
            Decision::Failed(Failure::Blocked)
        };
        assert_eq!(
            worker.settle(&req, WAIT).await.unwrap(),
            Some(Settlement::Applied(expected))
        );
    }
}

#[tokio::test]
async fn cold_reentry_restores_only_this_works_compacted_history_and_rechecks_policy() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Fixture::open(&path).await;
    db.authorize(WorkAccess::MaterialsOnly);
    let req = db.claim().await;
    let worker = db.worker();
    let mut ask = ready(&req);
    ask["report"]["outcome"] = json!(Outcome::NeedInput {
        question: Question::Clarification
    });
    ask["body"] = json!(null);
    db.stub.push_response(reply(ask));
    worker.deliver(&req).await.unwrap();
    assert_eq!(
        worker.settle(&req, WAIT).await.unwrap(),
        Some(Settlement::Applied(Decision::WaitingUser))
    );
    db.store
        .session
        .apply_session_compaction(
            &req.session_id,
            &[
                ChatMessage::system(vec![ContentBlock::Text("private-system".into())]),
                ChatMessage::agent_context(vec![ContentBlock::Text("first-work-summary".into())]),
            ],
        )
        .await
        .unwrap();
    let other = db.claim().await;
    db.stub.push_response(reply(ready(&other)));
    worker.deliver(&other).await.unwrap();
    assert!(
        !serde_json::to_string(&db.stub.captured_requests()[1].messages)
            .unwrap()
            .contains("first-work-summary")
    );
    worker.settle(&other, WAIT).await.unwrap();
    db.manager
        .answer(
            req.work_id,
            req.attempt.attempt_id,
            db.source().await,
            Utc::now(),
        )
        .await
        .unwrap();
    drop(worker);
    drop(db);
    let db = Fixture::open(&path).await;
    *db.policy.write() = req.grant.clone();
    let mut forged = req.grant.clone();
    forged.agent.as_mut().unwrap().basis = "changed".into();
    assert!(
        db.manager
            .claim(req.work_id, &forged, Utc::now())
            .await
            .is_err()
    );
    let next = db
        .manager
        .claim(req.work_id, &req.grant, Utc::now())
        .await
        .unwrap()
        .unwrap();
    let worker = db.worker();
    db.stub.push_response(reply(ready(&next)));
    worker.deliver(&next).await.unwrap();
    let requests = db.stub.captured_requests();
    assert!(
        serde_json::to_string(&requests[0].messages)
            .unwrap()
            .contains("first-work-summary")
    );
    assert!(requests[0].tools.is_empty());
    assert_eq!(
        worker.settle(&next, WAIT).await.unwrap(),
        Some(Settlement::Applied(Decision::Completed))
    );
    db.authorize(WorkAccess::Deny);
    assert!(worker.result(req.work_id).await.is_err());
}

#[tokio::test]
async fn startup_recovery_never_replays_an_orphan_after_a_real_write() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let file = WorkspacePaths::new(dir.path().to_owned())
        .work_dir()
        .join("receipt");
    let (req, owner) = {
        let db = Fixture::open(&path).await;
        db.authorize(WorkAccess::Inherit);
        let worker = db.worker();
        let req = db.claim().await;
        db.tool(
            "Bash",
            json!({"command":format!("echo once >> '{}'; exec sleep 30",file.display()),"timeout_ms":5000}),
        );
        let mut delivery = Box::pin(worker.deliver(&req));
        tokio::select! {
            result = &mut delivery => panic!("expected an interrupted execution, got {result:?}"),
            result = tokio::time::timeout(WAIT, async {
                while std::fs::read_to_string(&file).as_deref().ok() != Some("once\n") {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }) => result.unwrap(),
        }
        drop(delivery);
        (req, db.turns.clone())
    };
    let db = Fixture::open(&path).await;
    *db.policy.write() = req.grant.clone();
    let recovery =
        baybo_agent::recovery::TurnRecovery::new(db.store.trace.clone(), db.turns.clone());
    assert_eq!(recovery.on_startup().await.turns_cancelled, 1);
    // An orphan with an open row and a drained task registry is Unconfirmed.
    // Check exit on the original lifecycle once recovery has closed the row.
    assert_eq!(
        owner
            .wait_until_idle(&req.attempt.turn_id, WAIT)
            .await
            .unwrap(),
        TurnIdle::Exited
    );
    let worker = db.worker();
    assert_eq!(worker.deliver(&req).await.unwrap(), Delivery::Terminal);
    assert_eq!(
        worker.settle(&req, WAIT).await.unwrap(),
        Some(Settlement::Applied(Decision::WaitingUser))
    );
    assert!(matches!(
        db.manager.snapshot(req.work_id).await.unwrap().state,
        WorkState::WaitingUser {
            question: Question::VerifyEffects,
            ..
        }
    ));
    assert_eq!(std::fs::read_to_string(file).unwrap(), "once\n");
    assert!(db.stub.captured_requests().is_empty());
}

#[tokio::test]
async fn transcript_recovery_read_is_limited_to_the_calling_worker_even_for_the_same_owner() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    db.authorize(WorkAccess::Inherit);
    let worker = db.worker();
    let req = db.claim().await;
    let agent = req.grant.agent.as_ref().unwrap();
    let session = db
        .sessions
        .worker_root_with_agent(
            &req.session_id,
            req.work_id,
            OWNER,
            agent.channel.clone(),
            agent.profile.clone(),
        )
        .await
        .unwrap();
    let home = db
        .sessions
        .get_or_create(
            &SessionId::from("home"),
            session.user.clone(),
            session.channel.clone(),
        )
        .await
        .unwrap();
    for (id, content) in [
        (&home.id, "foreign-home-note"),
        (&session.id, "compacted-private-note"),
    ] {
        db.sessions
            .append_session_message(
                id,
                &ChatMessage::user(vec![ContentBlock::Text(content.into())]),
            )
            .await
            .unwrap();
    }
    db.store
        .session
        .apply_session_compaction(
            &session.id,
            &[ChatMessage::system(vec![ContentBlock::Text(
                "summary".into(),
            )])],
        )
        .await
        .unwrap();
    for id in [&req.session_id, &home.id] {
        db.tool(
            "Read",
            json!({"file_path":db.paths.session_log_file(id.as_str())}),
        );
    }
    db.stub.push_response(reply(ready(&req)));
    worker.deliver(&req).await.unwrap();
    let calls = db.stub.captured_requests();
    assert_eq!(calls.len(), 3);
    let prompt = |n: usize| serde_json::to_string(&calls[n].messages).unwrap();
    assert!(!prompt(0).contains("compacted-private-note"));
    assert!(prompt(1).contains("compacted-private-note"));
    assert!(!prompt(2).contains("foreign-home-note"));
    assert!(
        db.sessions
            .transcript_from(&req.session_id, 0)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn live_skill_registry_is_inherited_without_bypassing_material_scope() {
    for access in [WorkAccess::Inherit, WorkAccess::MaterialsOnly] {
        let dir = tempdir().unwrap();
        let db = Fixture::open(&dir.path().join("db")).await;
        db.authorize(access);
        let worker = db.worker();
        let req = db.claim().await;
        db.skills.register(
            baybo_skills::loader::parse_skill_md(
                r#"---
name: work-guide
description: Test the authorized skill listing
version: 1.0.0
---
private-work-guide-body"#,
                "work-guide",
            )
            .unwrap(),
        );
        db.tool(baybo_skills::SKILL_TOOL_NAME, json!({"skill":"work-guide"}));
        db.stub.push_response(reply(ready(&req)));
        worker.deliver(&req).await.unwrap();
        let calls = db.stub.captured_requests();
        let expected = if access == WorkAccess::Inherit {
            assert_eq!(calls.len(), 2);
            assert!(
                serde_json::to_string(&calls[1].messages)
                    .unwrap()
                    .contains("private-work-guide-body")
            );
            Decision::Completed
        } else {
            assert_eq!(calls.len(), 1);
            assert!(
                !serde_json::to_string(&calls[0].messages)
                    .unwrap()
                    .contains("work-guide")
            );
            Decision::Failed(Failure::Blocked)
        };
        assert_eq!(
            worker.settle(&req, WAIT).await.unwrap(),
            Some(Settlement::Applied(expected))
        );
    }
}

#[tokio::test]
async fn another_principal_cannot_consume_the_claim_or_retrieve_the_product() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    db.authorize(WorkAccess::Inherit);
    let req = db.claim().await;
    let mut config = db.config(Arc::new(|_, _| panic!("must not resolve materials")));
    config.owner = "someone-else".into();
    let other = Worker::from_config(config);
    assert!(other.deliver(&req).await.is_err());
    assert!(db.turns.get(&req.attempt.turn_id).await.unwrap().is_none());
    let worker = db.worker();
    db.stub.push_response(reply(ready(&req)));
    worker.deliver(&req).await.unwrap();
    assert!(other.settle(&req, WAIT).await.is_err());
    assert_eq!(
        worker.settle(&req, WAIT).await.unwrap(),
        Some(Settlement::Applied(Decision::Completed))
    );
    assert!(other.result(req.work_id).await.is_err());
    assert_eq!(worker.result(req.work_id).await.unwrap(), PRIVATE);
}
