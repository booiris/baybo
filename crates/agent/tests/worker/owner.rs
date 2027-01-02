use super::*;
use baybo_agent::actor::super_agent_session::{SuperAgentSessionConfig, SuperAgentSessionInbox};
use baybo_agent::runtime::intake::{accepted_input_reader, owner_material_reader};
use baybo_channels::{Channel, ChannelKind};
use baybo_model::ChannelType;
use baybo_model::event_log::EventPosition;
use baybo_store::work::{NotificationRequested, intake::SuperAgentInputAccepted};
use baybo_super_agent::intake::{
    ClientEventId, DEFAULT_LIMITS, EchoedInput, EffectEvidence, Intake, IntakeConfig, IntakeLimits,
    Receipt, Routing, WorkAction, WorkStatus,
    test_support::{create_work, echo},
};
use baybo_tools::{Tool, ToolContext, ToolOutput, test_support::EchoTool};
use tokio::sync::Notify;

#[derive(Default)]
struct Pause {
    entered: Notify,
    resume: Notify,
}

#[async_trait::async_trait]
impl Tool for Pause {
    fn name(&self) -> &str {
        "Pause"
    }
    fn description(&self) -> String {
        "Wait for the test".into()
    }
    fn parameters_schema(&self) -> serde_json::Value {
        json!({"type":"object"})
    }
    async fn execute(
        &self,
        _: serde_json::Value,
        _: &ToolContext,
    ) -> baybo_tools::Result<ToolOutput> {
        self.entered.notify_one();
        self.resume.notified().await;
        Ok(ToolOutput::Text("done".into()))
    }
}

impl Fixture {
    pub(super) fn owner_intake(&mut self) -> Intake {
        self.intake_with_limits(DEFAULT_LIMITS)
    }

    pub(super) fn intake_with_limits(&mut self, limits: IntakeLimits) -> Intake {
        let policy = self.policy.clone();
        self.intake_with_policy(limits, Arc::new(move |_| Ok(policy.read().clone())))
    }

    fn intake_with_policy(&mut self, limits: IntakeLimits, current_grant: CurrentGrant) -> Intake {
        self.manager = SuperAgentManager::new(
            self.store.work.clone(),
            EventScope(format!("super-agent/fixture/{OWNER}")),
            NonZeroU32::new(2).unwrap(),
        );
        let policy = self.policy.clone();
        policy.write().agent.channel = baybo_model::ChannelType::owner();
        policy.write().agent.access = WorkAccess::Inherit;
        policy.write().project_run = None;
        Intake::from_config(IntakeConfig {
            manager: self.manager.clone(),
            owner: OWNER.into(),
            workspace: self.paths.root().to_owned(),
            limits,
            current_grant,
            attempt_limit: NonZeroU32::new(5).unwrap(),
            calls_per_attempt: NonZeroU32::new(self.calls).unwrap(),
            retry_limit: 1,
        })
        .unwrap()
    }

    async fn claim_receipt(&self, receipt: &Receipt) -> ExecutionRequest {
        let grant = self.policy.read().clone();
        self.manager
            .claim(receipt.work_ids[0], &grant, Utc::now())
            .await
            .unwrap()
            .unwrap()
    }

    fn pausing_worker(&self, intake: &Intake) -> (Worker, Arc<Pause>) {
        let pause = Arc::new(Pause::default());
        let (config, _, _) =
            self.config_with_tools(owner_material_reader(intake.clone()), |tools| {
                tools.register(pause.clone(), EchoTool::new(pause.name()).manifest());
            });
        (Worker::from_config(config), pause)
    }
}

