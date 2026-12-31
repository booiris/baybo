//! File-backed local delivery. The test-only echo producer stands in for intake.
use super::*;
use baybo_agent::actor::super_agent_session::{
    SUPER_AGENT_SESSION_CONSUMER, SUPER_AGENT_SESSION_SUBSCRIPTION_VERSION,
    SuperAgentSessionDelivery, SuperAgentSessionDeliveryConfig, SuperAgentSessionEcho,
    SuperAgentSessionEchoReader,
};
use baybo_channels::{Channel, ChannelKind};
use baybo_model::event_log::{EventPosition, EventRef, EventSubject};
use baybo_model::{ChannelType, Role};
use baybo_store::event_log::{Event, EventSubscription, LoggedEvent};
use baybo_store::work::{NotificationRequested, NotificationSuppressed, SuppressionReason};
use baybo_turn::{TurnInput, TurnPhase};
use rusqlite::Connection;

const CLIENT: &str = "client-7";
const ECHO: &str = "/stop is literal owner text";
const LIMIT: usize = 64;

#[derive(serde::Serialize, serde::Deserialize, PartialEq)]
struct EchoRequest {
    receipt: EventId,
}

impl Event for EchoRequest {
    const PRODUCER: &'static str = "test-intake";
    const KIND: &'static str = "EchoRequest";
    const VERSION: u32 = 1;

    fn subject(&self) -> EventSubject {
        EventSubject::new("receipt", self.receipt)
    }
}

fn test_echo() -> SuperAgentSessionEcho {
    SuperAgentSessionEcho {
        owner: OWNER.into(),
        session_id: super_agent_session_id(),
        client_event_id: CLIENT.into(),
        text: ECHO.into(),
    }
}

fn fail_ack(conn: &Connection, position: EventPosition) {
    conn.execute_batch(&format!(
        r#"CREATE TRIGGER fail_ack BEFORE INSERT ON event_checkpoints
        WHEN NEW.position={} BEGIN SELECT RAISE(ABORT,'lost ack'); END;"#,
        position.0
    ))
    .unwrap();
}

struct Runtime {
    db: Fixture,
    supervisor: AgentSupervisor,
    worker: Arc<Worker>,
    delivery: SuperAgentSessionDelivery<EchoRequest>,
}

impl Runtime {
    async fn open(path: &Path) -> Self {
        Self::open_with(path, |_| {}).await
    }

    async fn open_with(
        path: &Path,
        setup: impl FnOnce(&mut SuperAgentSessionDeliveryConfig),
    ) -> Self {
        Self::open_with_reader(
            path,
            setup,
            Arc::new(|_, _| Box::pin(async { Ok(test_echo()) })),
        )
        .await
    }

    async fn open_with_reader(
        path: &Path,
        setup: impl FnOnce(&mut SuperAgentSessionDeliveryConfig),
        read_echo: SuperAgentSessionEchoReader<EchoRequest>,
    ) -> Self {
        let db = Fixture::open(path).await;
        db.policy.write().agent.channel = ChannelType::owner();
        let (config, supervisor, spawn) = db.config_with_tools(
            Arc::new(|_, _| Box::pin(async { Some(MATERIAL.into()) })),
            |_| {},
        );
        let worker = Arc::new(Worker::from_config(config));
        let mut config = SuperAgentSessionDeliveryConfig {
            session_id: super_agent_session_id(),
            worker: worker.clone(),
            supervisor: supervisor.clone(),
            spawn,
            channel: Arc::new(Channel::new(
                ChannelType::owner(),
                ChannelKind::Subscribed,
                None,
            )),
        };
        setup(&mut config);
        let delivery =
            SuperAgentSessionDelivery::subscribe(&db.store.events, config, read_echo).unwrap();
        Self {
            db,
            supervisor,
            worker,
            delivery,
        }
    }

    fn reader(&self) -> Arc<dyn EventSubscription> {
        self.db.store.events.subscribe(
            EventScope(OWNER.into()),
            SUPER_AGENT_SESSION_CONSUMER.into(),
            SUPER_AGENT_SESSION_SUBSCRIPTION_VERSION,
        )
    }

    async fn echo(&self, scope: &str, receipt: EventId) -> EventRef {
        self.db
            .store
            .events
            .publish_for_test(EventFact {
                scope: EventScope(scope.into()),
                dedup_key: receipt.to_string(),
                cause: None,
                occurred_at: Utc::now(),
                event: EchoRequest { receipt },
            })
            .await
            .unwrap()
    }

