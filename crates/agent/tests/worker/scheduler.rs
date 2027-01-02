use std::collections::HashSet;

use super::*;
use baybo_agent::runtime::intake::owner_material_reader;
use baybo_agent::runtime::scheduler::{RunningScheduler, WorkScheduler};
use baybo_channels::{Channel, ChannelKind};
use baybo_model::{AttemptId, ChannelType, TriggerKind, TurnId, event_log::EventPosition};
use baybo_store::work::{AttemptClaimed, NotificationRequested, work_subject};
use baybo_super_agent::intake::{
    DEFAULT_LIMITS, HandledAs, Intake, IntakeLimits, Routing, WorkAction, route,
    test_support::create_work,
};
use baybo_tools::{Tool, ToolContext, ToolOutput, test_support::EchoTool};
use baybo_turn::{SpawnedInput, TurnInput, TurnLifecycle, TurnSpec, TurnStart};
use serde_json::Value;
use tokio::sync::{Notify, Semaphore, broadcast, watch};
use tokio::time::{Instant, sleep, timeout};
use tokio_util::sync::CancellationToken;

const SCAN: Duration = Duration::from_millis(20);

fn materials() -> MaterialReader {
    Arc::new(|_, _| Box::pin(async { Ok(Some(MATERIAL.into())) }))
}

impl Fixture {
    async fn two_slots(path: &Path) -> Self {
        Self::with_limit(path, NonZeroU32::new(2).unwrap()).await
    }

    pub(super) fn schedule(&self) -> RunningScheduler {
        WorkScheduler::new(self.config(materials()))
            .with_scan_interval(SCAN)
            .start(&CancellationToken::new())
    }

