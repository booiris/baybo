//! File-backed session writes with a test producer for the intake acceptance fact.
use super::*;
use baybo_agent::actor::super_agent_session::{
    SUPER_AGENT_SESSION_CONSUMER, SUPER_AGENT_SESSION_SUBSCRIPTION_VERSION,
    SuperAgentSessionConfig, SuperAgentSessionInbox, SuperAgentSessionInput,
    SuperAgentSessionInputReader,
};
use baybo_channels::{Channel, ChannelKind};
use baybo_model::event_log::{EventPosition, EventRef, EventSubject};
use baybo_model::{ChannelType, Role};
use baybo_session::DeliveryOrigin;
use baybo_store::event_log::{Event, EventSubscription, LoggedEvent};
use baybo_store::work::intake::{SuperAgentInputAccepted, content_digest};
use baybo_store::work::{NotificationRequested, NotificationSuppressed, SuppressionReason};
use rusqlite::Connection;

const CLIENT: &str = "20c4d240-677e-4cd3-b086-bbbf26241f8a";
const SECOND_CLIENT: &str = "2051DD55-840D-4C85-90B3-D104A65ADAF9";
const ECHO: &str = "/stop is literal owner text";
const LIMIT: usize = 64;

fn test_input(receipt_id: EventId) -> SuperAgentSessionInput {
    SuperAgentSessionInput {
        receipt: SuperAgentInputAccepted {
            receipt_id,
            owner: OWNER.into(),
            super_agent_session_id: super_agent_session_id(),
            client_event_id: CLIENT.into(),
            material_id: uuid::Uuid::from_u128(1),
            content_digest: content_digest(ECHO),
        },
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
    inbox: SuperAgentSessionInbox,
}

impl Runtime {
    async fn open(path: &Path) -> Self {
        Self::open_with(path, |_| {}).await
    }

    async fn open_with(path: &Path, setup: impl FnOnce(&mut SuperAgentSessionConfig)) -> Self {
        Self::open_with_reader(
            path,
            setup,
            Arc::new(|_, receipt| {
                Box::pin(async move {
                    Ok(SuperAgentSessionInput {
                        receipt,
                        text: ECHO.into(),
                    })
                })
            }),
        )
        .await
    }

    async fn open_with_reader(
        path: &Path,
        setup: impl FnOnce(&mut SuperAgentSessionConfig),
        read_input: SuperAgentSessionInputReader,
    ) -> Self {
        let db = Fixture::open(path).await;
        db.policy.write().agent.channel = ChannelType::owner();
        let (config, supervisor, spawn) = db.config_with_tools(
            Arc::new(|_, _| Box::pin(async { Ok(Some(MATERIAL.into())) })),
            |_| {},
        );
        let current_grant = config.current_grant.clone();
        let worker = Arc::new(Worker::from_config(config));
        let results = worker.clone();
        let mut config = SuperAgentSessionConfig {
            super_agent_session_id: super_agent_session_id(),
            owner: OWNER.to_owned(),
            sessions: db.sessions.clone(),
            manager: db.manager.clone(),
            current_grant,
            read_reply: Arc::new(|_| panic!("no route")),
            read_result: Arc::new(move |owner, id| {
                assert_eq!(owner, OWNER);
                let results = results.clone();
                Box::pin(async move { results.result(id).await })
            }),
            supervisor: supervisor.clone(),
            spawn,
            channel: Arc::new(Channel::new(
                ChannelType::owner(),
                ChannelKind::Subscribed,
                None,
            )),
        };
        setup(&mut config);
        let inbox =
            SuperAgentSessionInbox::subscribe(&db.store.events, config, read_input).unwrap();
        Self {
            db,
            supervisor,
            worker,
            inbox,
        }
    }

    fn reader(&self) -> Arc<dyn EventSubscription> {
        self.db.store.events.subscribe(
            EventScope(OWNER.into()),
            SUPER_AGENT_SESSION_CONSUMER.into(),
            SUPER_AGENT_SESSION_SUBSCRIPTION_VERSION,
        )
    }

    async fn accept(&self, scope: &str, client_event_id: &str) -> EventRef {
        let receipt_id = EventId::new();
        self.db
            .store
            .events
            .publish_with_id_for_test(
                receipt_id,
                EventFact {
                    scope: EventScope(scope.into()),
                    dedup_key: SuperAgentInputAccepted::key(client_event_id.parse().unwrap()),
                    cause: None,
                    occurred_at: Utc::now(),
                    event: SuperAgentInputAccepted {
                        client_event_id: client_event_id.into(),
                        ..test_input(receipt_id).receipt
                    },
                },
            )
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

    async fn active(&self) -> Vec<ChatMessage> {
        self.db
            .sessions
            .load_active_session_messages(&super_agent_session_id())
            .await
            .unwrap()
    }

    async fn messages_after_prompt(&self) -> Vec<ChatMessage> {
        let mut active = self.active().await.into_iter();
        assert_eq!(active.next().unwrap().role, Role::System);
        active.collect()
    }

    async fn links(&self) -> Vec<baybo_session::SuperAgentSessionMessageLink> {
        self.db
            .sessions
            .chat_history(&super_agent_session_id(), &ChannelType::owner(), OWNER)
            .await
            .unwrap()
            .unwrap()
            .since(-1, LIMIT)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|row| row.delivery)
            .collect()
    }

    async fn process(&self) {
        self.inbox.process_page(LIMIT).await.unwrap();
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
async fn accepted_input_precedes_fast_result_without_creating_a_session_turn() {
    let dir = tempdir().unwrap();
    let rt = Runtime::open(&dir.path().join("db")).await;
    rt.accept("other", CLIENT).await;
    let input = rt.accept(OWNER, CLIENT).await;
    let request = rt.db.claim().await;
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
    let (id, mut replies) = rt.inbox.subscribe_replies();
    assert_eq!(id, &super_agent_session_id());
    let (a, b) = tokio::join!(rt.inbox.process_page(LIMIT), rt.inbox.process_page(LIMIT));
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
        rt.messages_after_prompt().await,
        vec![
            ChatMessage::super_agent_input(vec![ContentBlock::Text(ECHO.into())])
                .with_platform_msg_id(CLIENT),
            ChatMessage::work_notification(vec![ContentBlock::Text(PRIVATE.into())]),
        ]
    );
    let links = rt.links().await;
    assert_eq!(links.len(), 2);
    assert_eq!(
        (links[0].ordinal, links[0].source, links[0].origin),
        (1, input.id, DeliveryOrigin::SuperAgentInput)
    );
    assert_eq!(
        (links[1].ordinal, links[1].source, links[1].origin),
        (
            2,
            result.reference.id,
            DeliveryOrigin::WorkNotification {
                work: request.work_id,
                question: None
            }
        )
    );
    assert_eq!(
        rt.db
            .sessions
            .find_message_ordinal_by_platform_msg_id(&super_agent_session_id(), CLIENT)
            .await
            .unwrap(),
        Some(links[0].ordinal)
    );
    assert!(events.try_recv().is_err());
    assert_eq!(replies.try_recv().unwrap(), links[1].ordinal);
    assert!(replies.try_recv().is_err());
    println!(
        "client={CLIENT} receipt={} work={} attempt={} turn={} notice={} ordinals={},{}",
        input.id,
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
    assert!(turns.is_empty());
    assert_eq!(rt.db.stub.captured_requests().len(), 1);
    assert_eq!(rt.replay().await, log);
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn accepted_input_survives_restart_before_and_after_append_without_any_work() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let accepted = {
        let rt = Runtime::open(&path).await;
        rt.accept(OWNER, CLIENT).await
    };
    {
        let rt = Runtime::open(&path).await;
        let (_, mut replies) = rt.inbox.subscribe_replies();
        let conn = Connection::open(&path).unwrap();
        fail_ack(&conn, accepted.position);
        assert!(rt.inbox.process_page(LIMIT).await.is_err());
        assert_eq!(rt.messages_after_prompt().await.len(), 1);
        assert!(replies.try_recv().is_err());
        rt.supervisor.shutdown_all().await;
        conn.execute_batch("DROP TRIGGER fail_ack").unwrap();
    }

    let rt = Runtime::open_with_reader(
        &path,
        |_| {},
        Arc::new(|_, _| panic!("already committed input was read again")),
    )
    .await;
    rt.process().await;
    assert_eq!(
        rt.reader().pending(1).await.unwrap().checkpoint,
        accepted.position
    );
    let rows = rt.messages_after_prompt().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].platform_msg_id(), CLIENT);
    let links = rt.links().await;
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].source, accepted.id);
    let decisions =
        rt.db
            .store
            .events
            .subscribe(EventScope(OWNER.into()), "test-decisions".into(), 1);
    assert_eq!(
        decisions.pending(1).await.unwrap().events[0].reference,
        accepted
    );
    assert!(
        rt.db
            .turns
            .list_by_session(&super_agent_session_id(), None)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(rt.db.stub.captured_requests().is_empty());
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn prompt_write_failure_leaves_input_pending_and_retry_seeds_once() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let rt = Runtime::open(&path).await;
    let first = rt.accept(OWNER, CLIENT).await;
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        r#"CREATE TRIGGER fail_prompt BEFORE INSERT ON session_messages
           WHEN NEW.role = 'system' BEGIN SELECT RAISE(ABORT, 'disk error'); END;"#,
    )
    .unwrap();
    assert!(rt.inbox.process_page(LIMIT).await.is_err());
    assert!(rt.active().await.is_empty());
    assert_eq!(
        rt.reader().pending(1).await.unwrap().events[0].reference,
        first
    );
    conn.execute_batch("DROP TRIGGER fail_prompt").unwrap();
    rt.process().await;
    assert_eq!(rt.messages_after_prompt().await.len(), 1);
    assert!(rt.db.stub.captured_requests().is_empty());
    rt.supervisor.shutdown_all().await;
    drop(rt);

    let rt = Runtime::open(&path).await;
    let second = rt.accept(OWNER, SECOND_CLIENT).await;
    rt.process().await;
    let rows = rt.messages_after_prompt().await;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].platform_msg_id(), CLIENT);
    assert_eq!(rows[1].platform_msg_id(), SECOND_CLIENT);
    let links = rt.links().await;
    assert_eq!(links.len(), 2);
    assert_eq!(links[0].source, first.id);
    assert_eq!(links[1].source, second.id);
    assert!(rt.db.stub.captured_requests().is_empty());
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn write_failure_blocks_later_rows_and_lost_ack_recovers_the_original_ordinal() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let (result, pushed) = {
        let rt = Runtime::open(&path).await;
        let input = rt.accept(OWNER, CLIENT).await;
        let request = rt.db.claim().await;
        rt.settle(&request, ready()).await;
        let result = rt.replay().await.last().unwrap().reference;
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            r#"CREATE TRIGGER fail_write BEFORE INSERT ON session_messages
            WHEN NEW.source_event_id IS NOT NULL BEGIN SELECT RAISE(ABORT,'disk error'); END;"#,
        )
        .unwrap();
        assert!(rt.inbox.process_page(LIMIT).await.is_err());
        assert_eq!(
            rt.reader().pending(1).await.unwrap().events[0].reference,
            input
        );
        assert!(rt.messages_after_prompt().await.is_empty());
        assert!(rt.links().await.is_empty());
        conn.execute_batch("DROP TRIGGER fail_write").unwrap();
        fail_ack(&conn, result.position);
        let (_, mut replies) = rt.inbox.subscribe_replies();
        for _ in 0..2 {
            assert!(rt.inbox.process_page(LIMIT).await.is_err());
            assert_eq!(rt.messages_after_prompt().await.len(), 2);
            assert_eq!(
                rt.reader().pending(1).await.unwrap().events[0].reference,
                result
            );
        }
        let pushed = replies.try_recv().unwrap();
        assert_eq!(pushed, rt.links().await[1].ordinal);
        assert!(replies.try_recv().is_err());
        rt.supervisor.shutdown_all().await;
        conn.execute_batch("DROP TRIGGER fail_ack").unwrap();
        (result, pushed)
    };
    let rt = Runtime::open(&path).await;
    let (_, mut replies) = rt.inbox.subscribe_replies();
    rt.process().await;
    assert_eq!(rt.messages_after_prompt().await.len(), 2);
    assert_eq!(
        rt.db
            .sessions
            .find_message_ordinal_by_source_event_id(
                &super_agent_session_id(),
                &result.id.to_string()
            )
            .await
            .unwrap(),
        Some(pushed)
    );
    assert!(replies.try_recv().is_err());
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
        rt.settle(&req, json!({"outcome":"NeedInput","question":"Material","body":"Which invoice should I reconcile?"}))
            .await,
        Decision::WaitingUser
    );
    rt.process().await;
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
    let (_, mut replies) = rt.inbox.subscribe_replies();
    rt.process().await;
    let rows = rt.messages_after_prompt().await;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|m| m.role == Role::Assistant));
    assert_eq!(
        rows[0].content,
        [ContentBlock::Text(
            "Which invoice should I reconcile?".into()
        )]
    );
    assert_eq!(
        rows[1].content,
        [ContentBlock::Text(
            "The worker could not complete this work.".into()
        )]
    );
    let links = rt.links().await;
    assert_eq!(
        links[0].origin,
        DeliveryOrigin::WorkNotification {
            work: req.work_id,
            question: Some(question)
        }
    );
    assert_eq!(
        links[1].origin,
        DeliveryOrigin::WorkNotification {
            work: req.work_id,
            question: None
        }
    );
    assert_ne!(links[0].source, links[1].source);
    assert_eq!(replies.try_recv().unwrap(), links[1].ordinal);
    assert!(replies.try_recv().is_err());
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn stale_stopped_and_revoked_notices_are_durably_suppressed() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let rt = Runtime::open(&path).await;
    let ask = json!({"outcome":"NeedInput","question":"Clarification","body":"Which period should the report cover?"});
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
    assert!(rt.inbox.process_page(LIMIT).await.is_err());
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
    assert!(rt.active().await.is_empty());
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
    rt.process().await;
    assert!(rt.active().await.is_empty());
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
                Ok(&policy),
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
    let rt = Runtime::open_with(&dir.path().join("db"), |config| {
        let policy = config.current_grant.clone();
        let loading = AtomicBool::new(true);
        config.current_grant = Arc::new(move |id| {
            if loading.swap(false, Ordering::SeqCst) {
                Err(GrantError::Unavailable)
            } else {
                policy(id)
            }
        });
    })
    .await;
    let req = rt.db.claim().await;
    rt.settle(&req, ready()).await;
    let notice = rt.replay().await.last().unwrap().clone();
    let later = rt.accept(OWNER, CLIENT).await;
    let log = rt.replay().await;
    assert!(rt.inbox.process_page(LIMIT).await.is_err());
    assert_eq!(rt.replay().await, log);
    assert_eq!(rt.reader().pending(1).await.unwrap().events[0], notice);
    assert_eq!(rt.links().await[0].source, later.id);
    rt.process().await;
    assert_eq!(rt.messages_after_prompt().await.len(), 2);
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
    assert!(rt.inbox.process_page(LIMIT).await.is_err());
    assert_eq!(
        rt.reader().pending(1).await.unwrap().events[0],
        *rt.replay().await.last().unwrap()
    );
    let existing = sessions
        .get_or_create(&super_agent_session_id(), user, ChannelType::owner())
        .await
        .unwrap();
    assert_eq!(existing.trigger, TriggerSource::User);
    assert_eq!(rt.active().await, [original]);
    assert!(rt.supervisor.is_empty());
}