    async fn settle(&self, request: &ExecutionRequest, proposal: serde_json::Value) -> Decision {
        self.db.stub.push_response(reply(proposal));
        self.worker.deliver(request).await.unwrap();
        let Some(Settlement::Applied(decision)) = self.worker.settle(request, WAIT).await.unwrap()
        else {
            panic!("missing settlement")
        };
        decision
    }

    async fn replay(&self) -> Vec<LoggedEvent> {
        let log = self.db.store.events.replay(EventScope(OWNER.into()));
        log.read(
            EventPosition::default(),
            log.head().await.unwrap(),
            None,
            LIMIT,
        )
        .await
        .unwrap()
    }

    async fn rows(&self) -> Vec<ChatMessage> {
        self.db
            .sessions
            .load_active_session_messages(&super_agent_session_id())
            .await
            .unwrap()
    }

    async fn deliver(&self) {
        self.delivery.process_page(LIMIT).await.unwrap();
        assert!(
            self.reader()
                .pending(LIMIT)
                .await
                .unwrap()
                .events
                .is_empty()
        );
    }
}

#[tokio::test]
async fn echo_precedes_fast_result_even_with_competing_readers_and_scope_gaps() {
    let dir = tempdir().unwrap();
    let rt = Runtime::open(&dir.path().join("db")).await;
    let receipt = rt.db.source().await;
    rt.echo("other", EventId::new()).await;
    let echo = rt.echo(OWNER, receipt).await;
    let request = rt.db.claim_from(receipt).await;
    assert_eq!(rt.settle(&request, ready()).await, Decision::Completed);
    let log = rt.replay().await;
    let result = log.last().unwrap();
    let notice = result.decode::<NotificationRequested>().unwrap().unwrap();
    assert_eq!(notice.work_id, request.work_id);
    assert_eq!(notice.super_agent_session_id, super_agent_session_id());
    assert!(rt.supervisor.is_empty());
    assert_eq!(
        rt.reader().pending(1).await.unwrap().checkpoint,
        EventPosition::default()
    );

    let mut events = rt.db.turns.subscribe_lifecycle_events();
    let (a, b) = tokio::join!(
        rt.delivery.process_page(LIMIT),
        rt.delivery.process_page(LIMIT)
    );
    assert_eq!(a.unwrap() + b.unwrap(), log.len());
    assert_eq!(
        rt.reader().pending(1).await.unwrap().checkpoint,
        result.reference.position
    );
    assert_eq!(
        rt.db
            .store
            .events
            .subscribe(
                EventScope(OWNER.into()),
                SUPER_AGENT_SESSION_CONSUMER.into(),
                2
            )
            .pending(1)
            .await
            .unwrap()
            .checkpoint,
        EventPosition::default()
    );
    assert_eq!(
        rt.rows().await,
        vec![
            ChatMessage::user(vec![ContentBlock::Text(ECHO.into())]).with_platform_msg_id(CLIENT),
            ChatMessage::assistant(vec![ContentBlock::Text(PRIVATE.into())]),
        ]
    );
    let links = rt
        .db
        .sessions
        .super_agent_session_message_links(&super_agent_session_id(), 0, 1)
        .await
        .unwrap();
    assert_eq!(
        (links[0].ordinal, links[0].source, links[0].work),
        (0, echo.id, None)
    );
    assert_eq!(
        (links[1].ordinal, links[1].source, links[1].work),
        (1, result.reference.id, Some(request.work_id))
    );
    assert_eq!(
        rt.db
            .sessions
            .find_message_ordinal_by_platform_msg_id(&super_agent_session_id(), CLIENT)
            .await
            .unwrap(),
        Some(0)
    );
    let mut completions = vec![];
    while let Ok(event) = events.try_recv() {
        assert_eq!(event.kind, TurnInputKind::SuperAgentDelivery);
        if let TurnPhase::Completed { reply_ordinal } = event.phase {
            completions.push(reply_ordinal);
        }
    }
    assert_eq!(completions, [None, Some(1)]);
    println!(
        "client={CLIENT} test_receipt={receipt} echo={} work={} attempt={} turn={} notice={} ordinals={},{}",
        echo.id,
        request.work_id,
        request.attempt.attempt_id,
        request.attempt.turn_id,
        result.reference.id,
        links[0].ordinal,
        links[1].ordinal
    );
    let turns = rt
        .db
        .turns
        .list_by_session(&super_agent_session_id(), None)
        .await
        .unwrap();
    assert_eq!(turns.len(), 2);
    for turn in turns {
        assert_eq!(turn.origin, baybo_model::TriggerKind::SuperAgentSession);
        assert!(matches!(turn.input, TurnInput::SuperAgentDelivery(_)));
        assert!(!turn.is_chat_turn());
    }
    assert_eq!(rt.db.stub.captured_requests().len(), 1);
    assert_eq!(rt.replay().await, log);
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn write_failure_blocks_later_rows_and_lost_ack_recovers_the_original_ordinal() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let result = {
        let rt = Runtime::open(&path).await;
        let receipt = rt.db.source().await;
        let echo = rt.echo(OWNER, receipt).await;
        let request = rt.db.claim_from(receipt).await;
        rt.settle(&request, ready()).await;
        let result = rt.replay().await.last().unwrap().reference;
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            r#"CREATE TRIGGER fail_write BEFORE INSERT ON session_messages
            WHEN NEW.source_event_id IS NOT NULL BEGIN SELECT RAISE(ABORT,'disk error'); END;"#,
        )
        .unwrap();
        assert!(rt.delivery.process_page(LIMIT).await.is_err());
        assert_eq!(
            rt.reader().pending(1).await.unwrap().events[0].reference,
            echo
        );
        assert!(rt.rows().await.is_empty());
        conn.execute_batch("DROP TRIGGER fail_write").unwrap();
        fail_ack(&conn, result.position);
        let mut events = rt.db.turns.subscribe_lifecycle_events();
        for _ in 0..2 {
            assert!(rt.delivery.process_page(LIMIT).await.is_err());
            assert_eq!(rt.rows().await.len(), 2);
            assert_eq!(
                rt.reader().pending(1).await.unwrap().events[0].reference,
                result
            );
        }
        let mut pushes = vec![];
        while let Ok(event) = events.try_recv() {
            if let TurnPhase::Completed {
                reply_ordinal: Some(ordinal),
            } = event.phase
            {
                pushes.push(ordinal);
            }
        }
        assert_eq!(pushes, [1]);
        rt.supervisor.shutdown_all().await;
        conn.execute_batch("DROP TRIGGER fail_ack").unwrap();
        result
    };
    let rt = Runtime::open(&path).await;
    let mut events = rt.db.turns.subscribe_lifecycle_events();
    rt.deliver().await;
    assert_eq!(rt.rows().await.len(), 2);
    assert_eq!(
        rt.db
            .sessions
            .find_message_ordinal_by_source_event_id(
                &super_agent_session_id(),
                &result.id.to_string()
            )
            .await
            .unwrap(),
        Some(1)
    );
    assert!(events.try_recv().is_err());
    assert!(rt.db.stub.captured_requests().is_empty());
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn distinct_question_and_failure_survive_idle_reaping() {
    let dir = tempdir().unwrap();
    let rt = Runtime::open(&dir.path().join("db")).await;
    let req = rt.db.claim().await;
    let question = req.attempt.attempt_id;
    assert_eq!(
        rt.settle(&req, json!({"outcome":"NeedInput","question":"Material"}))
            .await,
        Decision::WaitingUser
    );
    rt.deliver().await;
    let id = super_agent_session_id();
    let delivered = rt.db.sessions.get(&id).await.unwrap().unwrap();
    assert_eq!(
        rt.supervisor
            .reap_idle(&rt.db.sessions, chrono::Duration::zero())
            .await,
        1
    );
    tokio::time::timeout(WAIT, async {
        while !rt.supervisor.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let reaped = rt.db.sessions.get(&id).await.unwrap().unwrap();
    assert_eq!(reaped.last_active, delivered.last_active);
    assert!(!reaped.state.background_notifications.has_work());
    assert_eq!(rt.db.stub.captured_requests().len(), 1);
    rt.db
        .manager
        .answer(req.work_id, question, rt.db.source().await, Utc::now())
        .await
        .unwrap();
    let policy = rt.db.policy.read().clone();
    let next = rt
        .db
        .manager
        .claim(req.work_id, &policy, Utc::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        rt.settle(&next, json!({"outcome":"Blocked"})).await,
        Decision::Failed(Failure::Blocked)
    );
    let mut events = rt.db.turns.subscribe_lifecycle_events();
    rt.deliver().await;
    let rows = rt.rows().await;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|m| m.role == Role::Assistant));
    assert_eq!(
        rows[0].content,
        [ContentBlock::Text(
            "Please provide the missing material for this work.".into()
        )]
    );
    assert_eq!(
        rows[1].content,
        [ContentBlock::Text(
            "The worker could not complete this work.".into()
        )]
    );
    let links = rt
        .db
        .sessions
        .super_agent_session_message_links(&id, 0, 1)
        .await
        .unwrap();
    assert_eq!(links[0].question, Some(question));
    assert_eq!(links[1].question, None);
    assert!(links.iter().all(|l| l.work == Some(req.work_id)));
    assert_ne!(links[0].source, links[1].source);
    assert_eq!(events.try_recv().unwrap().phase, TurnPhase::Started);
    assert_eq!(
        events.try_recv().unwrap().phase,
        TurnPhase::Completed {
            reply_ordinal: Some(1)
        }
    );
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn stale_stopped_and_revoked_notices_are_durably_suppressed() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let rt = Runtime::open(&path).await;
    let ask = json!({"outcome":"NeedInput","question":"Clarification"});
    let old = rt.db.claim().await;
    rt.settle(&old, ask.clone()).await;
    rt.db
        .manager
        .answer(
            old.work_id,
            old.attempt.attempt_id,
            rt.db.source().await,
            Utc::now(),
        )
        .await
        .unwrap();
    let cancelled = rt.db.claim().await;
    rt.settle(&cancelled, ask).await;
    rt.worker.stop(cancelled.work_id, WAIT).await.unwrap();
    let denied = rt.db.claim().await;
    rt.settle(&denied, ready()).await;
    let mut requests = vec![];
    for event in rt.replay().await {
        if event.decode::<NotificationRequested>().unwrap().is_some() {
            requests.push(event.reference.id);
        }
    }
    rt.db.policy.write().revision += 1;
    let last = rt.replay().await.last().unwrap().reference;
    let conn = Connection::open(&path).unwrap();
    fail_ack(&conn, last.position);
    assert!(rt.delivery.process_page(LIMIT).await.is_err());
    assert_eq!(
        rt.reader().pending(1).await.unwrap().events[0].reference,
        last
    );
    conn.execute_batch("DROP TRIGGER fail_ack").unwrap();
    drop(conn);
    let suppressed: Vec<_> = rt
        .replay()
        .await
        .into_iter()
        .filter_map(|row| {
            row.decode::<NotificationSuppressed>()
                .unwrap()
                .map(|s| (row.cause.unwrap(), s.reason))
        })
        .collect();
    assert_eq!(
        suppressed,
        [
            (requests[0], SuppressionReason::Superseded),
            (requests[1], SuppressionReason::Stopped),
            (requests[2], SuppressionReason::Unauthorized),
        ]
    );
    assert!(rt.rows().await.is_empty());
    assert!(
        rt.db
            .turns
            .list_by_session(&super_agent_session_id(), None)
            .await
            .unwrap()
            .is_empty()
    );
    rt.supervisor.shutdown_all().await;
    drop(rt);

    // Revisit the revoked request with live authority restored. No resurrection.
    let rt = Runtime::open(&path).await;
    rt.deliver().await;
    assert!(rt.rows().await.is_empty());
    let log = rt.replay().await;
    let row = log
        .iter()
        .find(|row| row.reference.id == requests[2])
        .unwrap();
    let notice = row.decode::<NotificationRequested>().unwrap().unwrap();
    let policy = rt.db.policy.read().clone();
    assert!(
        rt.db
            .manager
            .super_agent_session_notice(
                requests[2],
                &notice,
                &super_agent_session_id(),
                OWNER,
                &policy,
                Utc::now()
            )
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(rt.replay().await, log);
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn missing_policy_is_retryable_and_never_accepted_as_revocation() {
    let dir = tempdir().unwrap();
    let rt = Runtime::open(&dir.path().join("db")).await;
    let req = rt.db.claim().await;
    rt.settle(&req, ready()).await;
    let log = rt.replay().await;
    let grant = rt.db.policy.read().clone();
    rt.db.policy.write().agent = AgentGrant::redacted();
    assert!(rt.delivery.process_page(LIMIT).await.is_err());
    assert_eq!(rt.replay().await, log);
    assert_eq!(
        rt.reader().pending(1).await.unwrap().events[0],
        *log.last().unwrap()
    );
    assert!(rt.rows().await.is_empty());
    *rt.db.policy.write() = grant;
    rt.deliver().await;
    assert_eq!(rt.rows().await.len(), 1);
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn ordinary_session_at_the_target_keeps_its_binding_and_transcript() {
    let dir = tempdir().unwrap();
    let rt = Runtime::open(&dir.path().join("db")).await;
    let sessions = &rt.db.sessions;
    let user = baybo_model::User {
        id: OWNER.into(),
        channel: ChannelType::owner(),
        name: None,
    };
    sessions
        .get_or_create(
            &super_agent_session_id(),
            user.clone(),
            ChannelType::owner(),
        )
        .await
        .unwrap();
    let original = ChatMessage::user(vec![ContentBlock::Text("existing conversation".into())]);
    sessions
        .append_session_message(&super_agent_session_id(), &original)
        .await
        .unwrap();
    let request = rt.db.claim().await;
    rt.settle(&request, ready()).await;
    assert!(rt.delivery.process_page(LIMIT).await.is_err());
    assert_eq!(
        rt.reader().pending(1).await.unwrap().events[0],
        *rt.replay().await.last().unwrap()
    );
    let existing = sessions
        .get_or_create(&super_agent_session_id(), user, ChannelType::owner())
        .await
        .unwrap();
    assert_eq!(existing.trigger, TriggerSource::User);
    assert_eq!(rt.rows().await, [original]);
    assert!(rt.supervisor.is_empty());
}

#[tokio::test]
async fn unknown_versions_and_corrupt_payloads_block_only_the_delivery_consumer() {
    #[derive(serde::Serialize, serde::Deserialize, PartialEq)]
    struct BrokenNotice {
        broken: bool,
    }
    impl Event for BrokenNotice {
        const PRODUCER: &'static str = NotificationRequested::PRODUCER;
        const KIND: &'static str = NotificationRequested::KIND;
        const VERSION: u32 = NotificationRequested::VERSION;

        fn subject(&self) -> EventSubject {
            EventSubject::new("work", "broken")
        }
    }

    #[derive(serde::Serialize, serde::Deserialize, PartialEq)]
    struct FutureEcho {
        receipt: EventId,
    }
    impl Event for FutureEcho {
        const PRODUCER: &'static str = EchoRequest::PRODUCER;
        const KIND: &'static str = EchoRequest::KIND;
        const VERSION: u32 = EchoRequest::VERSION + 1;

        fn subject(&self) -> EventSubject {
            EventSubject::new("receipt", self.receipt)
        }
    }

    for future in [false, true] {
        let dir = tempdir().unwrap();
        let rt = Runtime::open(&dir.path().join("db")).await;
        let unrelated = rt.db.source().await;
        let fact = EventFact {
            scope: EventScope(OWNER.into()),
            dedup_key: "bad".into(),
            cause: None,
            occurred_at: Utc::now(),
            event: BrokenNotice { broken: true },
        };
        let bad = if future {
            rt.db
                .store
                .events
                .publish_for_test(EventFact {
                    scope: fact.scope,
                    dedup_key: fact.dedup_key,
                    cause: None,
                    occurred_at: fact.occurred_at,
                    event: FutureEcho { receipt: unrelated },
                })
                .await
                .unwrap()
        } else {
            rt.db.store.events.publish_for_test(fact).await.unwrap()
        };
        rt.echo(OWNER, unrelated).await;
        let log = rt.replay().await;
        let other = rt
            .db
            .store
            .events
            .subscribe(EventScope(OWNER.into()), "different".into(), 1);
        let error = rt.delivery.process_page(LIMIT).await.unwrap_err();
        assert!(format!("{error:#}").contains(&format!("position {}", bad.position.0)));
        let page = rt.reader().pending(LIMIT).await.unwrap();
        assert_eq!(page.checkpoint, log[0].reference.position);
        assert_eq!(page.events[0].reference, bad);
        assert_eq!(rt.replay().await, log);
        assert_eq!(other.pending(LIMIT).await.unwrap().events, log);
        assert!(rt.supervisor.is_empty());
    }
}

#[tokio::test]
async fn a_delivery_misrouted_to_a_chat_actor_stays_pending_without_reading_input() {
    let dir = tempdir().unwrap();
    let read = Arc::new(AtomicBool::new(false));
    let observed = read.clone();
    let rt = Runtime::open_with_reader(
        &dir.path().join("db"),
        |config| {
            let spawn = config.spawn.clone();
            config.spawn = Arc::new(move |mut session, pins, supervisor, tx, token| {
                session.trigger = TriggerSource::User;
                spawn(session, pins, supervisor, tx, token)
            });
        },
        Arc::new(move |_, _| {
            observed.store(true, Ordering::SeqCst);
            Box::pin(async { Ok(test_echo()) })
        }),
    )
    .await;
    let echo = rt.echo(OWNER, rt.db.source().await).await;
    let result = tokio::time::timeout(WAIT, rt.delivery.process_page(LIMIT))
        .await
        .unwrap();
    assert!(result.is_err());
    assert!(!read.load(Ordering::SeqCst));
    assert_eq!(
        rt.reader().pending(1).await.unwrap().events[0].reference,
        echo
    );
    assert!(rt.rows().await.is_empty());
    assert!(rt.db.stub.captured_requests().is_empty());
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn mailbox_acceptance_without_a_write_cannot_move_the_checkpoint() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let (tx, mut mailbox) = baybo_agent::mailbox::channel(1);
    let rt = Runtime::open_with(&path, |config| {
        config.spawn = Arc::new(move |_, _, _, _, _| tx.clone());
    })
    .await;
    let echo = rt.echo(OWNER, rt.db.source().await).await;
    let close = async {
        let request = mailbox.recv().await.unwrap();
        assert!(matches!(
            request,
            baybo_agent::actor::AgentMessage::SuperAgentSessionDelivery(_)
        ));
        assert_eq!(
            rt.reader().pending(1).await.unwrap().events[0].reference,
            echo
        );
        drop(request);
    };
    let (result, ()) = tokio::time::timeout(WAIT, async {
        tokio::join!(rt.delivery.process_page(LIMIT), close)
    })
    .await
    .unwrap();
    assert!(result.is_err());
    assert!(rt.rows().await.is_empty());
    assert_eq!(
        rt.reader().pending(1).await.unwrap().events[0].reference,
        echo
    );
    drop(rt);

    let rt = Runtime::open(&path).await;
    rt.deliver().await;
    assert_eq!(rt.rows().await.len(), 1);
    assert!(rt.db.stub.captured_requests().is_empty());
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn a_different_super_agent_session_never_consumes_another_destinations_request() {
    let dir = tempdir().unwrap();
    let rt = Runtime::open_with(&dir.path().join("db"), |config| {
        config.session_id = SessionId::from("other")
    })
    .await;
    let req = rt.db.claim().await;
    rt.settle(&req, ready()).await;
    let log = rt.replay().await;
    assert!(rt.delivery.process_page(LIMIT).await.is_err());
    assert_eq!(
        rt.reader().pending(1).await.unwrap().events[0],
        *log.last().unwrap()
    );
    assert!(rt.rows().await.is_empty());
    assert!(
        rt.db
            .sessions
            .get(&SessionId::from("other"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(rt.supervisor.is_empty());
}

#[tokio::test]
async fn live_scan_recovers_without_a_wakeup_and_can_pause_without_inference() {
    use tokio_util::sync::CancellationToken;
    let dir = tempdir().unwrap();
    let rt = Runtime::open(&dir.path().join("db")).await;
    let echo = rt.echo(OWNER, rt.db.source().await).await;
    let wake = tokio::sync::Notify::new();
    let shutdown = CancellationToken::new();
    let observe = async {
        while rt.reader().pending(1).await.unwrap().checkpoint != echo.position {
            tokio::task::yield_now().await;
        }
        let second = rt.db.source().await;
        wake.notify_one();
        while !rt.reader().pending(1).await.unwrap().events.is_empty() {
            tokio::task::yield_now().await;
        }
        shutdown.cancel();
        rt.echo(OWNER, second).await
    };
    let (_, pending) = tokio::time::timeout(WAIT, async {
        tokio::join!(rt.delivery.run(&wake, WAIT, shutdown.clone()), observe)
    })
    .await
    .unwrap();
    assert_eq!(
        rt.reader().pending(1).await.unwrap().events[0].reference,
        pending
    );
    assert_eq!(rt.rows().await.len(), 1);
    assert!(rt.db.stub.captured_requests().is_empty());
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn unreadable_and_misbound_echoes_block_until_verified_then_retry_without_material() {
    use std::sync::atomic::AtomicUsize;

    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let reads = Arc::new(AtomicUsize::new(0));
    let count = reads.clone();
    let rt = Runtime::open_with_reader(
        &path,
        |_| {},
        Arc::new(move |_, _| {
            let index = count.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let mut echo = test_echo();
                match index {
                    0 => anyhow::bail!("material store temporarily unavailable"),
                    1 => echo.owner = "other".into(),
                    2 => echo.session_id = SessionId::from("other-session"),
                    3 => echo.client_event_id.clear(),
                    4 => {}
                    _ => panic!("material reread after commit"),
                }
                Ok(echo)
            })
        }),
    )
    .await;
    let echo = rt.echo(OWNER, rt.db.source().await).await;
    for _ in 0..4 {
        assert!(rt.delivery.process_page(LIMIT).await.is_err());
        assert_eq!(
            rt.reader().pending(1).await.unwrap().events[0].reference,
            echo
        );
        assert!(rt.rows().await.is_empty());
    }
    let conn = Connection::open(&path).unwrap();
    fail_ack(&conn, echo.position);
    assert!(rt.delivery.process_page(LIMIT).await.is_err());
    assert_eq!(rt.rows().await.len(), 1);
    conn.execute_batch("DROP TRIGGER fail_ack").unwrap();
    rt.deliver().await;
    assert_eq!(reads.load(Ordering::SeqCst), 5);
    assert_eq!(rt.rows().await.len(), 1);
    assert_eq!(
        rt.db
            .turns
            .list_by_session(&super_agent_session_id(), None)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(rt.db.stub.captured_requests().is_empty());
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn only_the_winning_draft_reaches_the_super_agent_session_after_later_input() {
    let dir = tempdir().unwrap();
    let rt = Runtime::open(&dir.path().join("db")).await;
    let first = rt.db.claim().await;
    rt.db
        .manager
        .assign(first.work_id, rt.db.source().await, Utc::now())
        .await
        .unwrap();
    assert_eq!(rt.settle(&first, ready()).await, Decision::Queued);
    rt.deliver().await;
    assert!(rt.rows().await.is_empty());
    assert!(rt.supervisor.is_empty());
    let grant = rt.db.policy.read().clone();
    let next = rt
        .db
        .manager
        .claim(first.work_id, &grant, Utc::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.attempt.after_seq, first.attempt.through_seq);
    let visible = "revised after follow-up";
    assert_eq!(
        rt.settle(&next, json!({"outcome":"Ready", "body":visible}))
            .await,
        Decision::Completed
    );
    rt.deliver().await;
    assert_eq!(
        rt.rows().await,
        [ChatMessage::assistant(vec![ContentBlock::Text(
            visible.into()
        )])]
    );
    assert_eq!(rt.db.stub.captured_requests().len(), 2);
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn pausing_an_unfinished_echo_releases_the_actor_for_the_next_scan() {
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;
    let dir = tempdir().unwrap();
    let started = Arc::new(Notify::new());
    let reading = started.clone();
    let pause_once = AtomicBool::new(true);
    let rt = Runtime::open_with_reader(
        &dir.path().join("db"),
        |_| {},
        Arc::new(move |_, _| {
            let reading = reading.clone();
            let wait = pause_once.swap(false, Ordering::SeqCst);
            Box::pin(async move {
                if wait {
                    reading.notify_one();
                    std::future::pending::<()>().await;
                }
                Ok(test_echo())
            })
        }),
    )
    .await;
    let echo = rt.echo(OWNER, rt.db.source().await).await;
    let wake = Notify::new();
    let shutdown = CancellationToken::new();
    tokio::time::timeout(WAIT, async {
        tokio::join!(rt.delivery.run(&wake, WAIT, shutdown.clone()), async {
            started.notified().await;
            shutdown.cancel();
        });
        assert_eq!(
            rt.reader().pending(1).await.unwrap().events[0].reference,
            echo
        );
        assert!(rt.rows().await.is_empty());
        rt.deliver().await;
    })
    .await
    .unwrap();
    assert_eq!(rt.rows().await.len(), 1);
    assert!(rt.db.stub.captured_requests().is_empty());
    rt.supervisor.shutdown_all().await;
}