    pub(super) async fn wait_for(
        &self,
        id: WorkId,
        predicate: impl Fn(&WorkState) -> bool,
    ) -> WorkSnapshot {
        timeout(WAIT * 2, async {
            loop {
                let snapshot = self.manager.snapshot(id).await.unwrap();
                if predicate(&snapshot.state) {
                    return snapshot;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap()
    }

    async fn done(&self, id: WorkId) -> TurnId {
        let snapshot = self
            .wait_for(id, |s| matches!(s, WorkState::Done { .. }))
            .await;
        let WorkState::Done { result } = snapshot.state else {
            unreachable!()
        };
        result
    }

    pub(super) async fn attempt_events(&self, id: WorkId) -> (Vec<AttemptClaimed>, Vec<EventId>) {
        let log = self
            .store
            .events
            .replay(self.manager.delivery_scope().clone());
        let history = log
            .read(
                EventPosition::default(),
                log.head().await.unwrap(),
                Some(&work_subject(&id)),
                32,
            )
            .await
            .unwrap();
        let mut attempts = vec![];
        let mut notifications = vec![];
        for event in history {
            if let Some(claim) = event.decode::<AttemptClaimed>().unwrap() {
                attempts.push(claim);
            }
            if event.decode::<NotificationRequested>().unwrap().is_some() {
                notifications.push(event.reference.id);
            }
        }
        (attempts, notifications)
    }
}

#[derive(Default)]
struct Gate {
    entered: Notify,
    release: Notify,
}

#[async_trait::async_trait]
impl Tool for Gate {
    fn name(&self) -> &str {
        "WaitForOwner"
    }
    fn description(&self) -> String {
        "Test barrier".into()
    }
    fn parameters_schema(&self) -> Value {
        json!({"type":"object"})
    }
    async fn execute(&self, _: Value, _: &ToolContext) -> baybo_tools::Result<ToolOutput> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(ToolOutput::Text("released".into()))
    }
}

#[tokio::test]
async fn boot_waits_for_live_policy_and_idle_scans_never_replay_the_memory_hook() {
    let dir = tempdir().unwrap();
    let mut db = Fixture::two_slots(&dir.path().join("db")).await;
    let memory = Arc::new(baybo_memory::test_support::RecordingMemory::new());
    db.memory = Some(memory.clone());
    db.authorize(WorkAccess::Inherit);
    let id = db.enqueue().await;
    let shutdown = CancellationToken::new();
    let (init, policy) = watch::channel(false);
    let scheduler = WorkScheduler::new(db.config(materials()))
        .with_scan_interval(SCAN)
        .start_after_policy_sync(&shutdown, policy);
    scheduler.control.wake();
    sleep(SCAN * 2).await;
    assert!(!scheduler.control.dispatch_enabled());
    assert!(db.attempt_events(id).await.0.is_empty());
    assert!(db.stub.captured_requests().is_empty());
    db.stub.push_response(reply(ready()));
    init.send(true).unwrap();
    db.done(id).await;
    for _ in 0..3 {
        scheduler.control.wake();
        sleep(SCAN).await;
    }
    assert_eq!(db.stub.captured_requests().len(), 1);
    assert_eq!(memory.turn_complete_count(), 1);
    shutdown.cancel();
    assert!(!scheduler.control.dispatch_enabled());
    scheduler.shutdown(Instant::now() + WAIT).await;
}

#[tokio::test]
async fn a_blocked_memory_write_does_not_keep_the_last_delivery_slot() {
    use baybo_memory::{Memory, MemoryContext, RecalledMemory};

    #[derive(Default)]
    struct SlowMemory {
        entered: Notify,
        release: Notify,
    }

    #[async_trait::async_trait]
    impl Memory for SlowMemory {
        async fn recall(
            &self,
            _: &MemoryContext,
            _: &[ContentBlock],
        ) -> baybo_memory::Result<Vec<RecalledMemory>> {
            Ok(Vec::new())
        }

        async fn on_turn_complete(
            &self,
            _: &MemoryContext,
            _: &[ContentBlock],
            _: &[ContentBlock],
        ) -> baybo_memory::Result<()> {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(())
        }
    }

    let dir = tempdir().unwrap();
    let mut db = Fixture::open(&dir.path().join("db")).await;
    db.authorize(WorkAccess::Inherit);
    let memory = Arc::new(SlowMemory::default());
    db.memory = Some(memory.clone());
    let first = db.enqueue().await;
    db.stub.push_response(reply(ready()));
    let scheduler = db.schedule();
    timeout(WAIT, memory.entered.notified()).await.unwrap();
    db.done(first).await;
    db.stub.push_response(reply(ready()));
    let second = db.enqueue().await;
    scheduler.control.wake();
    db.done(second).await;
    assert_eq!(db.stub.captured_requests().len(), 2);
    memory.release.notify_one();
    timeout(WAIT, memory.entered.notified()).await.unwrap();
    memory.release.notify_one();
    scheduler.shutdown(Instant::now() + WAIT).await;
}

#[tokio::test]
async fn full_owner_pool_admits_the_next_work_after_one_completion() {
    let dir = tempdir().unwrap();
    let limit = NonZeroU32::new(42).unwrap();
    let db = Fixture::with_limit(&dir.path().join("db"), limit).await;
    let mut batch = Vec::new();
    for _ in 0..limit.get() {
        batch.push(db.enqueue().await);
        db.stub.push_response(reply(ready()));
    }

    let (entered, mut started) = mpsc::unbounded_channel();
    let release = Arc::new(Semaphore::new(0));
    let gate = release.clone();
    let read: MaterialReader = Arc::new(move |id, material| {
        let entered = entered.clone();
        let gate = gate.clone();
        Box::pin(async move {
            if matches!(material, Material::Input(_)) {
                entered.send(id).unwrap();
                gate.acquire().await.unwrap().forget();
            }
            Ok(Some(MATERIAL.into()))
        })
    });
    let scheduler = WorkScheduler::new(db.config(read)).start(&CancellationToken::new());
    let mut pending: HashSet<_> = batch.iter().copied().collect();
    for _ in &batch {
        let id = timeout(WAIT, started.recv()).await.unwrap().unwrap();
        assert!(pending.remove(&id));
    }

    let queued = db.enqueue().await;
    scheduler.control.wake();
    let grant = db.policy.read().clone();
    assert!(
        db.manager
            .claim(queued, &grant, Utc::now())
            .await
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        db.manager.snapshot(queued).await.unwrap().state,
        WorkState::Queued { .. }
    ));
    assert!(db.attempt_events(queued).await.0.is_empty());
    assert!(db.stub.captured_requests().is_empty());

    release.add_permits(1);
    assert_eq!(timeout(WAIT, started.recv()).await.unwrap(), Some(queued));
    assert_eq!(db.stub.captured_requests().len(), 1);
    db.stub.push_response(reply(ready()));
    release.add_permits(batch.len());
    batch.push(queued);
    for &id in &batch {
        db.done(id).await;
    }
    assert_eq!(db.stub.captured_requests().len(), batch.len());
    scheduler.shutdown(Instant::now() + WAIT).await;
}

#[tokio::test]
async fn b_finishes_before_a_and_queued_c_never_gets_a_turn() {
    let dir = tempdir().unwrap();
    let mut db = Fixture::open(&dir.path().join("db")).await;
    let intake = db.owner_intake();
    let gate = Arc::new(Gate::default());
    let b_entered = Arc::new(Notify::new());
    let release_b = Arc::new(Notify::new());
    let a = WorkId::new();
    db.tool(gate.name(), json!({}));
    let read: MaterialReader = {
        let entered = b_entered.clone();
        let release = release_b.clone();
        let read = owner_material_reader(intake.clone());
        Arc::new(move |id, material| {
            let entered = entered.clone();
            let release = release.clone();
            let read = read.clone();
            Box::pin(async move {
                if id != a && matches!(material, Material::Input(_)) {
                    entered.notify_one();
                    release.notified().await;
                }
                read(id, material).await
            })
        })
    };
    let (config, supervisor, spawn) = db.config_with_tools(read, |registry| {
        registry.register(gate.clone(), EchoTool::new(gate.name()).manifest());
    });
    let scheduler = WorkScheduler::new(config)
        .with_scan_interval(Duration::from_secs(60))
        .bind(&CancellationToken::new(), watch::channel(true).1);
    let inbox = scheduler
        .subscribe_session(
            &db.store.events,
            &intake,
            supervisor.clone(),
            spawn,
            Arc::new(Channel::new(
                ChannelType::owner(),
                ChannelKind::Subscribed,
                None,
            )),
        )
        .await
        .unwrap();
    let (_, mut replies) = inbox.subscribe_replies();
    let scheduler = scheduler.start(Some(inbox));
    let control = &scheduler.control;
    let route = async |action, text: &str| {
        let receipt = intake.accept(uuid::Uuid::new_v4(), text.into()).await?;
        let input = timeout(WAIT, async {
            loop {
                if let Routing::Ready(input) = intake.routing(receipt.receipt_id).await.unwrap() {
                    break input;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let result = intake.assign_input(input, vec![action]).await?;
        control.wake();
        Ok::<_, SuperAgentError>(result)
    };
    let receipt = route(
        WorkAction::Create {
            work_id: a,
            access: None,
        },
        "alpha",
    )
    .await
    .unwrap();
    timeout(WAIT, gate.entered.notified()).await.unwrap();
    let first = db.manager.running_request(a).await.unwrap();
    let second = route(create_work(), "beta").await.unwrap();
    let b = second.work_ids[0];
    timeout(WAIT, b_entered.notified()).await.unwrap();
    let third = route(create_work(), "gamma").await.unwrap();
    let c = third.work_ids[0];
    let history = db
        .sessions
        .chat_history(
            intake.super_agent_session_id(),
            &ChannelType::owner(),
            OWNER,
        )
        .await
        .unwrap()
        .unwrap();
    timeout(WAIT, async {
        loop {
            let inputs: Vec<_> = history
                .since(-1, 10)
                .await
                .unwrap()
                .into_iter()
                .filter_map(|row| row.delivery.map(|d| d.source))
                .collect();
            if inputs.len() >= 3 {
                assert_eq!(
                    inputs,
                    [receipt.receipt_id, second.receipt_id, third.receipt_id]
                );
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(control.stop("other", c, WAIT).await.is_err());
    assert!(matches!(
        db.manager.snapshot(c).await.unwrap().state,
        WorkState::Queued { .. }
    ));
    assert_eq!(
        control.stop(OWNER, c, WAIT).await.unwrap().state,
        WorkState::Cancelled
    );
    assert!(db.attempt_events(c).await.0.is_empty());
    assert_eq!(db.stub.captured_requests().len(), 1);

    db.stub.push_response(reply(ready()));
    release_b.notify_one();
    let result = db.done(b).await;
    let ordinal = timeout(WAIT, replies.recv()).await.unwrap().unwrap();
    let rows = history.since(ordinal - 1, 1).await.unwrap();
    assert_eq!(
        rows[0].delivery.as_ref().unwrap().source,
        db.attempt_events(b).await.1[0]
    );
    assert_eq!(control.result(OWNER, b).await.unwrap(), PRIVATE);
    assert!(control.result("other", b).await.is_err());
    assert_eq!(
        control.stop(OWNER, b, WAIT).await.unwrap().state,
        WorkState::Done { result }
    );
    assert_eq!(db.manager.running_request(a).await.unwrap(), first);

    control.set_dispatch_enabled(false);
    route(
        WorkAction::Supplement {
            work_id: a,
            version: db.manager.snapshot(a).await.unwrap().version,
        },
        "revise alpha",
    )
    .await
    .unwrap();
    assert_eq!(db.manager.running_request(a).await.unwrap(), first);
    db.stub.push_response(reply(ready()));
    gate.release.notify_one();
    let paused = db
        .wait_for(a, |s| matches!(s, WorkState::Queued { .. }))
        .await;
    assert_eq!((paused.consumed_seq, paused.input_seq), (1, 2));
    assert!(control.result(OWNER, a).await.is_err());
    assert!(db.attempt_events(a).await.1.is_empty());
    db.stub.push_response(reply(
        json!({"outcome":"NeedInput","question":"Clarification","body":"Which quarter?"}),
    ));
    control.set_dispatch_enabled(true);
    let question = db
        .wait_for(a, |s| matches!(s, WorkState::WaitingUser { .. }))
        .await;
    let WorkState::WaitingUser { question_id, .. } = question.state else {
        panic!()
    };
    let question_ordinal = timeout(WAIT, replies.recv()).await.unwrap().unwrap();
    assert!(question_ordinal > ordinal);
    let answer = |question_id| WorkAction::Answer {
        work_id: a,
        version: question.version,
        question_id,
    };
    assert!(route(answer(AttemptId::new()), "stale").await.is_err());
    db.stub.push_response(reply(ready()));
    route(answer(question_id), "second quarter").await.unwrap();
    db.done(a).await;
    assert!(timeout(WAIT, replies.recv()).await.unwrap().unwrap() > question_ordinal);
    assert!(replies.try_recv().is_err());
    let pending = intake
        .pending_inputs(EventPosition::default(), 10)
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(intake.read_pending(pending[0]).await.unwrap().text, "stale");
    assert_eq!(db.attempt_events(a).await.0.len(), 3);
    assert_eq!(db.turns.list(None).await.unwrap().len(), 4);
    assert_eq!(db.stub.captured_requests().len(), 5);
    scheduler.shutdown(Instant::now() + WAIT).await;
    supervisor.shutdown_all().await;
}

#[tokio::test]
async fn missing_root_with_an_effect_marker_requires_verification_without_redelivery() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let request = {
        let db = Fixture::open(&path).await;
        db.authorize(WorkAccess::Inherit);
        let request = db.claim().await;
        db.manager.begin_effect(&request).await.unwrap();
        request
    };
    let db = Fixture::open(&path).await;
    db.authorize(WorkAccess::Inherit);
    assert!(db.worker().deliver(&request).await.is_err());
    assert!(
        db.turns
            .get(&request.attempt.turn_id)
            .await
            .unwrap()
            .is_none()
    );
    let scheduler = db.schedule();
    let snapshot = db
        .wait_for(request.work_id, |state| {
            matches!(state,
                WorkState::WaitingUser { question: Question::VerifyEffects, question_id }
                    if *question_id == request.attempt.attempt_id
            )
        })
        .await;
    assert_eq!(snapshot.remaining, 2);
    let turn = db
        .turns
        .get(&request.attempt.turn_id)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(turn.status, TurnStatus::Cancelled(_)));
    assert_eq!(db.attempt_events(request.work_id).await.0.len(), 1);
    assert!(db.stub.captured_requests().is_empty());
    scheduler.shutdown(Instant::now() + WAIT).await;
}

#[tokio::test]
async fn missing_root_must_match_the_logged_claim() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Fixture::two_slots(&path).await;
    let request = db.claim().await;
    let wrong = TurnId::new();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE work_items SET turn_id=?1 WHERE work_id=?2",
            [wrong.to_string(), request.work_id.to_string()],
        )
        .unwrap();
    assert!(matches!(
        db.manager.recovery_claim(request.work_id).await,
        Err(SuperAgentError::StaleAttempt)
    ));
    let next = db.enqueue().await;
    db.stub.push_response(reply(ready()));
    let scheduler = db.schedule();
    db.done(next).await;
    assert!(db.turns.get(&wrong).await.unwrap().is_none());
    assert_eq!(db.stub.captured_requests().len(), 1);
    scheduler.shutdown(Instant::now() + WAIT).await;
}

#[tokio::test]
async fn cold_recovery_redelivers_the_original_claim_once_and_settles_a_lost_response() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let (missing, completed) = {
        let db = Fixture::two_slots(&path).await;
        let missing = db.claim().await;
        let completed = db.claim().await;
        db.stub.push_response(reply(ready()));
        db.worker().deliver(&completed).await.unwrap();
        assert_eq!(db.stub.captured_requests().len(), 1);
        db.cost.drain().await;
        (missing, completed)
    };
    let db = Fixture::two_slots(&path).await;
    TurnRecovery::new(db.store.trace.clone(), db.turns.clone())
        .on_startup()
        .await;
    let admission = db.turns.retain_execution(missing.attempt.turn_id);
    db.stub.push_response(reply(ready()));
    let scheduler = db.schedule();
    assert_eq!(db.done(completed.work_id).await, completed.attempt.turn_id);
    assert!(db.stub.captured_requests().is_empty());
    assert!(
        db.turns
            .get(&missing.attempt.turn_id)
            .await
            .unwrap()
            .is_none()
    );
    drop(admission);
    assert_eq!(db.done(missing.work_id).await, missing.attempt.turn_id);
    for request in [&missing, &completed] {
        assert_eq!(
            db.manager
                .snapshot(request.work_id)
                .await
                .unwrap()
                .remaining,
            2
        );
        assert!(
            db.turns
                .get(&request.attempt.turn_id)
                .await
                .unwrap()
                .unwrap()
                .matches_spec(&request.turn_spec())
        );
        assert_eq!(
            scheduler
                .control
                .result(OWNER, request.work_id)
                .await
                .unwrap(),
            PRIVATE
        );
        let (attempts, notifications) = db.attempt_events(request.work_id).await;
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].attempt_id, request.attempt.attempt_id);
        assert_eq!(notifications.len(), 1);
        eprintln!(
            "goal={} work={} attempt={} turn={} notification={}",
            request.goal,
            request.work_id,
            request.attempt.attempt_id,
            request.attempt.turn_id,
            notifications[0]
        );
        scheduler.control.wake();
    }
    sleep(SCAN * 3).await;
    assert_eq!(db.stub.captured_requests().len(), 1);
    db.authorize(WorkAccess::Deny);
    assert!(
        scheduler
            .control
            .result(OWNER, completed.work_id)
            .await
            .is_err()
    );
    scheduler.shutdown(Instant::now() + WAIT).await;
}

#[tokio::test]
async fn startup_without_intake_settles_and_stops_but_defers_delivery_until_connected() {
    let dir = tempdir().unwrap();
    let db = Fixture::two_slots(&dir.path().join("db")).await;
    let completed = db.claim().await;
    db.stub.push_response(reply(ready()));
    db.worker().deliver(&completed).await.unwrap();
    let missing = db.claim().await;
    let queued = db.enqueue().await;

    let without_intake = || WorkerConfig {
        read_material: None,
        ..db.config(materials())
    };
    assert!(
        Worker::from_config(without_intake())
            .deliver(&missing)
            .await
            .is_err()
    );
    let scheduler = WorkScheduler::new(without_intake())
        .with_scan_interval(SCAN)
        .start(&CancellationToken::new());
    let control = &scheduler.control;
    control.set_dispatch_enabled(true);
    assert!(!control.dispatch_enabled());
    assert_eq!(db.done(completed.work_id).await, completed.attempt.turn_id);
    assert_eq!(
        control.result(OWNER, completed.work_id).await.unwrap(),
        PRIVATE
    );
    assert_eq!(
        db.manager.running_request(missing.work_id).await.unwrap(),
        missing
    );
    assert!(
        db.turns
            .get(&missing.attempt.turn_id)
            .await
            .unwrap()
            .is_none()
    );
    db.manager
        .stop(missing.work_id, OWNER, Utc::now())
        .await
        .unwrap();
    control.wake();
    db.wait_for(missing.work_id, |s| *s == WorkState::Cancelled)
        .await;
    scheduler.shutdown(Instant::now() + WAIT).await;
    assert!(db.attempt_events(queued).await.0.is_empty());
    assert_eq!(db.stub.captured_requests().len(), 1);

    db.stub.push_response(reply(ready()));
    let scheduler = db.schedule();
    db.done(queued).await;
    assert_eq!(db.stub.captured_requests().len(), 2);
    scheduler.shutdown(Instant::now() + WAIT).await;
}

#[tokio::test]
async fn revocation_retires_queued_missing_and_terminal_claims_without_inference() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Fixture::two_slots(&path).await;
    let completed = db.claim().await;
    db.stub.push_response(reply(ready()));
    db.worker().deliver(&completed).await.unwrap();
    let missing = db.claim().await;
    let queued = db.enqueue().await;
    db.authorize(WorkAccess::Deny);
    let scheduler = db.schedule();
    let control = &scheduler.control;
    for id in [queued, missing.work_id, completed.work_id] {
        let failed = db
            .wait_for(id, |s| {
                matches!(
                    s,
                    WorkState::Failed {
                        reason: Failure::Permission
                    }
                )
            })
            .await;
        assert_eq!(failed.denial.unwrap().reason, GrantDenial::Revoked);
        assert_eq!(failed.remaining, if id == queued { 3 } else { 2 });
        assert_eq!(control.snapshot(OWNER, id).await.unwrap(), failed);
        assert!(control.snapshot("other", id).await.is_err());
        assert_eq!(control.stop(OWNER, id, WAIT).await.unwrap(), failed);
        assert!(matches!(
            control.authorization(OWNER, id).await,
            Err(SuperAgentError::Grant(GrantError::Denied(
                GrantDenial::Revoked
            )))
        ));
        assert_eq!(db.attempt_events(id).await.1.len(), 1);
    }
    let fenced = db
        .turns
        .get(&missing.attempt.turn_id)
        .await
        .unwrap()
        .unwrap();
    assert!(fenced.matches_spec(&missing.turn_spec()));
    assert!(matches!(fenced.status, TurnStatus::Cancelled(details)
        if details.reason.work_denial() == Some(GrantDenial::Revoked)));
    assert!(db.attempt_events(queued).await.0.is_empty());
    assert!(control.result(OWNER, completed.work_id).await.is_err());
    assert!(
        db.manager
            .candidates(Utc::now(), None)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(db.stub.captured_requests().len(), 1);
    scheduler.shutdown(Instant::now() + WAIT).await;
    drop(db);

    let db = Fixture::two_slots(&path).await;
    let restarted = db.schedule();
    for id in [queued, missing.work_id, completed.work_id] {
        assert_eq!(
            restarted
                .control
                .snapshot(OWNER, id)
                .await
                .unwrap()
                .denial
                .unwrap()
                .reason,
            GrantDenial::Revoked
        );
        assert!(restarted.control.authorization(OWNER, id).await.is_err());
        assert_eq!(db.attempt_events(id).await.1.len(), 1);
    }
    assert!(db.stub.captured_requests().is_empty());
    restarted.shutdown(Instant::now() + WAIT).await;
}

#[tokio::test]
async fn frozen_expiry_releases_claims_even_during_policy_initialization() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    let current = db.policy.read().clone();
    let past = Utc::now() - chrono::Duration::hours(2);
    db.policy.write().expires_at = past + chrono::Duration::hours(1);
    let active = db.enqueue_at(past).await;
    let req = db
        .manager
        .claim(active, &current, past)
        .await
        .unwrap()
        .unwrap();
    let queued = db.enqueue_at(past).await;
    *db.policy.write() = current;
    let next = db.enqueue().await;
    let (sync, ready_policy) = watch::channel(false);
    let scheduler = WorkScheduler::new(db.config(materials()))
        .with_scan_interval(SCAN)
        .start_after_policy_sync(&CancellationToken::new(), ready_policy);
    for id in [active, queued] {
        let snapshot = db
            .wait_for(id, |s| {
                matches!(
                    s,
                    WorkState::Failed {
                        reason: Failure::Permission
                    }
                )
            })
            .await;
        assert_eq!(snapshot.denial.unwrap().reason, GrantDenial::Expired);
        assert!(matches!(
            scheduler.control.authorization(OWNER, id).await,
            Err(SuperAgentError::Grant(GrantError::Denied(
                GrantDenial::Expired
            )))
        ));
    }
    assert!(
        db.turns
            .get(&req.attempt.turn_id)
            .await
            .unwrap()
            .unwrap()
            .is_terminal()
    );
    assert!(db.attempt_events(queued).await.0.is_empty());
    assert!(db.attempt_events(next).await.0.is_empty());
    assert!(db.stub.captured_requests().is_empty());
    db.stub.push_response(reply(ready()));
    sync.send(true).unwrap();
    db.done(next).await;
    assert_eq!(db.stub.captured_requests().len(), 1);
    scheduler.shutdown(Instant::now() + WAIT).await;
}

#[tokio::test]
async fn settlement_reloads_effect_evidence_without_forgetting_a_denial() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Fixture::open(&path).await;
    db.authorize(WorkAccess::Inherit);
    let request = db.claim().await;
    db.turns
        .cancel_or_create(
            request.attempt.turn_id,
            request.turn_spec(),
            baybo_turn::CancelReason::SystemCrash,
        )
        .await
        .unwrap();
    let mut config = db.config(materials());
    let current = config.current_grant;
    let first = AtomicBool::new(true);
    config.current_grant = Arc::new(move |id| {
        if first.swap(false, Ordering::AcqRel) {
            // A concurrent marker invalidates the first conditional settlement.
            let changed = rusqlite::Connection::open(&path)
                .unwrap()
                .execute(
                    "UPDATE work_items SET effect_turn=turn_id WHERE work_id=?1",
                    [id.to_string()],
                )
                .unwrap();
            assert_eq!(changed, 1);
            return Err(GrantError::Denied(GrantDenial::Revoked));
        }
        current(id)
    });
    let worker = Worker::from_config(config);
    assert_eq!(
        worker.settle(&request, WAIT).await.unwrap(),
        Some(Settlement::Applied(Decision::Failed(Failure::Permission)))
    );
    let snapshot = db.manager.snapshot(request.work_id).await.unwrap();
    assert_eq!(
        snapshot.denial,
        Some(ExecutionDenial {
            reason: GrantDenial::Revoked,
            verify_effects: Some(request.attempt.attempt_id),
        })
    );
}

#[tokio::test]
async fn restart_after_expiry_preserves_an_earlier_turn_revocation_and_uncertain_effects() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let request = {
        let db = Fixture::open(&path).await;
        db.authorize(WorkAccess::Inherit);
        let now = Utc::now() - chrono::Duration::days(2);
        db.policy.write().expires_at = now + chrono::Duration::days(1);
        let grant = db.policy.read().clone();
        let id = db.enqueue_at(now).await;
        let request = db.manager.claim(id, &grant, now).await.unwrap().unwrap();
        db.manager.begin_effect(&request).await.unwrap();
        db.turns
            .cancel_or_create(
                request.attempt.turn_id,
                request.turn_spec(),
                baybo_turn::CancelReason::WorkGrantRevoked,
            )
            .await
            .unwrap();
        request
    };
    let db = Fixture::open(&path).await;
    let scheduler = db.schedule();
    let snapshot = db
        .wait_for(request.work_id, |state| {
            matches!(
                state,
                WorkState::Failed {
                    reason: Failure::Permission
                }
            )
        })
        .await;
    assert_eq!(
        snapshot.denial,
        Some(ExecutionDenial {
            reason: GrantDenial::Revoked,
            verify_effects: Some(request.attempt.attempt_id),
        })
    );
    assert!(db.stub.captured_requests().is_empty());
    scheduler.shutdown(Instant::now() + WAIT).await;
}

