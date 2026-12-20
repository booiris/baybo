use std::{num::NonZeroU32, path::Path, sync::Arc, time::Duration};

use baybo_agent::runtime::worker::{Delivery, Material, MaterialReader, Worker, WorkerConfig};
use baybo_agent::{LlmClientPool, LlmPoolHandle, SecurityGateway, SessionManager};
use baybo_cost::{CostManager, cost_hooks};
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
use baybo_trace::SpanRecorder;
use baybo_turn::{TurnError, TurnIdle, TurnInputKind, TurnOutput};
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
        Self {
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

    fn worker_with(&self, read: MaterialReader) -> Worker {
        let policy = self.policy.clone();
        let trace = self.store.trace.clone();
        Worker::from_config(WorkerConfig {
            manager: self.manager.clone(),
            turns: self.turns.clone(),
            sessions: self.sessions.clone(),
            owner: OWNER.into(),
            model_pool: self.models.clone(),
            security: Arc::new(SecurityGateway::new(
                Arc::new(LeakDetector::new()),
                Arc::new(SecretVault::new(
                    EncryptionKey::new(vec![1; 32]).unwrap(),
                    Arc::new(MemorySecretStore::new()),
                )),
            )),
            recorder: Arc::new(move |id| {
                SpanRecorder::new(id.clone(), OWNER.into(), trace.clone(), Default::default())
            }),
            policy: Arc::new(move |_| policy.read().clone()),
            read,
        })
    }

    fn worker(&self) -> Worker {
        self.worker_with(Arc::new(|_, _| Box::pin(async { Some(MATERIAL.into()) })))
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
                    calls_per_attempt: NonZeroU32::MIN,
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
    assert!(!root.can_host_background_jobs() && !root.trigger.can_pin_its_own_llm());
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
        Some(Settlement::Applied(Decision::Failed(
            Failure::InvalidReport
        )))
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