#[tokio::test]
async fn unknown_versions_and_corrupt_payloads_block_only_the_session_inbox() {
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
    struct FutureInput {
        receipt: EventId,
    }
    impl Event for FutureInput {
        const PRODUCER: &'static str = SuperAgentInputAccepted::PRODUCER;
        const KIND: &'static str = SuperAgentInputAccepted::KIND;
        const VERSION: u32 = SuperAgentInputAccepted::VERSION + 1;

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
                    event: FutureInput { receipt: unrelated },
                })
                .await
                .unwrap()
        } else {
            rt.db.store.events.publish_for_test(fact).await.unwrap()
        };
        rt.accept(OWNER, CLIENT).await;
        let log = rt.replay().await;
        let other = rt
            .db
            .store
            .events
            .subscribe(EventScope(OWNER.into()), "different".into(), 1);
        let error = rt.inbox.process_page(LIMIT).await.unwrap_err();
        assert!(format!("{error:#}").contains(&format!("position {}", bad.position.0)));
        let page = rt.reader().pending(LIMIT).await.unwrap();
        assert_eq!(page.checkpoint, log[0].reference.position);
        assert_eq!(page.events[0].reference, bad);
        assert_eq!(rt.replay().await, log);
        assert_eq!(other.pending(LIMIT).await.unwrap().events, log);
        assert_eq!(rt.links().await.len(), 1);
        rt.supervisor.shutdown_all().await;
    }
}