#[tokio::test]
async fn denied_turn_survives_restart_before_settlement_even_if_policy_is_restored() {
    for reason in [GrantDenial::Revoked, GrantDenial::Expired] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("db");
        let request = {
            let db = Fixture::open(&path).await;
            let request = db.claim().await;
            let policy = db.policy.clone();
            let worker = db.worker_with(Arc::new(move |_, _| {
                match reason {
                    GrantDenial::Revoked => policy.write().revision += 1,
                    GrantDenial::Expired => policy.write().expires_at = Utc::now(),
                }
                Box::pin(async { Ok(Some(MATERIAL.into())) })
            }));
            assert!(worker.deliver(&request).await.is_err());
            assert!(db.stub.captured_requests().is_empty());
            assert!(matches!(
                db.manager.snapshot(request.work_id).await.unwrap().state,
                WorkState::Running { .. }
            ));
            request
        };

        let db = Fixture::open(&path).await;
        let id = request.work_id;
        let turn = db
            .turns
            .get(&request.attempt.turn_id)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(turn.status, TurnStatus::Cancelled(details)
            if details.reason.work_denial() == Some(reason)));
        let scheduler = db.schedule();
        let failed = db
            .wait_for(id, |s| matches!(s, WorkState::Failed { .. }))
            .await;
        assert_eq!(failed.denial.unwrap().reason, reason);
        assert_eq!(db.attempt_events(id).await.0.len(), 1);
        assert!(db.stub.captured_requests().is_empty());
        scheduler.shutdown(Instant::now() + WAIT).await;
    }
}