#[tokio::test]
async fn material_denial_survives_immediate_policy_restoration() {
    let dir = tempdir().unwrap();
    let mut db = Fixture::open(&dir.path().join("db")).await;
    let policy = db.policy.clone();
    let deny_once = Arc::new(AtomicBool::new(false));
    let intake = db.intake_with_policy(DEFAULT_LIMITS, {
        let deny_once = deny_once.clone();
        Arc::new(move |_| {
            if deny_once.swap(false, Ordering::AcqRel) {
                return Err(GrantError::Denied(GrantDenial::Revoked));
            }
            Ok(policy.read().clone())
        })
    });
    let receipt = db.submit_owner(&intake, "read this once").await;
    let request = db.claim_receipt(&receipt).await;
    let worker = db.worker_with(owner_material_reader(intake));
    deny_once.store(true, Ordering::Release);
    assert!(worker.deliver(&request).await.is_err());
    assert!(!deny_once.load(Ordering::Acquire));
    assert_eq!(
        worker.settle(&request, WAIT).await.unwrap(),
        Some(Settlement::Applied(Decision::Failed(Failure::Permission)))
    );
    let snapshot = db.manager.snapshot(request.work_id).await.unwrap();
    assert_eq!(snapshot.denial.unwrap().reason, GrantDenial::Revoked);
    assert_eq!(db.attempt_events(request.work_id).await.0.len(), 1);
    assert!(db.stub.captured_requests().is_empty());
}

#[tokio::test]
async fn policy_pause_during_material_read_resumes_the_same_attempt() {
    let dir = tempdir().unwrap();
    let mut db = Fixture::open(&dir.path().join("db")).await;
    let policy = db.policy.clone();
    let paused = Arc::new(AtomicBool::new(false));
    let unavailable = Arc::new(Notify::new());
    let intake = db.intake_with_policy(DEFAULT_LIMITS, {
        let paused = paused.clone();
        let unavailable = unavailable.clone();
        Arc::new(move |_| {
            if paused.load(Ordering::Acquire) {
                unavailable.notify_one();
                return Err(GrantError::Unavailable);
            }
            Ok(policy.read().clone())
        })
    });
    let receipt = db.submit_owner(&intake, "read this once").await;
    let request = db.claim_receipt(&receipt).await;
    let worker = db.worker_with(owner_material_reader(intake));
    db.stub.push_response(reply(ready()));
    paused.store(true, Ordering::Release);
    let restore = async {
        tokio::time::timeout(WAIT, unavailable.notified())
            .await
            .unwrap();
        assert!(db.stub.captured_requests().is_empty());
        paused.store(false, Ordering::Release);
    };
    let (delivery, ()) = tokio::join!(worker.deliver(&request), restore);
    assert_eq!(delivery.unwrap(), Delivery::Executed);
    assert_eq!(
        worker.settle(&request, WAIT).await.unwrap(),
        Some(Settlement::Applied(Decision::Completed))
    );
    assert_eq!(db.attempt_events(request.work_id).await.0.len(), 1);
    assert_eq!(db.stub.captured_requests().len(), 1);
}

impl Fixture {
    pub(super) async fn echoed(&self, intake: &Intake, text: &str) -> EchoedInput {
        let receipt = intake
            .accept(uuid::Uuid::new_v4(), text.into())
            .await
            .unwrap();
        echo(intake, &self.sessions, receipt.receipt_id).await
    }