#[tokio::test]
async fn an_event_misrouted_to_a_chat_actor_stays_pending_without_reading_input() {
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
        Arc::new(move |reference, _| {
            observed.store(true, Ordering::SeqCst);
            Box::pin(async move { Ok(test_input(reference.id)) })
        }),
    )
    .await;
    let input = rt.accept(OWNER, CLIENT).await;
    let result = tokio::time::timeout(WAIT, rt.inbox.process_page(LIMIT))
        .await
        .unwrap();
    assert!(result.is_err());
    assert!(!read.load(Ordering::SeqCst));
    assert_eq!(
        rt.reader().pending(1).await.unwrap().events[0].reference,
        input
    );
    assert!(rt.active().await.is_empty());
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
    let input = rt.accept(OWNER, CLIENT).await;
    let close = async {
        let request = mailbox.recv().await.unwrap();
        assert!(matches!(
            request,
            baybo_agent::actor::AgentMessage::AppendToSuperAgentTranscript(_)
        ));
        assert_eq!(
            rt.reader().pending(1).await.unwrap().events[0].reference,
            input
        );
        drop(request);
    };
    let (result, ()) = tokio::time::timeout(WAIT, async {
        tokio::join!(rt.inbox.process_page(LIMIT), close)
    })
    .await
    .unwrap();
    assert!(result.is_err());
    assert!(rt.active().await.is_empty());
    assert_eq!(
        rt.reader().pending(1).await.unwrap().events[0].reference,
        input
    );
    drop(rt);

    let rt = Runtime::open(&path).await;
    rt.process().await;
    assert_eq!(rt.messages_after_prompt().await.len(), 1);
    assert!(rt.db.stub.captured_requests().is_empty());
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn a_different_super_agent_session_never_consumes_another_destinations_request() {
    let dir = tempdir().unwrap();
    let rt = Runtime::open_with(&dir.path().join("db"), |config| {
        config.super_agent_session_id = SessionId::from("other")
    })
    .await;
    let req = rt.db.claim().await;
    rt.settle(&req, ready()).await;
    let log = rt.replay().await;
    assert!(rt.inbox.process_page(LIMIT).await.is_err());
    assert_eq!(
        rt.reader().pending(1).await.unwrap().events[0],
        *log.last().unwrap()
    );
    assert!(rt.active().await.is_empty());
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
    let input = rt.accept(OWNER, CLIENT).await;
    let wake = tokio::sync::Notify::new();
    let shutdown = CancellationToken::new();
    let observe = async {
        while rt.reader().pending(1).await.unwrap().checkpoint != input.position {
            tokio::task::yield_now().await;
        }
        rt.db.source().await;
        wake.notify_one();
        while !rt.reader().pending(1).await.unwrap().events.is_empty() {
            tokio::task::yield_now().await;
        }
        shutdown.cancel();
        rt.accept(OWNER, SECOND_CLIENT).await
    };
    let (_, pending) = tokio::time::timeout(WAIT, async {
        tokio::join!(rt.inbox.run(&wake, WAIT, shutdown.clone()), observe)
    })
    .await
    .unwrap();
    assert_eq!(
        rt.reader().pending(1).await.unwrap().events[0].reference,
        pending
    );
    assert_eq!(rt.messages_after_prompt().await.len(), 1);
    assert!(rt.db.stub.captured_requests().is_empty());
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn unreadable_and_misbound_inputs_block_until_verified_then_retry_without_material() {
    use std::sync::atomic::AtomicUsize;

    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let reads = Arc::new(AtomicUsize::new(0));
    let count = reads.clone();
    let rt = Runtime::open_with_reader(
        &path,
        |_| {},
        Arc::new(move |reference, _| {
            let index = count.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let mut input = test_input(reference.id);
                match index {
                    0 => anyhow::bail!("material store temporarily unavailable"),
                    1 => input.receipt.owner = "other".into(),
                    2 => input.receipt.super_agent_session_id = SessionId::from("other-session"),
                    3 => input.receipt.client_event_id.clear(),
                    4 => input.receipt.receipt_id = EventId::new(),
                    5 => {}
                    _ => panic!("material reread after commit"),
                }
                Ok(input)
            })
        }),
    )
    .await;
    let input = rt.accept(OWNER, CLIENT).await;
    for _ in 0..5 {
        assert!(rt.inbox.process_page(LIMIT).await.is_err());
        assert_eq!(
            rt.reader().pending(1).await.unwrap().events[0].reference,
            input
        );
        assert!(rt.active().await.is_empty());
    }
    let conn = Connection::open(&path).unwrap();
    fail_ack(&conn, input.position);
    assert!(rt.inbox.process_page(LIMIT).await.is_err());
    assert_eq!(rt.messages_after_prompt().await.len(), 1);
    conn.execute_batch("DROP TRIGGER fail_ack").unwrap();
    rt.process().await;
    assert_eq!(reads.load(Ordering::SeqCst), 6);
    assert_eq!(rt.messages_after_prompt().await.len(), 1);
    assert!(
        rt.db
            .turns
            .list_by_session(&super_agent_session_id(), None)
            .await
            .unwrap()
            .is_empty()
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
    rt.process().await;
    assert!(rt.active().await.is_empty());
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
    rt.process().await;
    assert_eq!(
        rt.messages_after_prompt().await,
        [ChatMessage::work_notification(vec![ContentBlock::Text(
            visible.into()
        )])]
    );
    assert_eq!(rt.db.stub.captured_requests().len(), 2);
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn pausing_an_unfinished_input_releases_the_actor_for_the_next_scan() {
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;
    let dir = tempdir().unwrap();
    let started = Arc::new(Notify::new());
    let reading = started.clone();
    let pause_once = AtomicBool::new(true);
    let rt = Runtime::open_with_reader(
        &dir.path().join("db"),
        |_| {},
        Arc::new(move |reference, _| {
            let reading = reading.clone();
            let wait = pause_once.swap(false, Ordering::SeqCst);
            Box::pin(async move {
                if wait {
                    reading.notify_one();
                    std::future::pending::<()>().await;
                }
                Ok(test_input(reference.id))
            })
        }),
    )
    .await;
    let input = rt.accept(OWNER, CLIENT).await;
    let wake = Notify::new();
    let shutdown = CancellationToken::new();
    tokio::time::timeout(WAIT, async {
        tokio::join!(rt.inbox.run(&wake, WAIT, shutdown.clone()), async {
            started.notified().await;
            shutdown.cancel();
        });
        assert_eq!(
            rt.reader().pending(1).await.unwrap().events[0].reference,
            input
        );
        assert!(rt.active().await.is_empty());
        rt.process().await;
    })
    .await
    .unwrap();
    assert_eq!(rt.messages_after_prompt().await.len(), 1);
    assert!(rt.db.stub.captured_requests().is_empty());
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn stored_question_is_specific_masked_and_bound_to_the_waiting_attempt() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let req = {
        let rt = Runtime::open(&path).await;
        let req = rt.db.claim().await;
        assert_eq!(
            rt.settle(
                &req,
                json!({
                    "outcome": "Blocked",
                    "missing": "Clarification",
                    "body": "Which account should receive the refund for AKIAIOSFODNN7EXAMPLE?"
                })
            )
            .await,
            Decision::WaitingUser
        );
        assert!(rt.worker.result(req.work_id).await.is_err());
        req
    };
    let rt = Runtime::open_with(&path, |config| {
        config.read_result = Arc::new(|_, _| panic!("a question cannot read a final result"));
    })
    .await;
    let id = req.attempt.attempt_id;
    let grant = rt.db.policy.read().clone();
    assert!(
        rt.db
            .manager
            .question_body(
                req.work_id,
                baybo_model::AttemptId::new(),
                &rt.db.turns,
                &grant,
                Utc::now()
            )
            .await
            .is_err()
    );
    let text = rt
        .db
        .manager
        .question_body(req.work_id, id, &rt.db.turns, &grant, Utc::now())
        .await
        .unwrap();
    assert!(text.starts_with("Which account should receive the refund for [{REDACTED_SECRET_"));
    assert!(!text.contains("AKIAIOSFODNN7EXAMPLE"));
    rt.process().await;
    assert_eq!(
        rt.messages_after_prompt().await,
        [ChatMessage::work_notification(vec![ContentBlock::Text(
            text
        )])]
    );
    assert!(rt.db.stub.captured_requests().is_empty());
    rt.db
        .manager
        .answer(req.work_id, id, rt.db.source().await, Utc::now())
        .await
        .unwrap();
    assert!(
        rt.db
            .manager
            .question_body(req.work_id, id, &rt.db.turns, &grant, Utc::now())
            .await
            .is_err()
    );
    let links = rt.links().await;
    assert_eq!(
        links[0].origin,
        DeliveryOrigin::WorkNotification {
            work: req.work_id,
            question: Some(id)
        }
    );
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn uncertain_effects_ask_for_verification_without_reading_a_model_draft() {
    let dir = tempdir().unwrap();
    let rt = Runtime::open_with(&dir.path().join("db"), |config| {
        config.read_result = Arc::new(|_, _| panic!("no result exists for an interrupted effect"));
    })
    .await;
    let req = rt.db.claim().await;
    assert_eq!(
        rt.db
            .manager
            .settle(
                req.work_id,
                req.attempt,
                Execution::UncertainEffects,
                &req.grant,
                Utc::now()
            )
            .await
            .unwrap(),
        Settlement::Applied(Decision::WaitingUser)
    );
    rt.process().await;
    let messages = rt.messages_after_prompt().await;
    let [ContentBlock::Text(body)] = messages[0].content.as_slice() else {
        panic!("expected one verification question")
    };
    assert!(body.contains("external change"));
    assert!(body.contains(&req.work_id.to_string()));
    let links = rt.links().await;
    assert_eq!(
        links[0].origin,
        DeliveryOrigin::WorkNotification {
            work: req.work_id,
            question: Some(req.attempt.attempt_id)
        }
    );
    assert!(rt.db.stub.captured_requests().is_empty());
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn unavailable_result_retries_without_blocking_new_input() {
    let dir = tempdir().unwrap();
    let unavailable = Arc::new(AtomicBool::new(true));
    let fail = unavailable.clone();
    let rt = Runtime::open_with(&dir.path().join("db"), |config| {
        let read = config.read_result.clone();
        config.read_result = Arc::new(move |owner, id| {
            if fail.swap(false, Ordering::SeqCst) {
                Box::pin(async { Err(SuperAgentError::NotFound) })
            } else {
                read(owner, id)
            }
        });
    })
    .await;
    let req = rt.db.claim().await;
    rt.settle(&req, ready()).await;
    let notice = rt.replay().await.last().unwrap().clone();
    let later = rt.accept(OWNER, CLIENT).await;
    let log = rt.replay().await;
    let (_, mut replies) = rt.inbox.subscribe_replies();
    assert!(unavailable.load(Ordering::SeqCst));
    assert!(rt.inbox.process_page(LIMIT).await.is_err());
    assert_eq!(rt.replay().await, log);
    assert_eq!(rt.reader().pending(1).await.unwrap().events[0], notice);
    assert_eq!(rt.links().await[0].source, later.id);
    assert!(replies.try_recv().is_err());
    rt.process().await;
    assert_eq!(replies.try_recv().unwrap(), rt.links().await[1].ordinal);
    assert_eq!(rt.messages_after_prompt().await.len(), 2);
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn revocation_during_result_lookup_is_persisted_even_when_the_read_fails() {
    for read_fails in [true, false] {
        let dir = tempdir().unwrap();
        let revoked = Arc::new(AtomicBool::new(false));
        let changed = revoked.clone();
        let rt = Runtime::open_with(&dir.path().join("db"), |config| {
            let policy = config.current_grant.clone();
            config.current_grant = Arc::new(move |id| {
                if changed.load(Ordering::SeqCst) {
                    Err(GrantError::Denied(GrantDenial::Revoked))
                } else {
                    policy(id)
                }
            });
            config.read_result = Arc::new(move |_, _| {
                revoked.store(!read_fails, Ordering::SeqCst);
                Box::pin(async move {
                    if read_fails {
                        Err(GrantError::Denied(GrantDenial::Revoked).into())
                    } else {
                        Ok(PRIVATE.to_owned())
                    }
                })
            });
        })
        .await;
        let req = rt.db.claim().await;
        rt.settle(&req, ready()).await;
        rt.process().await;
        assert!(rt.active().await.is_empty());
        let log = rt.replay().await;
        let last = log
            .last()
            .unwrap()
            .decode::<NotificationSuppressed>()
            .unwrap()
            .unwrap();
        assert_eq!(last.reason, SuppressionReason::Unauthorized);
        rt.supervisor.shutdown_all().await;
    }
}

#[tokio::test]
async fn expired_frozen_grant_is_conclusive_even_before_live_policy_loads() {
    let dir = tempdir().unwrap();
    let rt = Runtime::open(&dir.path().join("db")).await;
    let req = rt.db.claim().await;
    rt.settle(&req, ready()).await;
    let log = rt.replay().await;
    let row = log.last().unwrap();
    let request = row.decode::<NotificationRequested>().unwrap().unwrap();
    assert!(
        rt.db
            .manager
            .super_agent_session_notice(
                row.reference.id,
                &request,
                &super_agent_session_id(),
                OWNER,
                Err(GrantError::Unavailable),
                req.grant.expires_at
            )
            .await
            .unwrap()
            .is_none()
    );
    rt.process().await;
    assert!(rt.active().await.is_empty());
    let log = rt.replay().await;
    let last = log
        .last()
        .unwrap()
        .decode::<NotificationSuppressed>()
        .unwrap()
        .unwrap();
    assert_eq!(last.reason, SuppressionReason::Unauthorized);
    rt.supervisor.shutdown_all().await;
}

async fn run_on_accepted_input(db: &Fixture, id: &SessionId, content: Vec<ContentBlock>) {
    use baybo_turn::{ContentInput, TurnInput};

    let mut session = db.sessions.get(id).await.unwrap().unwrap();
    let config = db.config(Arc::new(|_, _| panic!("no Worker materials")));
    let mut agent = (config.build_agent_loop)(&session);
    agent.restore_transcript_from_store().await.unwrap();
    let recorder = Arc::new((config.build_span_recorder)(id));
    db.stub.push_response(LlmResponse {
        content: "A normal reply".into(),
        ..reply(ready())
    });
    Box::pin(agent.run(
        &mut session,
        TurnInput::UserChat(ContentInput { content }),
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
}

#[tokio::test]
async fn user_chat_can_run_on_an_accepted_input_without_appending_it_again() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let id = super_agent_session_id();
    let (accepted, content) = {
        let rt = Runtime::open(&path).await;
        let accepted = rt.accept(OWNER, CLIENT).await;
        let conn = Connection::open(&path).unwrap();
        fail_ack(&conn, accepted.position);
        assert!(rt.inbox.process_page(LIMIT).await.is_err());
        let [message]: [ChatMessage; 1] = rt.messages_after_prompt().await.try_into().unwrap();
        assert!(rt.db.stub.captured_requests().is_empty());
        rt.supervisor.shutdown_all().await;
        conn.execute_batch("DROP TRIGGER fail_ack").unwrap();
        (accepted, message.content)
    };
    {
        let db = Fixture::open(&path).await;
        run_on_accepted_input(&db, &id, content).await;
        let calls = db.stub.captured_requests();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].messages[0].role, Role::System);
        let last = calls[0].messages.last().unwrap();
        assert_eq!(last.role, Role::User);
        assert_eq!(baybo_llm::multimodal::extract_text(&last.content), ECHO);
        let active = db.sessions.load_active_session_messages(&id).await.unwrap();
        assert_eq!(active.len(), 3);
        assert_eq!(active[0].role, Role::System);
        assert_eq!(active[1].platform_msg_id(), CLIENT);
        assert_eq!(active.last().unwrap().role, Role::Assistant);
        assert!(
            db.sessions
                .chat_history(&id, &ChannelType::owner(), OWNER)
                .await
                .unwrap()
                .unwrap()
                .compaction_boundaries()
                .await
                .unwrap()
                .is_empty()
        );
        let summary = ChatMessage::system(vec![ContentBlock::Text("summarized".into())]);
        db.sessions
            .apply_session_compaction(&id, &[summary])
            .await
            .unwrap();
    }
    let rt =
        Runtime::open_with_reader(&path, |_| {}, Arc::new(|_, _| panic!("already recorded"))).await;
    let (_, mut replies) = rt.inbox.subscribe_replies();
    rt.process().await;
    assert!(replies.try_recv().is_err());
    assert_eq!(rt.active().await.len(), 1);
    let history = rt
        .db
        .sessions
        .chat_history(&id, &ChannelType::owner(), OWNER)
        .await
        .unwrap()
        .unwrap()
        .since(-1, LIMIT)
        .await
        .unwrap();
    assert_eq!(history.len(), 3);
    assert_eq!(history[0].message.role, Role::System);
    assert_eq!(history[1].ordinal, 1);
    assert_eq!(history[1].message.platform_msg_id(), CLIENT);
    assert_eq!(history[2].message.role, Role::Assistant);
    assert_eq!(history[1].delivery.as_ref().unwrap().source, accepted.id);
    assert!(history[2].delivery.is_none());
    assert_eq!(
        rt.reader().pending(1).await.unwrap().checkpoint,
        accepted.position
    );
    assert!(rt.db.stub.captured_requests().is_empty());
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn accepted_text_is_not_a_slash_invocation_after_restart() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let id = super_agent_session_id();
    let content = {
        let rt = Runtime::open_with_reader(
            &path,
            |_| {},
            Arc::new(|reference, _| {
                Box::pin(async move {
                    Ok(SuperAgentSessionInput {
                        text: "/work-guide is literal owner text".into(),
                        ..test_input(reference.id)
                    })
                })
            }),
        )
        .await;
        rt.accept(OWNER, CLIENT).await;
        rt.process().await;
        let [message]: [ChatMessage; 1] = rt.messages_after_prompt().await.try_into().unwrap();
        rt.supervisor.shutdown_all().await;
        message.content
    };
    let db = Fixture::open(&path).await;
    db.skills.register(
        baybo_skills::loader::parse_skill_md(
            r#"---
name: work-guide
description: Registered skill to distinguish owner text from explicit invocation
version: 1.0.0
---
marker-for-work-guide-body"#,
            "work-guide",
        )
        .unwrap(),
    );
    run_on_accepted_input(&db, &id, content).await;
    let calls = db.stub.captured_requests();
    assert_eq!(calls.len(), 1);
    let sent = serde_json::to_string(&calls[0].messages).unwrap();
    assert!(sent.contains("/work-guide is literal owner text"));
    assert!(
        !sent.contains("marker-for-work-guide-body"),
        "skill body reached inference"
    );
}

#[tokio::test]
async fn failed_hydration_does_not_reseed_or_acknowledge() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let id = super_agent_session_id();
    {
        let rt = Runtime::open(&path).await;
        rt.accept(OWNER, CLIENT).await;
        rt.process().await;
        rt.supervisor.shutdown_all().await;
    }
    let rt = Runtime::open(&path).await;
    let conn = Connection::open(&path).unwrap();
    // Break decoding of a prior user row in the temporary fixture only.
    let original: String = conn
        .query_row(
            "SELECT content FROM session_messages WHERE session_id=?1 AND ordinal=1",
            [id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    let update = "UPDATE session_messages SET content=?1 WHERE session_id=?2 AND ordinal=1";
    assert_eq!(conn.execute(update, ["{}", id.as_str()]).unwrap(), 1);
    assert!(
        rt.db
            .sessions
            .load_active_session_messages(&id)
            .await
            .is_err()
    );
    let second = rt.accept(OWNER, SECOND_CLIENT).await;
    let result = rt.inbox.process_page(LIMIT).await;
    assert_eq!(
        conn.execute(update, [original.as_str(), id.as_str()])
            .unwrap(),
        1
    );
    assert!(result.is_err());
    assert_eq!(rt.messages_after_prompt().await.len(), 1);
    assert_ne!(
        rt.reader().pending(1).await.unwrap().checkpoint,
        second.position
    );
    rt.process().await;
    let messages = rt.messages_after_prompt().await;
    assert_eq!(
        messages
            .iter()
            .map(ChatMessage::platform_msg_id)
            .collect::<Vec<_>>(),
        [CLIENT, SECOND_CLIENT]
    );
    assert_eq!(
        rt.reader().pending(1).await.unwrap().checkpoint,
        second.position
    );
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn same_binding_save_persists_actor_state() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    let id = super_agent_session_id();
    let mut session = db
        .sessions
        .get_or_create_super_agent_session(&id, OWNER)
        .await
        .unwrap();
    let losing_creator = session.clone();
    session
        .state
        .extra
        .insert("actor-state".into(), json!(true));
    session.last_active += chrono::Duration::seconds(1);
    db.sessions.save_actor_state(&session).await.unwrap();
    db.store
        .session
        .insert_if_absent(&losing_creator)
        .await
        .unwrap();
    let mut forged = losing_creator;
    forged.user.id = "other".into();
    db.store.session.save(&forged).await.unwrap();
    let saved = db.sessions.get(&id).await.unwrap().unwrap();
    assert!(saved.is_super_agent_session_for(OWNER));
    assert_eq!(saved.last_active, session.last_active);
    assert_eq!(saved.state.extra.get("actor-state"), Some(&json!(true)));
}

#[tokio::test]
async fn denial_during_result_read_survives_permission_restoration() {
    let dir = tempdir().unwrap();
    let rt = Runtime::open_with(&dir.path().join("db"), |config| {
        let permit = AtomicBool::new(false);
        config.read_result = Arc::new(move |_, _| {
            let allowed = permit.swap(true, Ordering::SeqCst);
            Box::pin(async move {
                if allowed {
                    Ok(PRIVATE.to_owned())
                } else {
                    Err(SuperAgentError::Denied)
                }
            })
        });
    })
    .await;
    let request = rt.db.claim().await;
    rt.settle(&request, ready()).await;
    rt.process().await;
    rt.process().await;
    assert!(rt.active().await.is_empty());
    rt.supervisor.shutdown_all().await;
    let log = rt.replay().await;
    let suppression = log
        .last()
        .unwrap()
        .decode::<NotificationSuppressed>()
        .unwrap()
        .unwrap();
    assert_eq!(suppression.reason, SuppressionReason::Unauthorized);
}

#[tokio::test]
async fn input_reader_cannot_substitute_another_client_key() {
    let dir = tempdir().unwrap();
    let rt = Runtime::open_with_reader(
        &dir.path().join("db"),
        |_| {},
        Arc::new(|reference, _| {
            Box::pin(async move {
                let mut input = test_input(reference.id);
                input.receipt.client_event_id = SECOND_CLIENT.into();
                Ok(input)
            })
        }),
    )
    .await;
    let accepted = rt.accept(OWNER, CLIENT).await;
    assert!(rt.inbox.process_page(LIMIT).await.is_err());
    assert!(rt.active().await.is_empty());
    assert_eq!(
        rt.reader().pending(1).await.unwrap().events[0].reference,
        accepted
    );
    rt.supervisor.shutdown_all().await;
}

#[tokio::test]
async fn store_checks_client_key_and_provenance_even_without_the_actor() {
    use baybo_store::session::{SuperAgentSessionAppend, SuperAgentSessionIntent};

    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let rt = Runtime::open(&path).await;
    let id = super_agent_session_id();
    rt.db
        .sessions
        .get_or_create_super_agent_session(&id, OWNER)
        .await
        .unwrap();
    let source = rt.accept(OWNER, CLIENT).await;
    let evidence = SuperAgentSessionAppend {
        owner: OWNER.into(),
        scope: EventScope(OWNER.into()),
        source: source.id,
        intent: SuperAgentSessionIntent::Input,
    };
    for (make, key) in [
        (
            ChatMessage::super_agent_input as fn(Vec<ContentBlock>) -> ChatMessage,
            SECOND_CLIENT,
        ),
        (ChatMessage::user, CLIENT),
        (ChatMessage::user_interjection, CLIENT),
    ] {
        let message = make(vec![ContentBlock::Text(ECHO.into())]).with_platform_msg_id(key);
        assert!(
            rt.db
                .sessions
                .append_super_agent_session_message(&id, &evidence, &message)
                .await
                .is_err()
        );
    }
    assert!(rt.active().await.is_empty());
    rt.process().await;
    assert_eq!(
        rt.messages_after_prompt().await[0].platform_msg_id(),
        CLIENT
    );
    rt.supervisor.shutdown_all().await;

    let conn = Connection::open(path).unwrap();
    conn.execute(
        "UPDATE session_messages SET source_event_id = NULL WHERE source_event_id=?1",
        [source.id.to_string()],
    )
    .unwrap();
    let history = rt
        .db
        .sessions
        .chat_history(&id, &ChannelType::owner(), OWNER)
        .await
        .unwrap()
        .unwrap();
    assert!(history.since(-1, LIMIT).await.is_err());
    assert!(history.tail(None, LIMIT).await.is_err());
}

#[tokio::test]
async fn project_event_cannot_authorize_an_owner_echo() {
    use baybo_store::session::{SuperAgentSessionAppend, SuperAgentSessionIntent};

    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    let id = super_agent_session_id();
    db.sessions
        .get_or_create_super_agent_session(&id, OWNER)
        .await
        .unwrap();
    let source = db.source().await;
    let evidence = SuperAgentSessionAppend {
        owner: OWNER.into(),
        scope: EventScope(OWNER.into()),
        source,
        intent: SuperAgentSessionIntent::Input,
    };
    let message = ChatMessage::super_agent_input(vec![ContentBlock::Text("test".into())])
        .with_platform_msg_id(CLIENT);
    let result = db
        .sessions
        .append_super_agent_session_message(&id, &evidence, &message)
        .await;
    assert!(
        result.is_err(),
        "an IssueRunSettled event was accepted as a receipt: {result:?}"
    );
}

#[tokio::test]
async fn a_pinned_checkpoint_allows_later_pages_and_catches_up_without_a_second_echo() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let rt = Runtime::open(&path).await;
    rt.db
        .sessions
        .get_or_create_super_agent_session(&super_agent_session_id(), OWNER)
        .await
        .unwrap();
    let first = rt.accept(OWNER, CLIENT).await;
    let conn = Connection::open(&path).unwrap();
    fail_ack(&conn, first.position);
    for _ in 0..LIMIT {
        rt.db.source().await;
    }
    let last = rt.accept(OWNER, SECOND_CLIENT).await;
    let wake = tokio::sync::Notify::new();
    let shutdown = tokio_util::sync::CancellationToken::new();
    let observe = async {
        while rt.links().await.len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            rt.reader().pending(1).await.unwrap().events[0].reference,
            first
        );
        conn.execute_batch("DROP TRIGGER fail_ack").unwrap();
        wake.notify_one();
        while rt.reader().pending(1).await.unwrap().checkpoint != last.position {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        shutdown.cancel();
    };
    tokio::time::timeout(WAIT * 2, async {
        tokio::join!(rt.inbox.run(&wake, WAIT, shutdown.clone()), observe)
    })
    .await
    .unwrap();
    let links = rt.links().await;
    assert_eq!(links.len(), 2);
    assert_eq!(links[0].source, first.id);
    assert_eq!(links[1].source, last.id);
    rt.supervisor.shutdown_all().await;
}