#[tokio::test]
async fn revoked_or_expired_execution_interrupts_a_blocked_reader_and_frees_the_slot() {
    for reason in [GrantDenial::Revoked, GrantDenial::Expired] {
        let dir = tempdir().unwrap();
        let db = Fixture::open(&dir.path().join("db")).await;
        let id = db.enqueue().await;
        let entered = Arc::new(Notify::new());
        let started = entered.clone();
        let config = db.config(Arc::new(move |work, _| {
            if work == id {
                started.notify_one();
                return Box::pin(std::future::pending());
            }
            Box::pin(async { Ok(Some(MATERIAL.into())) })
        }));
        let scheduler = WorkScheduler::new(config)
            .with_scan_interval(SCAN)
            .start(&CancellationToken::new());
        timeout(WAIT, entered.notified()).await.unwrap();
        let policy = db.policy.read().clone();
        match reason {
            GrantDenial::Revoked => db.authorize(WorkAccess::Deny),
            GrantDenial::Expired => db.policy.write().expires_at = Utc::now(),
        }
        let snapshot = db
            .wait_for(id, |s| matches!(s, WorkState::Failed { .. }))
            .await;
        assert_eq!(snapshot.denial.unwrap().reason, reason);
        assert!(db.stub.captured_requests().is_empty());
        *db.policy.write() = policy;
        let next = db.enqueue().await;
        db.stub.push_response(reply(ready()));
        scheduler.control.wake();
        db.done(next).await;
        assert_eq!(db.attempt_events(id).await.0.len(), 1);
        assert_eq!(db.stub.captured_requests().len(), 1);
        scheduler.shutdown(Instant::now() + WAIT).await;
    }
}

#[tokio::test]
async fn unavailable_policy_defers_recovery_and_result_reads_but_allows_owner_stop() {
    let dir = tempdir().unwrap();
    let db = Fixture::two_slots(&dir.path().join("db")).await;
    let completed = db.claim().await;
    db.stub.push_response(reply(ready()));
    db.worker().deliver(&completed).await.unwrap();
    let missing = db.claim().await;
    let queued = db.enqueue().await;
    let (sync, policy) = watch::channel(false);
    let scheduler = WorkScheduler::new(db.config(materials()))
        .with_scan_interval(SCAN)
        .start_after_policy_sync(&CancellationToken::new(), policy);
    let control = &scheduler.control;
    assert!(matches!(
        control.authorization(OWNER, queued).await,
        Err(SuperAgentError::Grant(GrantError::Unavailable))
    ));
    assert!(control.stop("other", queued, WAIT).await.is_err());
    assert_eq!(
        control.stop(OWNER, queued, WAIT).await.unwrap().state,
        WorkState::Cancelled
    );
    sleep(SCAN * 3).await;
    assert!(db.attempt_events(completed.work_id).await.1.is_empty());
    assert_eq!(
        db.manager.running_request(completed.work_id).await.unwrap(),
        completed
    );
    assert!(
        db.turns
            .get(&missing.attempt.turn_id)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(db.stub.captured_requests().len(), 1);

    db.stub.push_response(reply(ready()));
    sync.send(true).unwrap();
    assert_eq!(db.done(completed.work_id).await, completed.attempt.turn_id);
    assert_eq!(db.done(missing.work_id).await, missing.attempt.turn_id);
    assert_eq!(db.attempt_events(missing.work_id).await.0.len(), 1);
    sync.send(false).unwrap();
    assert!(matches!(
        control.result(OWNER, completed.work_id).await,
        Err(SuperAgentError::Grant(GrantError::Unavailable))
    ));
    sync.send(true).unwrap();
    control
        .authorization(OWNER, completed.work_id)
        .await
        .unwrap();
    assert_eq!(
        control.result(OWNER, completed.work_id).await.unwrap(),
        PRIVATE
    );
    db.authorize(WorkAccess::Deny);
    assert!(matches!(
        control.result(OWNER, completed.work_id).await,
        Err(SuperAgentError::Grant(GrantError::Denied(
            GrantDenial::Revoked
        )))
    ));
    assert_eq!(db.attempt_events(completed.work_id).await.1.len(), 1);
    assert_eq!(db.stub.captured_requests().len(), 2);
    scheduler.shutdown(Instant::now() + WAIT).await;
}

#[tokio::test]
async fn result_checks_policy_again_before_returning_private_text() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    let id = db.enqueue().await;
    let mut config = db.config(materials());
    let current = config.current_grant;
    let deny_after_check = Arc::new(RwLock::new(None::<(bool, GrantError)>));
    let next = deny_after_check.clone();
    config.current_grant = Arc::new(move |work| {
        let mut next = next.write();
        if let Some((checked, error)) = next.as_mut() {
            if *checked {
                return Err(*error);
            }
            *checked = true;
        }
        current(work)
    });
    db.stub.push_response(reply(ready()));
    let scheduler = WorkScheduler::new(config).start(&CancellationToken::new());
    db.done(id).await;
    for expected in [
        GrantError::Unavailable,
        GrantError::Denied(GrantDenial::Revoked),
    ] {
        *deny_after_check.write() = Some((false, expected));
        assert!(matches!(
            scheduler.control.result(OWNER, id).await,
            Err(SuperAgentError::Grant(error)) if error == expected
        ));
    }
    *deny_after_check.write() = None;
    assert_eq!(scheduler.control.result(OWNER, id).await.unwrap(), PRIVATE);
    assert_eq!(db.stub.captured_requests().len(), 1);
    scheduler.shutdown(Instant::now() + WAIT).await;
}

#[tokio::test]
async fn a_policy_change_inside_the_cost_check_precedes_call_reservation() {
    use std::sync::atomic::AtomicUsize;

    for error in [
        GrantError::Unavailable,
        GrantError::Denied(GrantDenial::Revoked),
    ] {
        let dir = tempdir().unwrap();
        let mut db = Fixture::open(&dir.path().join("db")).await;
        db.calls = 1;
        let request = db.claim().await;
        let changed = Arc::new(AtomicBool::new(false));
        let checks = Arc::new(AtomicUsize::new(0));
        let mut billing = cost_hooks(&db.cost);
        billing.guard = {
            let changed = changed.clone();
            let checks = checks.clone();
            Arc::new(move || {
                if checks.fetch_add(1, Ordering::SeqCst) == 0 {
                    changed.store(true, Ordering::Release);
                }
                Ok(())
            })
        };
        let name = LlmEntryName::from("test");
        let client = BillableLlm::new(db.stub.clone(), billing);
        *db.models.write() =
            Arc::new(LlmClientPool::new([(name.clone(), client)].into(), name).unwrap());
        let mut config = db.config(materials());
        let current = config.current_grant;
        config.current_grant = Arc::new(move |id| {
            if changed.swap(false, Ordering::AcqRel) {
                return Err(error);
            }
            current(id)
        });
        let worker = Worker::from_config(config);
        db.stub.push_response(reply(ready()));
        let result = worker.deliver(&request).await;
        let decision = match error {
            GrantError::Unavailable => {
                assert_eq!(result.unwrap(), Delivery::Executed);
                assert_eq!(checks.load(Ordering::SeqCst), 2);
                assert_eq!(db.stub.captured_requests().len(), 1);
                Decision::Completed
            }
            GrantError::Denied(_) => {
                assert!(result.is_err());
                assert_eq!(checks.load(Ordering::SeqCst), 1);
                assert!(db.stub.captured_requests().is_empty());
                Decision::Failed(Failure::Permission)
            }
        };
        assert_eq!(
            worker.settle(&request, WAIT).await.unwrap(),
            Some(Settlement::Applied(decision))
        );
    }
}