    pub(super) async fn submit_owner(&self, intake: &Intake, text: &str) -> Receipt {
        let input = self.echoed(intake, text).await;
        intake
            .assign_input(input, vec![create_work()])
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn inbox_recovers_committed_owner_input_after_restart_and_grant_expiry() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let original = "6EAF3498-4138-4E3F-A5AC-E46C19342F4E";
    let text = "review after restart";
    let receipt = {
        let mut db = Fixture::open(&path).await;
        let key = ClientEventId::try_from(original.to_owned()).unwrap();
        db.owner_intake().accept(key, text.into()).await.unwrap()
    };
    let mut db = Fixture::open(&path).await;
    let intake = db.owner_intake();
    db.policy.write().expires_at = Utc::now();
    assert!(receipt.work_ids.is_empty());
    assert_eq!(
        intake.routing(receipt.receipt_id).await.unwrap(),
        Routing::AwaitingEcho
    );
    assert!(
        intake
            .pending_inputs(EventPosition::default(), 10)
            .await
            .unwrap()
            .is_empty()
    );
    let key = uuid::Uuid::parse_str(original).unwrap();
    let retry = intake.accept(key, text.into()).await.unwrap();
    assert_eq!(retry, receipt);
    let id = intake.super_agent_session_id().clone();
    let (_config, supervisor, spawn) =
        db.config_with_tools(owner_material_reader(intake.clone()), |_| {});
    let inbox = SuperAgentSessionInbox::subscribe(
        &db.store.events,
        SuperAgentSessionConfig {
            super_agent_session_id: id.clone(),
            owner: OWNER.into(),
            sessions: db.sessions.clone(),
            manager: db.manager.clone(),
            current_grant: Arc::new(|_| panic!("owner input needs no Worker grant")),
            read_result: Arc::new(|_, _| panic!("no result")),
            read_reply: Arc::new(|_| panic!("no route")),
            supervisor: supervisor.clone(),
            spawn,
            channel: Arc::new(Channel::new(
                ChannelType::owner(),
                ChannelKind::Subscribed,
                None,
            )),
        },
        accepted_input_reader(intake.clone()),
    )
    .unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("CREATE TRIGGER lose_ack BEFORE INSERT ON event_checkpoints BEGIN SELECT RAISE(ABORT,'lost ack'); END").unwrap();
    assert!(inbox.process_page(10).await.is_err());
    let pending = intake
        .pending_inputs(EventPosition::default(), 10)
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].source.id, receipt.receipt_id);
    assert_eq!(intake.read_pending(pending[0]).await.unwrap().text, text);
    conn.execute_batch("DROP TRIGGER lose_ack").unwrap();
    assert_eq!(inbox.process_page(10).await.unwrap(), 1);
    assert_eq!(inbox.process_page(10).await.unwrap(), 0);
    let history = db
        .sessions
        .chat_history(&id, &ChannelType::owner(), OWNER)
        .await
        .unwrap()
        .unwrap();
    let rows = history.since(-1, 10).await.unwrap();
    let mut delivered = rows.into_iter().filter(|row| row.delivery.is_some());
    let row = delivered.next().unwrap();
    assert!(delivered.next().is_none());
    assert_eq!(row.delivery.unwrap().source, receipt.receipt_id);
    assert_eq!(pending[0].ordinal, row.ordinal);
    assert_eq!(
        intake
            .pending_inputs(EventPosition::default(), 10)
            .await
            .unwrap(),
        pending
    );
    let mut cold = Fixture::open(&path).await;
    let restored = cold.owner_intake();
    assert_eq!(
        restored
            .pending_inputs(EventPosition::default(), 10)
            .await
            .unwrap(),
        pending
    );
    assert_eq!(restored.read_pending(pending[0]).await.unwrap().text, text);
    assert!(cold.turns.list(None).await.unwrap().is_empty());
    assert_eq!(
        history.message_ordinal(original).await.unwrap(),
        Some(row.ordinal)
    );
    assert_eq!(
        row.message,
        ChatMessage::super_agent_input(vec![ContentBlock::Text(text.into())])
            .with_platform_msg_id(original)
    );
    assert!(db.stub.captured_requests().is_empty());
    supervisor.shutdown_all().await;
}