#[tokio::test]
async fn unavailable_mid_attempt_waits_in_place_while_other_work_can_finish() {
    let dir = tempdir().unwrap();
    let db = Fixture::two_slots(&dir.path().join("db")).await;
    let a = db.enqueue().await;
    let paused = Arc::new(AtomicBool::new(false));
    let pause = paused.clone();
    let mut config = db.config(Arc::new(move |id, material| {
        if id == a && matches!(material, Material::Input(_)) {
            pause.store(true, Ordering::Release);
        }
        Box::pin(async { Ok(Some(MATERIAL.into())) })
    }));
    let observed = Arc::new(Notify::new());
    let signal = observed.clone();
    let state = paused.clone();
    let current = config.current_grant;
    config.current_grant = Arc::new(move |id| {
        if id == a && state.load(Ordering::Acquire) {
            signal.notify_one();
            return Err(GrantError::Unavailable);
        }
        current(id)
    });
    let scheduler = WorkScheduler::new(config)
        .with_scan_interval(SCAN)
        .start(&CancellationToken::new());
    timeout(WAIT, observed.notified()).await.unwrap();
    let admitted = db.manager.running_request(a).await.unwrap();
    db.stub.push_response(reply(ready()));
    let b = db.enqueue().await;
    scheduler.control.wake();
    db.done(b).await;
    assert_eq!(db.manager.running_request(a).await.unwrap(), admitted);
    assert_eq!(db.stub.captured_requests().len(), 1);
    db.stub.push_response(reply(ready()));
    paused.store(false, Ordering::Release);
    assert_eq!(db.done(a).await, admitted.attempt.turn_id);
    assert_eq!(db.attempt_events(a).await.0.len(), 1);
    assert_eq!(db.stub.captured_requests().len(), 2);
    scheduler.shutdown(Instant::now() + WAIT).await;
}

#[tokio::test]
async fn a_broken_open_turn_does_not_prevent_other_sessions_from_recovering() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let (broken, interrupted, next) = {
        let db = Fixture::two_slots(&path).await;
        let broken = db.claim().await;
        let spec = broken.turn_spec();
        let mut row = baybo_turn::Turn::new(spec.session_id, spec.origin, spec.input, None)
            .to_row()
            .unwrap();
        row.header.id = broken.attempt.turn_id;
        row.input = "{}".into();
        db.store.turn.create(&row).await.unwrap();
        let interrupted = db.claim().await;
        let turn = db
            .turns
            .begin_turn(
                interrupted.attempt.turn_id,
                interrupted.turn_spec(),
                &Default::default(),
            )
            .await
            .unwrap();
        assert!(matches!(turn, TurnStart::Started(_)));
        (broken, interrupted, db.enqueue().await)
    };
    let db = Fixture::two_slots(&path).await;
    assert!(db.turns.list_recoverable().await.is_err());
    let report = TurnRecovery::new(db.store.trace.clone(), db.turns.clone())
        .on_startup()
        .await;
    assert_eq!(report.turns_cancelled, 1);
    db.stub.push_response(reply(ready()));
    let scheduler = db.schedule();
    db.done(next).await;
    assert_eq!(
        db.manager.running_request(broken.work_id).await.unwrap(),
        broken
    );
    let state = db
        .manager
        .snapshot(interrupted.work_id)
        .await
        .unwrap()
        .state;
    assert!(matches!(state, WorkState::Queued { .. }));
    assert_eq!(db.stub.captured_requests().len(), 1);
    scheduler.shutdown(Instant::now() + WAIT).await;
}

#[tokio::test]
async fn missed_terminal_edge_and_bad_earlier_candidates_do_not_hide_later_pages() {
    let dir = tempdir().unwrap();
    let db = Fixture::two_slots(&dir.path().join("db")).await;
    db.policy.write().revision = 2;
    for _ in 0..130 {
        db.enqueue().await;
    }
    sleep(Duration::from_millis(2)).await;
    db.policy.write().revision = 1;
    let bad = db.claim().await;
    let mut conflict = bad.turn_spec();
    conflict.session_id = SessionId::new();
    db.turns
        .cancel_or_create(
            bad.attempt.turn_id,
            conflict,
            baybo_turn::CancelReason::SystemCrash,
        )
        .await
        .unwrap();
    let last = db.claim().await;
    assert!(
        !db.manager
            .candidates(Utc::now(), None)
            .await
            .unwrap()
            .contains(&last.work_id)
    );
    let TurnStart::Started(guard) = db
        .turns
        .begin_turn(last.attempt.turn_id, last.turn_spec(), &Default::default())
        .await
        .unwrap()
    else {
        panic!()
    };
    let scheduler = db.schedule();
    scheduler.control.set_dispatch_enabled(false);
    sleep(SCAN * 2).await;
    let writer = TurnLifecycle::new(db.store.turn.clone());
    let report = WorkerOutput::from_proposal(&last, &ready().to_string()).unwrap();
    writer
        .complete(
            &last.attempt.turn_id,
            TurnOutput::Structured {
                value: serde_json::to_value(report).unwrap(),
            },
        )
        .await
        .unwrap();
    drop(guard);
    assert_eq!(db.done(last.work_id).await, last.attempt.turn_id);
    assert_eq!(db.manager.running_request(bad.work_id).await.unwrap(), bad);
    assert_eq!(db.attempt_events(last.work_id).await.1.len(), 1);
    assert!(db.stub.captured_requests().is_empty());
    let next = db.enqueue().await;
    db.stub.push_response(reply(ready()));
    scheduler.control.set_dispatch_enabled(true);
    db.done(next).await;
    assert_eq!(db.stub.captured_requests().len(), 1);
    scheduler.shutdown(Instant::now() + WAIT).await;
}

#[tokio::test]
async fn stop_only_a_keeps_the_slot_until_child_cleanup_even_when_revoked() {
    let dir = tempdir().unwrap();
    let db = Fixture::two_slots(&dir.path().join("db")).await;
    let a = db.claim().await;
    let TurnStart::Started(root) = db
        .turns
        .begin_turn(a.attempt.turn_id, a.turn_spec(), &Default::default())
        .await
        .unwrap()
    else {
        panic!()
    };
    let (child, cleanup) = db
        .turns
        .begin_fresh(
            TurnSpec {
                session_id: SessionId::new(),
                origin: TriggerKind::SuperAgentWork,
                parent_turn_id: Some(a.attempt.turn_id),
                input: TurnInput::Spawned(SpawnedInput {
                    initial_prompt: vec![],
                }),
            },
            &Default::default(),
        )
        .await
        .unwrap();
    drop(root);
    let b = db.enqueue().await;
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let wait_b = release.clone();
    let started = entered.clone();
    let mut config = db.config(Arc::new(move |id, material| {
        let started = started.clone();
        let wait_b = wait_b.clone();
        Box::pin(async move {
            if id == b && matches!(material, Material::Input(_)) {
                started.notify_one();
                wait_b.notified().await;
            }
            Ok(Some(MATERIAL.into()))
        })
    }));
    let current = config.current_grant;
    config.current_grant = Arc::new(move |id| {
        let mut grant = current(id)?;
        if id == a.work_id {
            grant.agent.access = WorkAccess::Deny;
        }
        Ok(grant)
    });
    let scheduler = WorkScheduler::new(config)
        .with_scan_interval(SCAN)
        .start(&CancellationToken::new());
    timeout(WAIT, entered.notified()).await.unwrap();
    let stop = scheduler
        .control
        .stop(OWNER, a.work_id, WAIT)
        .await
        .unwrap();
    assert_eq!(stop.state, WorkState::Stopping { active: a.attempt });
    let c = db.enqueue().await;
    scheduler.control.wake();
    sleep(SCAN * 2).await;
    assert!(matches!(
        db.manager.snapshot(c).await.unwrap().state,
        WorkState::Queued { .. }
    ));
    scheduler.control.set_dispatch_enabled(false);
    db.stub.push_response(reply(ready()));
    release.notify_one();
    db.done(b).await;
    db.turns
        .cancel(&child, baybo_turn::CancelReason::ParentCancelled, vec![])
        .await
        .unwrap();
    assert!(matches!(
        scheduler
            .control
            .stop(OWNER, a.work_id, Duration::from_millis(100))
            .await
            .unwrap()
            .state,
        WorkState::Stopping { .. }
    ));
    drop(cleanup);
    db.wait_for(a.work_id, |state| *state == WorkState::Cancelled)
        .await;
    assert_eq!(db.stub.captured_requests().len(), 1);
    scheduler.shutdown(Instant::now() + WAIT).await;
}

#[tokio::test]
async fn stop_fences_an_unstarted_turn_and_shutdown_leaves_other_claims_for_recovery() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Fixture::two_slots(&path).await;
    let stopped = db.claim().await;
    db.manager
        .stop(stopped.work_id, OWNER, Utc::now())
        .await
        .unwrap();
    let pending = db.claim().await;
    let entered = Arc::new(Notify::new());
    let started = entered.clone();
    let config = db.config(Arc::new(move |_, _| {
        started.notify_one();
        Box::pin(std::future::pending())
    }));
    let scheduler = WorkScheduler::new(config).start(&CancellationToken::new());
    timeout(WAIT, entered.notified()).await.unwrap();
    db.wait_for(stopped.work_id, |s| *s == WorkState::Cancelled)
        .await;
    assert!(matches!(
        db.turns
            .begin_turn(
                stopped.attempt.turn_id,
                stopped.turn_spec(),
                &Default::default()
            )
            .await
            .unwrap(),
        TurnStart::Terminal(_)
    ));
    let queued = db.enqueue().await;
    scheduler.shutdown(Instant::now() + SCAN).await;
    assert_eq!(
        db.manager.running_request(pending.work_id).await.unwrap(),
        pending
    );
    assert!(matches!(
        db.manager.snapshot(queued).await.unwrap().state,
        WorkState::Queued { .. }
    ));
    assert!(db.stub.captured_requests().is_empty());
    drop(db);

    let db = Fixture::two_slots(&path).await;
    assert_eq!(
        TurnRecovery::new(db.store.trace.clone(), db.turns.clone())
            .on_startup()
            .await
            .turns_cancelled,
        1
    );
    db.stub.push_response(reply(ready()));
    let scheduler = db.schedule();
    db.done(queued).await;
    let retried = db
        .wait_for(pending.work_id, |s| matches!(s, WorkState::Queued { .. }))
        .await;
    let WorkState::Queued { retry_at } = retried.state else {
        panic!()
    };
    assert!(retry_at > Utc::now());
    assert_eq!(retried.remaining, 2);
    assert_eq!(db.stub.captured_requests().len(), 1);
    scheduler.shutdown(Instant::now() + WAIT).await;
}

#[tokio::test]
async fn panicked_worker_waits_for_child_exit_then_recovers_without_restart() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    let id = db.enqueue().await;
    let first = Arc::new(AtomicBool::new(true));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let read: MaterialReader = {
        let entered = entered.clone();
        let release = release.clone();
        Arc::new(move |_, _| {
            let entered = entered.clone();
            let release = release.clone();
            let crash = first.swap(false, Ordering::SeqCst);
            Box::pin(async move {
                if crash {
                    entered.notify_one();
                    release.notified().await;
                    panic!("injected Worker panic");
                }
                Ok(Some(MATERIAL.into()))
            })
        })
    };
    db.stub.push_response(reply(ready()));
    let scheduler = WorkScheduler::new(db.config(read))
        .with_scan_interval(SCAN)
        .start(&CancellationToken::new());
    timeout(WAIT, entered.notified()).await.unwrap();
    let claim = db.manager.running_request(id).await.unwrap();
    let root = claim.attempt.turn_id;
    let (child, guard) = db
        .turns
        .begin_fresh(
            TurnSpec {
                session_id: SessionId::new(),
                origin: TriggerKind::SuperAgentWork,
                parent_turn_id: Some(root),
                input: TurnInput::Spawned(SpawnedInput {
                    initial_prompt: vec![],
                }),
            },
            &Default::default(),
        )
        .await
        .unwrap();
    db.turns
        .cancel(&child, baybo_turn::CancelReason::ParentCancelled, vec![])
        .await
        .unwrap();
    release.notify_one();
    timeout(WAIT, async {
        while db.turns.is_execution_tracked(&root) {
            sleep(SCAN).await;
        }
    })
    .await
    .unwrap();
    sleep(SCAN * 3).await;
    assert_eq!(db.manager.running_request(id).await.unwrap(), claim);
    assert!(!db.turns.get(&root).await.unwrap().unwrap().is_terminal());
    assert!(db.stub.captured_requests().is_empty());
    drop(guard);
    assert_ne!(db.done(id).await, root);
    assert!(
        matches!(db.turns.get(&root).await.unwrap().unwrap().status, TurnStatus::Cancelled(details)
        if details.reason == baybo_turn::CancelReason::SystemCrash)
    );
    assert_eq!(db.attempt_events(id).await.0.len(), 2);
    assert_eq!(db.stub.captured_requests().len(), 1);
    scheduler.shutdown(Instant::now() + WAIT).await;
}

#[tokio::test]
async fn failed_terminal_writes_after_append_require_verification_and_prevent_a_second_append() {
    use baybo_super_agent::intake::EffectEvidence;
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let mut db = Fixture::open(&path).await;
    let intake = db.owner_intake();
    let file = db.paths.work_dir().join("receipt");
    let append = json!({"command": format!("echo once >> '{}'", file.display())});
    let id = db.submit_owner(&intake, "append once").await.work_ids[0];
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        r#"CREATE TRIGGER fail_terminal BEFORE UPDATE ON turns
        WHEN NEW.status_kind IN ('completed','cancelled','failed')
        BEGIN SELECT RAISE(ABORT,'injected terminal write failure'); END"#,
    )
    .unwrap();
    db.tool("Bash", append.clone());
    db.stub.push_response(reply(ready()));
    let scheduler = WorkScheduler::new(db.config(owner_material_reader(intake.clone())))
        .with_scan_interval(SCAN)
        .start(&CancellationToken::new());
    db.wait_for(id, |s| matches!(s, WorkState::Running { .. }))
        .await;
    let request = db.manager.running_request(id).await.unwrap();
    let root = request.attempt.turn_id;
    timeout(WAIT, async {
        while db.stub.captured_requests().len() < 2 || db.turns.is_execution_tracked(&root) {
            sleep(SCAN).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "once\n");
    assert!(!db.turns.get(&root).await.unwrap().unwrap().is_terminal());
    conn.execute_batch("DROP TRIGGER fail_terminal").unwrap();
    let waiting = db
        .wait_for(id, |s| matches!(s, WorkState::WaitingUser { .. }))
        .await;
    assert_eq!(
        waiting.state,
        WorkState::WaitingUser {
            question: Question::VerifyEffects,
            question_id: request.attempt.attempt_id,
        }
    );
    assert_eq!(db.attempt_events(id).await.0.len(), 1);
    db.tool("Bash", append);
    db.stub.push_response(reply(ready()));
    let input = db.echoed(&intake, "verified the entry").await;
    intake
        .confirm_effect(
            input,
            id,
            waiting.version,
            request.attempt.attempt_id,
            EffectEvidence::ConfirmedApplied,
        )
        .await
        .unwrap();
    scheduler.control.wake();
    let stopped = db
        .wait_for(id, |s| {
            matches!(s, WorkState::Failed { .. } | WorkState::Done { .. })
        })
        .await;
    assert_eq!(
        stopped.state,
        WorkState::Failed {
            reason: Failure::Blocked
        }
    );
    assert_eq!(intake.work(id).await.unwrap().access, WorkAccess::ReadOnly);
    assert_eq!(db.attempt_events(id).await.0.len(), 2);
    assert_eq!(std::fs::read_to_string(file).unwrap(), "once\n");
    scheduler.shutdown(Instant::now() + WAIT).await;
}

#[tokio::test]
async fn open_turn_without_a_local_admission_cannot_be_recovered_by_elapsed_time() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    let request = db.claim().await;
    let root = request.attempt.turn_id;
    let start = db
        .turns
        .begin_turn(root, request.turn_spec(), &Default::default())
        .await
        .unwrap();
    assert!(matches!(start, TurnStart::Started(_)));
    drop(start);
    let scheduler = db.schedule();
    sleep(SCAN * 5).await;
    assert_eq!(scheduler.control.pending_exits(), [request.work_id]);
    assert!(!db.turns.get(&root).await.unwrap().unwrap().is_terminal());
    assert_eq!(
        db.manager.running_request(request.work_id).await.unwrap(),
        request
    );
    assert!(db.stub.captured_requests().is_empty());
    scheduler.shutdown(Instant::now() + WAIT).await;
}

async fn start_routing(
    db: &Fixture,
    intake: &Intake,
    read: MaterialReader,
    policy: watch::Receiver<bool>,
) -> (RunningScheduler, AgentSupervisor, broadcast::Receiver<i64>) {
    let (config, supervisor, spawn) = db.config_with_tools(read, |_| {});
    let bound = WorkScheduler::new(config)
        .with_scan_interval(SCAN)
        .bind(&CancellationToken::new(), policy);
    let inbox = bound
        .subscribe_session(
            &db.store.events,
            intake,
            supervisor.clone(),
            spawn,
            Arc::new(Channel::new(
                ChannelType::owner(),
                ChannelKind::Subscribed,
                None,
            )),
        )
        .await
        .unwrap();
    let (_, pushes) = inbox.subscribe_replies();
    (bound.start_owner(inbox, intake.clone()), supervisor, pushes)
}