#[tokio::test]
async fn two_real_claims_allow_a_queued_stop_and_cold_settlement_without_inference() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let (a, b) = {
        let mut db = Fixture::open(&path).await;
        let intake = db.owner_intake();
        let (worker, pause) = db.pausing_worker(&intake);
        let a = db.submit_owner(&intake, "review alpha").await;
        let first = db.claim_receipt(&a).await;
        db.tool(pause.name(), json!({}));
        let other_inputs = async {
            tokio::time::timeout(WAIT, pause.entered.notified())
                .await
                .unwrap();
            let b = db.submit_owner(&intake, "review beta").await;
            let second = db.claim_receipt(&b).await;
            let c = db.submit_owner(&intake, "review gamma").await;
            let grant = db.policy.read().clone();
            assert!(
                db.manager
                    .claim(c.work_ids[0], &grant, Utc::now())
                    .await
                    .unwrap()
                    .is_none()
            );
            assert_eq!(worker.stop(c.work_ids[0], WAIT).await.unwrap(), None);
            assert_eq!(
                intake.receipt(c.receipt_id).await.unwrap().work[0].status,
                WorkStatus::Cancelled {
                    needs_effect_verification: false
                }
            );
            let cancelled = db
                .store
                .work
                .load(intake.scope(), c.work_ids[0])
                .await
                .unwrap()
                .unwrap();
            assert!(
                db.turns
                    .list_by_session(&cancelled.session_id, None)
                    .await
                    .unwrap()
                    .is_empty()
            );

            let work_id = a.work_ids[0];
            let version = db.manager.snapshot(work_id).await.unwrap().version;
            let input = db.echoed(&intake, "alpha revision").await;
            intake
                .assign_input(input, vec![WorkAction::Supplement { work_id, version }])
                .await
                .unwrap();
            assert_eq!(
                db.manager.running_request(a.work_ids[0]).await.unwrap(),
                first
            );
            db.stub.push_response(reply(ready()));
            assert_eq!(worker.deliver(&second).await.unwrap(), Delivery::Executed);
            db.stub.push_response(reply(ready()));
            pause.resume.notify_one();
            b
        };
        let (delivery, b) = tokio::join!(worker.deliver(&first), other_inputs);
        assert_eq!(delivery.unwrap(), Delivery::Executed);
        assert_eq!(
            worker.settle(&first, WAIT).await.unwrap(),
            Some(Settlement::Applied(Decision::Queued))
        );
        assert!(worker.result(a.work_ids[0]).await.is_err());
        let calls = db.stub.captured_requests();
        assert_eq!(calls.len(), 3);
        let beta = serde_json::to_string(&calls[1].messages).unwrap();
        assert!(beta.contains("review beta") && !beta.contains("review alpha"));
        (a, b)
    };
    let mut db = Fixture::open(&path).await;
    let intake = db.owner_intake();
    let worker = db.worker_with(owner_material_reader(intake.clone()));
    let second = db.manager.running_request(b.work_ids[0]).await.unwrap();
    assert_eq!(
        worker.settle(&second, WAIT).await.unwrap(),
        Some(Settlement::Applied(Decision::Completed))
    );
    assert_eq!(worker.result(b.work_ids[0]).await.unwrap(), PRIVATE);
    assert!(db.stub.captured_requests().is_empty());
    let history = db.store.events.replay(intake.scope().clone());
    let events = history
        .read(
            EventPosition::default(),
            history.head().await.unwrap(),
            None,
            64,
        )
        .await
        .unwrap();
    let accepted: Vec<_> = events
        .iter()
        .filter_map(|e| {
            e.decode::<SuperAgentInputAccepted>()
                .unwrap()
                .map(|input| (e.reference, input))
        })
        .collect();
    assert_eq!(accepted.len(), 4);
    let notifications: Vec<_> = events
        .iter()
        .filter_map(|e| {
            e.decode::<NotificationRequested>()
                .unwrap()
                .map(|notice| (e.reference, notice))
        })
        .collect();
    assert_eq!(notifications.len(), 1);
    let (notice_id, notice) = &notifications[0];
    assert_eq!(notice.work_id, b.work_ids[0]);
    let (source, input) = accepted
        .iter()
        .find(|(_, input)| input.receipt_id == b.receipt_id)
        .unwrap();
    assert!(source.position < notice_id.position);
    assert_eq!(input.super_agent_session_id, notice.super_agent_session_id);
    let restored = intake.read_accepted_input(*source, input).await.unwrap();
    assert_eq!(restored.text, "review beta");
    assert_eq!(source.id, b.receipt_id);
    assert_eq!(
        intake.work(b.work_ids[0]).await.unwrap().version,
        notice.result_version
    );
    eprintln!(
        "client={} receipt={} work={} attempt={} turn={} notification={}",
        restored.client_event_id,
        b.receipt_id,
        b.work_ids[0],
        second.attempt.attempt_id,
        second.attempt.turn_id,
        notice_id.id,
    );
    let next = db.claim_receipt(&a).await;
    assert_eq!(next.attempt.after_seq, 1);
    db.stub.push_response(reply(ready()));
    worker.deliver(&next).await.unwrap();
    assert!(
        serde_json::to_string(&db.stub.captured_requests()[0].messages)
            .unwrap()
            .contains("alpha revision")
    );
    assert_eq!(
        worker.settle(&next, WAIT).await.unwrap(),
        Some(Settlement::Applied(Decision::Completed))
    );
    for _ in 0..3 {
        assert!(
            db.manager
                .candidates(Utc::now(), None)
                .await
                .unwrap()
                .is_empty()
        );
    }
    assert_eq!(db.stub.captured_requests().len(), 1);
}

#[tokio::test]
async fn stopping_one_turn_keeps_its_slot_until_exit_and_lets_the_other_finish() {
    let dir = tempdir().unwrap();
    let mut db = Fixture::open(&dir.path().join("db")).await;
    let intake = db.owner_intake();
    let (worker, pause) = db.pausing_worker(&intake);
    let a = db
        .claim_receipt(&db.submit_owner(&intake, "first").await)
        .await;
    let baybo_turn::TurnStart::Started(guard) = db
        .turns
        .begin_turn(a.attempt.turn_id, a.turn_spec(), &Default::default())
        .await
        .unwrap()
    else {
        panic!("expected a live first turn")
    };
    let b = db
        .claim_receipt(&db.submit_owner(&intake, "second").await)
        .await;
    db.tool(pause.name(), json!({}));
    let stop_only_a = async {
        tokio::time::timeout(WAIT, pause.entered.notified())
            .await
            .unwrap();
        assert_eq!(
            worker.stop(a.work_id, Duration::ZERO).await.unwrap(),
            Some(TurnIdle::TimedOut)
        );
        assert_eq!(
            intake.work(a.work_id).await.unwrap().status,
            WorkStatus::Stopping
        );
        assert_eq!(db.manager.running_request(b.work_id).await.unwrap(), b);
        let c = db.submit_owner(&intake, "third").await;
        let grant = db.policy.read().clone();
        assert!(
            db.manager
                .claim(c.work_ids[0], &grant, Utc::now())
                .await
                .unwrap()
                .is_none()
        );
        worker.stop(c.work_ids[0], WAIT).await.unwrap();
        db.stub.push_response(reply(ready()));
        pause.resume.notify_one();
    };
    let (delivered, ()) = tokio::join!(worker.deliver(&b), stop_only_a);
    assert_eq!(delivered.unwrap(), Delivery::Executed);
    assert_eq!(
        worker.settle(&b, WAIT).await.unwrap(),
        Some(Settlement::Applied(Decision::Completed))
    );
    assert_eq!(worker.result(b.work_id).await.unwrap(), PRIVATE);
    db.authorize(WorkAccess::Deny);
    assert!(!intake.work(a.work_id).await.unwrap().authorized);
    drop(guard);
    assert_eq!(
        worker.stop(a.work_id, WAIT).await.unwrap(),
        Some(TurnIdle::Exited)
    );
    assert_eq!(
        intake.work(a.work_id).await.unwrap().status,
        WorkStatus::Cancelled {
            needs_effect_verification: false
        }
    );
    assert_eq!(db.stub.captured_requests().len(), 2);
}

#[tokio::test]
async fn verification_reader_supplies_only_the_bound_owner_evidence() {
    let dir = tempdir().unwrap();
    let mut db = Fixture::open(&dir.path().join("db")).await;
    let intake = db.owner_intake();
    let a = db.submit_owner(&intake, "check the previous effect").await;
    let req = db.claim_receipt(&a).await;
    db.manager
        .settle(
            a.work_ids[0],
            req.attempt,
            Execution::UncertainEffects,
            &req.grant,
            Utc::now(),
        )
        .await
        .unwrap();
    let input = db.echoed(&intake, "ledger shows the completed entry").await;
    intake
        .confirm_effect(
            input,
            req.work_id,
            db.manager.snapshot(req.work_id).await.unwrap().version,
            req.attempt.attempt_id,
            EffectEvidence::ConfirmedApplied,
        )
        .await
        .unwrap();
    let next = db.claim_receipt(&a).await;
    assert_eq!(next.grant.agent.access, WorkAccess::ReadOnly);
    let reader = owner_material_reader(intake);
    let proof = next.verification.clone().unwrap();
    assert!(
        reader(WorkId::new(), Material::Verification(proof))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        reader(
            a.work_ids[0],
            Material::ProjectSummary(IssueRunId::from("other"))
        )
        .await
        .unwrap()
        .is_none()
    );
    let worker = db.worker_with(reader);
    db.stub.push_response(reply(ready()));
    worker.deliver(&next).await.unwrap();
    let calls = db.stub.captured_requests();
    let prompt = serde_json::to_string(&calls[0].messages).unwrap();
    assert_eq!(
        prompt.matches("ledger shows the completed entry").count(),
        1
    );
    assert!(prompt.contains("Owner confirmed the effect occurred."));
    assert_eq!(
        worker.settle(&next, WAIT).await.unwrap(),
        Some(Settlement::Applied(Decision::Completed))
    );
}