async fn paused_routing(
    db: &Fixture,
    intake: &Intake,
) -> (RunningScheduler, AgentSupervisor, broadcast::Receiver<i64>) {
    let running = start_routing(
        db,
        intake,
        owner_material_reader(intake.clone()),
        watch::channel(true).1,
    )
    .await;
    running.0.control.set_dispatch_enabled(false);
    running
}

const REPORT_TASK: &str = "Write the weekly report";

async fn queue_report(db: &Fixture, intake: &Intake) -> WorkId {
    db.stub.push_response(reply(
        json!({"kind":"assign","actions":[{"kind":"create","text":REPORT_TASK}]}),
    ));
    create_through_route(intake, REPORT_TASK).await
}

async fn create_through_route(intake: &Intake, text: &str) -> WorkId {
    let a = intake
        .accept(uuid::Uuid::new_v4(), text.into())
        .await
        .unwrap();
    timeout(WAIT, async {
        loop {
            if let [id] = intake
                .receipt(a.receipt_id)
                .await
                .unwrap()
                .receipt
                .work_ids
                .as_slice()
            {
                break *id;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap()
}

async fn handled(intake: &Intake, receipt: EventId) -> HandledAs {
    timeout(WAIT, async {
        loop {
            if let Routing::Decided(d) = intake.routing(receipt).await.unwrap() {
                return d.reply().unwrap();
            }
            sleep(SCAN).await;
        }
    })
    .await
    .unwrap()
}

async fn last_reply(db: &Fixture, intake: &Intake) -> String {
    let rows = db
        .sessions
        .load_active_session_messages(intake.super_agent_session_id())
        .await
        .unwrap();
    let last = rows.last().unwrap();
    assert_eq!(last.role, baybo_model::Role::Assistant);
    baybo_llm::multimodal::extract_text(&last.content)
}

#[tokio::test]
async fn a_late_echo_cannot_confirm_a_prompt_delivered_after_acceptance() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let mut db = Fixture::open(&path).await;
    let intake = db.owner_intake();
    let (scheduler, supervisor, mut pushes) = paused_routing(&db, &intake).await;
    let id = queue_report(&db, &intake).await;
    let sql = rusqlite::Connection::open(&path).unwrap();
    sql.execute_batch(
        r#"CREATE TRIGGER hold_prompt BEFORE INSERT ON event_log
        WHEN NEW.kind='StopPromptDelivered' BEGIN SELECT RAISE(ABORT,'hold prompt'); END;"#,
    )
    .unwrap();
    db.stub
        .push_response(reply(json!({"kind":"stop","target":1})));
    let ask = intake
        .accept(uuid::Uuid::new_v4(), "Stop the weekly report".into())
        .await
        .unwrap();
    assert!(matches!(
        handled(&intake, ask.receipt_id).await,
        HandledAs::StopPrompt { .. }
    ));
    sql.execute_batch(
        r#"CREATE TRIGGER hold_echo BEFORE INSERT ON session_messages
        WHEN NEW.source='super_agent_input' BEGIN SELECT RAISE(ABORT,'hold echo'); END;"#,
    )
    .unwrap();
    db.stub
        .push_response(reply(json!({"kind":"confirm_stop","target":1})));
    let early = intake
        .accept(uuid::Uuid::new_v4(), "Yes, stop it".into())
        .await
        .unwrap();
    assert_eq!(
        intake.routing(early.receipt_id).await.unwrap(),
        Routing::AwaitingEcho
    );
    assert!(pushes.try_recv().is_err());
    sql.execute_batch("DROP TRIGGER hold_prompt").unwrap();
    timeout(WAIT, pushes.recv()).await.unwrap().unwrap();
    sql.execute_batch("DROP TRIGGER hold_echo").unwrap();
    assert_eq!(
        handled(&intake, early.receipt_id).await,
        HandledAs::Clarification
    );
    assert!(matches!(
        db.manager.snapshot(id).await.unwrap().state,
        WorkState::Queued { .. }
    ));
    let requests = db.stub.captured_requests();
    let [ContentBlock::Text(input)] = requests[2].messages.last().unwrap().content.as_slice()
    else {
        panic!()
    };
    assert_eq!(
        serde_json::from_str::<Value>(input).unwrap()["work"][0]["confirmable"],
        false
    );
    scheduler.shutdown(Instant::now() + WAIT).await;
    supervisor.shutdown_all().await;
}

#[tokio::test]
async fn full_intake_settles_rejections_without_blocking_a_targeted_stop() {
    let dir = tempdir().unwrap();
    let mut db = Fixture::open(&dir.path().join("db")).await;
    let intake = db.intake_with_limits(IntakeLimits {
        open_work: 1,
        pending_per_work: 1,
        ..DEFAULT_LIMITS
    });
    let (scheduler, supervisor, mut pushes) = paused_routing(&db, &intake).await;
    let id = queue_report(&db, &intake).await;
    for (text, action) in [
        (
            "Write the monthly report",
            json!({"kind":"create","text":"Write the monthly report"}),
        ),
        (
            "Keep the weekly report to one page",
            json!({"kind":"supplement","target":1,"text":"Keep the weekly report to one page"}),
        ),
    ] {
        db.stub
            .push_response(reply(json!({"kind":"assign","actions":[action]})));
        let receipt = intake
            .accept(uuid::Uuid::new_v4(), text.into())
            .await
            .unwrap();
        timeout(WAIT, pushes.recv()).await.unwrap().unwrap();
        assert_eq!(
            handled(&intake, receipt.receipt_id).await,
            HandledAs::AtCapacity
        );
        assert!(
            last_reply(&db, &intake)
                .await
                .contains("open tasks or pending messages")
        );
    }
    for (text, proposal) in [
        ("Stop the weekly report", json!({"kind":"stop","target":1})),
        ("Yes, stop it", json!({"kind":"confirm_stop","target":1})),
    ] {
        db.stub.push_response(reply(proposal));
        intake
            .accept(uuid::Uuid::new_v4(), text.into())
            .await
            .unwrap();
        timeout(WAIT, pushes.recv()).await.unwrap().unwrap();
    }
    let work = db.manager.snapshot(id).await.unwrap();
    assert_eq!(work.state, WorkState::Cancelled);
    assert_eq!(work.input_seq, 1);
    assert_eq!(intake.page(None, 2).await.unwrap().items.len(), 1);
    assert_eq!(db.stub.captured_requests().len(), 5);
    scheduler.shutdown(Instant::now() + WAIT).await;
    supervisor.shutdown_all().await;
}

#[tokio::test]
async fn route_recovers_local_exit_after_failed_terminal_writes_without_restart() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let mut db = Fixture::open(&path).await;
    let intake = db.owner_intake();
    let (scheduler, supervisor, mut pushes) = paused_routing(&db, &intake).await;
    let sql = rusqlite::Connection::open(&path).unwrap();
    sql.execute_batch(
        r#"CREATE TRIGGER fail_terminal BEFORE UPDATE ON turns
        WHEN NEW.status_kind IN ('completed','cancelled','failed')
        BEGIN SELECT RAISE(ABORT,'hold terminal write'); END;"#,
    )
    .unwrap();
    for text in ["Uncommitted reply", "Retry succeeded"] {
        db.stub
            .push_response(reply(json!({"kind":"reply","text":text})));
    }
    let receipt = intake
        .accept(uuid::Uuid::new_v4(), "Hello".into())
        .await
        .unwrap();
    let first = route::turn_id(receipt.receipt_id, 1);
    timeout(WAIT, async {
        while db.stub.captured_requests().is_empty() || db.turns.is_execution_tracked(&first) {
            sleep(SCAN).await;
        }
    })
    .await
    .unwrap();
    assert!(!db.turns.get(&first).await.unwrap().unwrap().is_terminal());
    sql.execute_batch("DROP TRIGGER fail_terminal").unwrap();
    timeout(WAIT, pushes.recv()).await.unwrap().unwrap();
    assert!(matches!(
        db.turns.get(&first).await.unwrap().unwrap().status,
        TurnStatus::Cancelled(_)
    ));
    let Routing::Decided(d) = intake.routing(receipt.receipt_id).await.unwrap() else {
        panic!()
    };
    assert!(matches!(
        d.origin,
        intake::DecisionOrigin::Route { attempt: 2, .. }
    ));
    queue_report(&db, &intake).await;
    assert_eq!(db.stub.captured_requests().len(), 3);
    scheduler.shutdown(Instant::now() + WAIT).await;
    supervisor.shutdown_all().await;
}

#[tokio::test]
async fn an_untracked_route_without_proof_of_local_exit_is_left_alone() {
    let dir = tempdir().unwrap();
    let mut db = Fixture::open(&dir.path().join("db")).await;
    let intake = db.owner_intake();
    let echo = db.echoed(&intake, "Still in progress").await;
    let context = intake.route_context(echo, vec![], false).await.unwrap();
    let id = route::turn_id(echo.source.id, 1);
    let spec = TurnSpec {
        session_id: intake.super_agent_session_id().clone(),
        origin: TriggerKind::SuperAgentSession,
        parent_turn_id: None,
        input: TurnInput::SuperAgentRoute(context.request(1).unwrap().0),
    };
    let start = db
        .turns
        .begin_turn(id, spec, &Default::default())
        .await
        .unwrap();
    assert!(matches!(start, TurnStart::Started(_)));
    drop(start);
    assert!(!db.turns.is_execution_tracked(&id));

    let (scheduler, supervisor, mut pushes) = paused_routing(&db, &intake).await;
    db.stub
        .push_response(reply(json!({"kind":"reply","text":"Hello"})));
    let next = intake
        .accept(uuid::Uuid::new_v4(), "Hello".into())
        .await
        .unwrap();
    timeout(WAIT, pushes.recv()).await.unwrap().unwrap();
    assert_eq!(handled(&intake, next.receipt_id).await, HandledAs::Reply);
    assert!(!db.turns.get(&id).await.unwrap().unwrap().is_terminal());
    assert_eq!(
        intake.routing(echo.source.id).await.unwrap(),
        Routing::Ready(echo)
    );
    assert_eq!(db.stub.captured_requests().len(), 1);
    scheduler.shutdown(Instant::now() + WAIT).await;
    supervisor.shutdown_all().await;
}

#[tokio::test]
async fn unavailable_notice_policy_does_not_block_a_new_route_or_replay_its_push() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let mut db = Fixture::open(&path).await;
    let intake = db.owner_intake();
    let (scheduler, supervisor, mut first_pushes) = start_routing(
        &db,
        &intake,
        owner_material_reader(intake.clone()),
        watch::channel(true).1,
    )
    .await;
    let sql = rusqlite::Connection::open(&path).unwrap();
    sql.execute_batch(
        r#"CREATE TRIGGER hold_notice BEFORE INSERT ON session_messages
        WHEN NEW.source='work_notification' BEGIN SELECT RAISE(ABORT,'hold notice'); END;"#,
    )
    .unwrap();
    db.stub.push_response(reply(
        json!({"kind":"assign","actions":[{"kind":"create","text":REPORT_TASK}]}),
    ));
    db.stub.push_response(reply(ready()));
    db.stub
        .push_response(reply(json!({"kind":"reply","text":"Good to see you!"})));
    let work = create_through_route(&intake, REPORT_TASK).await;
    db.done(work).await;
    // Drain the original Actor before lifting the insert barrier. Its prepared
    // notification could already have passed the live grant check.
    scheduler.shutdown(Instant::now() + WAIT).await;
    supervisor.shutdown_all().await;
    assert!(first_pushes.try_recv().is_err());
    sql.execute_batch("DROP TRIGGER hold_notice").unwrap();
    let (ready_policy, policy) = watch::channel(false);
    let (scheduler, supervisor, mut pushes) =
        start_routing(&db, &intake, owner_material_reader(intake.clone()), policy).await;
    let b = intake
        .accept(uuid::Uuid::new_v4(), "Hello".into())
        .await
        .unwrap();
    let pushed = timeout(WAIT, pushes.recv()).await.unwrap().unwrap();
    let reply_ordinal: i64 = sql
        .query_row(
            "SELECT ordinal FROM session_messages WHERE source='super_agent_reply'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pushed, reply_ordinal);
    assert!(
        matches!(intake.routing(b.receipt_id).await.unwrap(), Routing::Decided(d)
        if d.reply() == Some(baybo_super_agent::intake::HandledAs::Reply))
    );
    let trace = db
        .query()
        .load_turn_trace(&route::turn_id(b.receipt_id, 1))
        .await
        .unwrap();
    assert!(trace.turn.final_result.is_none());
    assert_eq!(trace.steps.len(), 1);
    let spans = format!("{:?}", trace.steps[0].spans);
    for text in [
        "Hello",
        "Good to see you!",
        REPORT_TASK,
        PRIVATE,
        "private thinking",
    ] {
        assert!(!spans.contains(text));
    }
    ready_policy.send(true).unwrap();
    let delivered = timeout(WAIT, pushes.recv()).await.unwrap().unwrap();
    assert!(delivered > reply_ordinal);
    scheduler.shutdown(Instant::now() + WAIT).await;
    supervisor.shutdown_all().await;
    assert!(pushes.try_recv().is_err());
    assert_eq!(db.stub.captured_requests().len(), 3);
}

#[tokio::test]
async fn full_worker_pool_still_routes_status_and_confirmed_stop_for_queued_c() {
    let dir = tempdir().unwrap();
    let mut db = Fixture::open(&dir.path().join("db")).await;
    let intake = db.owner_intake();
    let read: MaterialReader = Arc::new(|_, _| Box::pin(std::future::pending()));
    let (scheduler, supervisor, mut pushes) =
        start_routing(&db, &intake, read, watch::channel(true).1).await;
    let mut ids = Vec::new();
    for text in [
        REPORT_TASK,
        "Compile the meeting minutes",
        "Draft a schedule",
    ] {
        db.stub.push_response(reply(
            json!({"kind":"assign","actions":[{"kind":"create","text":text}]}),
        ));
        let id = create_through_route(&intake, text).await;
        if ids.len() < 2 {
            db.wait_for(id, |s| matches!(s, WorkState::Running { .. }))
                .await;
        }
        ids.push(id);
    }
    assert!(matches!(
        db.manager.snapshot(ids[2]).await.unwrap().state,
        WorkState::Queued { .. }
    ));
    for (text, proposal) in [
        (
            "How are things going?",
            json!({"kind":"status","targets":[]}),
        ),
        (
            "Stop drafting the schedule",
            json!({"kind":"stop","reference":"schedule","target":1}),
        ),
        ("Yes, stop it", json!({"kind":"confirm_stop","target":1})),
    ] {
        db.stub.push_response(reply(proposal));
        intake
            .accept(uuid::Uuid::new_v4(), text.into())
            .await
            .unwrap();
        timeout(WAIT, pushes.recv()).await.unwrap().unwrap();
    }
    assert_eq!(
        db.manager.snapshot(ids[2]).await.unwrap().state,
        WorkState::Cancelled
    );
    assert!(db.attempt_events(ids[2]).await.0.is_empty());
    for id in &ids[..2] {
        assert!(matches!(
            db.manager.snapshot(*id).await.unwrap().state,
            WorkState::Running { .. }
        ));
        scheduler.control.stop(OWNER, *id, WAIT).await.unwrap();
    }
    scheduler.shutdown(Instant::now() + WAIT).await;
    supervisor.shutdown_all().await;
    assert_eq!(db.stub.captured_requests().len(), 6);
}

#[tokio::test]
async fn authorization_lost_after_decision_withholds_guarded_reply_and_keeps_owner_stop() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let mut db = Fixture::open(&path).await;
    let intake = db.owner_intake();
    let (scheduler, supervisor, mut pushes) = start_routing(
        &db,
        &intake,
        owner_material_reader(intake.clone()),
        watch::channel(true).1,
    )
    .await;
    db.stub.push_response(reply(
        json!({"kind":"assign","actions":[{"kind":"create","text":REPORT_TASK}]}),
    ));
    db.stub.push_response(reply(
        json!({"outcome":"NeedInput","question":"Material","body":"A confidential question"}),
    ));
    let id = create_through_route(&intake, REPORT_TASK).await;
    timeout(WAIT, pushes.recv()).await.unwrap().unwrap();
    let sql = rusqlite::Connection::open(&path).unwrap();
    sql.execute_batch(
        r#"CREATE TRIGGER hold_reply BEFORE INSERT ON session_messages
        WHEN NEW.source='super_agent_reply' BEGIN SELECT RAISE(ABORT,'hold'); END;"#,
    )
    .unwrap();
    db.stub.push_response(reply(
        json!({"kind":"reply","text":"An undelivered confidential reply"}),
    ));
    let b = intake
        .accept(uuid::Uuid::new_v4(), "Can you explain that again?".into())
        .await
        .unwrap();
    assert_eq!(handled(&intake, b.receipt_id).await, HandledAs::Reply);
    scheduler.shutdown(Instant::now() + WAIT).await;
    supervisor.shutdown_all().await;
    assert!(pushes.try_recv().is_err());
    db.policy.write().revision += 1;
    sql.execute_batch("DROP TRIGGER hold_reply").unwrap();
    let (scheduler, supervisor, mut pushes) = start_routing(
        &db,
        &intake,
        owner_material_reader(intake.clone()),
        watch::channel(true).1,
    )
    .await;
    timeout(WAIT, pushes.recv()).await.unwrap().unwrap();
    let last = last_reply(&db, &intake).await;
    assert!(
        last.contains("access to a related task has changed") && !last.contains("confidential")
    );
    for (text, proposal) in [
        ("Stop the weekly report", json!({"kind":"stop","target":1})),
        ("Yes, stop it", json!({"kind":"confirm_stop","target":1})),
    ] {
        db.stub.push_response(reply(proposal));
        intake
            .accept(uuid::Uuid::new_v4(), text.into())
            .await
            .unwrap();
        timeout(WAIT, pushes.recv()).await.unwrap().unwrap();
    }
    assert_eq!(
        db.manager.snapshot(id).await.unwrap().state,
        WorkState::Cancelled
    );
    for call in &db.stub.captured_requests()[3..] {
        assert!(!format!("{:?}", call.messages).contains("confidential"));
    }
    scheduler.shutdown(Instant::now() + WAIT).await;
    supervisor.shutdown_all().await;
}
