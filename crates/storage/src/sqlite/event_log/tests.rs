use baybo_model::{
    AttemptId, IssueEventId, IssueId, IssueRunId, ProjectId, SessionId, TurnId, WorkId,
};
use baybo_store::cron::{CronExecutionRecorded, cron_job_subject};
use baybo_store::error::EventDecodeError;
use baybo_store::project::{IssueRunOutcome, IssueRunSettled, issue_run_subject};
use baybo_store::work::{
    AttemptClaimed, AttemptEnded, NotificationRequested, WorkCompleted, WorkInputAssigned,
    work_subject,
};
use chrono::{DateTime, Utc};
use tempfile::tempdir;

use super::*;
use crate::Store;

const START: EventPosition = EventPosition(0);

#[test]
fn notification_payload_names_the_super_agent_session() {
    let request = NotificationRequested {
        work_id: WorkId::new(),
        result_version: 1,
        super_agent_session_id: SessionId::from("owner-session"),
    };
    let payload = serde_json::json!({
        "work_id": request.work_id,
        "result_version": 1,
        "super_agent_session_id": "owner-session",
    });
    assert_eq!(serde_json::to_value(&request).unwrap(), payload);
    assert_eq!(
        serde_json::from_value::<NotificationRequested>(payload).unwrap(),
        request
    );
}

fn scope() -> EventScope {
    EventScope("owner".into())
}

fn settlement(run: &str, outcome: IssueRunOutcome) -> IssueRunSettled {
    IssueRunSettled {
        project_id: ProjectId::parse("p1").unwrap(),
        issue_id: IssueId::from("i1"),
        run_id: IssueRunId::from(run),
        timeline_id: IssueEventId::from("t1".to_owned()),
        outcome,
    }
}

fn execution(job: &str) -> CronExecutionRecorded {
    CronExecutionRecorded {
        job_id: job.into(),
        execution_id: "e1".into(),
        scheduled_fire_time: DateTime::<Utc>::UNIX_EPOCH,
    }
}

fn envelope<E>(key: &str, event: E) -> EventFact<E> {
    EventFact {
        scope: scope(),
        dedup_key: key.into(),
        cause: None,
        occurred_at: DateTime::<Utc>::UNIX_EPOCH,
        event,
    }
}

fn fact(key: &str) -> EventFact<IssueRunSettled> {
    envelope(key, settlement("r1", IssueRunOutcome::Done))
}

async fn publish<E: Event + PartialEq + Send + Sync + 'static>(
    store: &Store,
    event: EventFact<E>,
) -> Result<EventRef, StorageError> {
    store.events.publish_for_test(event).await
}

// Example producer for sibling adapters. Even a failure *after* append must
// unwind the entire transaction.
async fn decide(
    store: &Store,
    request: i64,
    event: EventFact<IssueRunSettled>,
) -> Result<Option<EventRef>, StorageError> {
    let id = EventId::new();
    store
        .events
        .pool
        .interact_write("test.decide", move |conn| {
            let tx = conn.transaction()?;
            if tx.execute(
                "UPDATE requests SET decided = 1 WHERE id = ?1 AND decided = 0",
                [request],
            )? == 0
            {
                return Ok(None);
            }
            let reference = append_in_tx(&tx, id, &event)?;
            tx.execute("INSERT INTO receipts VALUES (?1)", [request])?;
            tx.commit()?;
            Ok(Some(reference))
        })
        .await
}

#[tokio::test]
async fn state_and_event_commit_or_rollback_together() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("db")).await.unwrap();
    store
        .events
        .pool
        .interact_write("test.fixture", |conn| {
            let tx = conn.transaction()?;
            tx.execute_batch(
                r#"CREATE TABLE requests(id INTEGER PRIMARY KEY, decided INTEGER);
                   INSERT INTO requests VALUES (1,0),(2,0),(3,0);
                   CREATE TABLE receipts(id INTEGER PRIMARY KEY);
                   INSERT INTO receipts VALUES (3);"#,
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
        .unwrap();
    let saved = decide(&store, 1, fact("first")).await.unwrap().unwrap();
    assert_eq!(decide(&store, 1, fact("lost")).await.unwrap(), None);
    let mut conflict = fact("first");
    conflict.event = settlement("r1", IssueRunOutcome::Failed);
    assert!(matches!(
        decide(&store, 2, conflict).await,
        Err(StorageError::Conflict(_))
    ));
    assert!(decide(&store, 3, fact("later")).await.is_err());
    let history = store.events.replay(scope());
    assert_eq!(history.head().await.unwrap(), saved.position);
    store
        .events
        .pool
        .interact("test.verify", |conn| {
            let decided: Vec<i64> = conn
                .prepare("SELECT id FROM requests WHERE decided = 1")?
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            assert_eq!(decided, [1]);
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn reject_empty_keys_subjects_and_invalid_subscriptions_before_delivery() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("db")).await.unwrap();
    assert!(publish(&store, fact(" ")).await.is_err());
    let mut invalid = fact("empty-subject");
    invalid.event = settlement("", IssueRunOutcome::Failed);
    assert!(publish(&store, invalid).await.is_err());
    assert_eq!(store.events.replay(scope()).head().await.unwrap(), START);
    publish(&store, fact("valid")).await.unwrap();
    for (consumer, version) in [("reader", 0), (" ", 1)] {
        let reader = store.events.subscribe(scope(), consumer.into(), version);
        assert!(reader.pending(1).await.is_err());
    }
}

#[tokio::test]
async fn racing_pools_share_one_identity_and_reject_different_facts() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let a = Store::open(&path).await.unwrap();
    let b = Store::open(&path).await.unwrap();
    let mut event = fact("once");
    event.occurred_at = Utc::now();
    let (left, right) = tokio::join!(publish(&a, event.clone()), publish(&b, event.clone()));
    let first = left.unwrap();
    assert_eq!(right.unwrap(), first);
    let mut changed = event.clone();
    changed.cause = Some(first.id);
    assert!(matches!(
        publish(&a, changed).await,
        Err(StorageError::Conflict(_))
    ));
    let mut other = fact("race");
    other.event = settlement("r1", IssueRunOutcome::Failed);
    let (left, right) = tokio::join!(publish(&a, fact("race")), publish(&b, other));
    assert!(matches!(
        (left, right),
        (Ok(_), Err(StorageError::Conflict(_))) | (Err(StorageError::Conflict(_)), Ok(_))
    ));
    let event = envelope(&event.dedup_key, execution("j1"));
    let third = publish(&b, event).await.unwrap();
    let rows = a
        .events
        .replay(scope())
        .read(START, third.position, None, 10)
        .await
        .unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].reference, first);
    assert_eq!(rows[2].reference, third);
}

#[tokio::test]
async fn scoped_readers_remain_usable_after_assembly_drops_the_store() {
    let dir = tempdir().unwrap();
    let (history, reader, saved) = {
        let store = Store::open(dir.path().join("db")).await.unwrap();
        let history = store.events.replay(scope());
        let reader = store.events.subscribe(scope(), "worker".into(), 1);
        let saved = publish(&store, fact("one")).await.unwrap();
        (history, reader, saved)
    };

    assert_eq!(history.head().await.unwrap(), saved.position);
    let pending = reader.pending(1).await.unwrap();
    assert_eq!(pending.events[0].reference, saved);
    assert!(
        reader
            .acknowledge(pending.checkpoint, saved.position)
            .await
            .unwrap()
    );
    assert!(reader.pending(1).await.unwrap().events.is_empty());
}

#[tokio::test]
async fn independent_restart_before_and_after_ack_and_read_only_replay() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let open_a = |s: &Store| s.events.subscribe(scope(), "A".into(), 1);
    let open_b = |s: &Store| s.events.subscribe(scope(), "B".into(), 1);
    let (first, second, third, before) = {
        let store = Store::open(&path).await.unwrap();
        let first = publish(&store, fact("1")).await.unwrap();
        let second = publish(&store, fact("2")).await.unwrap();
        let third = publish(&store, fact("3")).await.unwrap();
        let before = open_a(&store).pending(2).await.unwrap();
        assert_eq!(before, open_b(&store).pending(2).await.unwrap());
        (first.position, second.position, third.position, before)
    };
    {
        let store = Store::open(&path).await.unwrap();
        let a = open_a(&store);
        let b = open_b(&store);
        assert_eq!(a.pending(2).await.unwrap(), before);
        assert!(a.acknowledge(START, first).await.unwrap());
        drop(a);
        assert!(b.acknowledge(START, first).await.unwrap());
        assert!(b.acknowledge(first, second).await.unwrap());
        assert!(b.acknowledge(second, third).await.unwrap());
    }
    let store = Store::open(&path).await.unwrap();
    let a = open_a(&store);
    let b = open_b(&store);
    let remaining = a.pending(3).await.unwrap();
    assert_eq!(remaining.checkpoint, first);
    assert_eq!(
        remaining
            .events
            .iter()
            .map(|e| e.reference.position)
            .collect::<Vec<_>>(),
        [second, third]
    );
    let done = b.pending(1).await.unwrap();
    assert_eq!(done.checkpoint, third);
    assert!(done.events.is_empty());

    let replay = store.events.replay(scope());
    let all = replay
        .read(START, replay.head().await.unwrap(), None, 3)
        .await
        .unwrap();
    assert_eq!(&all[..2], before.events);
    assert_eq!(&all[1..], remaining.events);
    assert_eq!(a.pending(3).await.unwrap(), remaining);
    assert_eq!(b.pending(1).await.unwrap(), done);
    assert_eq!(
        store
            .events
            .subscribe(scope(), "A".into(), 2)
            .pending(2)
            .await
            .unwrap(),
        before
    );
}

#[tokio::test]
async fn acknowledgements_are_contiguous_scoped_and_compare_the_old_position() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let store = Store::open(&path).await.unwrap();
    let peer = Store::open(&path).await.unwrap();
    let p1 = publish(&store, fact("1")).await.unwrap().position;
    let mut foreign = fact("1");
    foreign.scope = EventScope("other".into());
    let other = store
        .events
        .subscribe(foreign.scope.clone(), "reader".into(), 1);
    let gap = publish(&store, foreign).await.unwrap().position;
    let p2 = publish(&store, fact("2")).await.unwrap().position;
    let a = store.events.subscribe(scope(), "reader".into(), 1);
    let b = peer.events.subscribe(scope(), "reader".into(), 1);

    assert!(!a.acknowledge(START, p2).await.unwrap());
    assert!(!b.acknowledge(p1, p2).await.unwrap());
    let (left, right) = tokio::join!(a.acknowledge(START, p1), b.acknowledge(START, p1));
    assert_ne!(left.unwrap(), right.unwrap());
    assert!(!a.acknowledge(p1, gap).await.unwrap());
    assert!(!b.acknowledge(p1, p1).await.unwrap());
    assert!(b.acknowledge(p1, p2).await.unwrap());
    assert!(!a.acknowledge(p1, p2).await.unwrap());
    assert!(!a.acknowledge(p2, EventPosition(p2.0 + 1)).await.unwrap());
    assert_eq!(other.pending(5).await.unwrap().events.len(), 1);
    assert!(other.acknowledge(START, gap).await.unwrap());
    assert_eq!(a.pending(1).await.unwrap().checkpoint, p2);
}

#[tokio::test]
async fn replay_filters_before_limiting_and_freezes_the_upper_bound() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("db")).await.unwrap();
    let history = store.events.replay(scope());
    assert_eq!(history.head().await.unwrap(), START);
    let wrong_type = envelope("other-type", execution("r1"));
    publish(&store, wrong_type).await.unwrap();
    let mut wrong_id = fact("other-id");
    wrong_id.event = settlement("other", IssueRunOutcome::Done);
    publish(&store, wrong_id).await.unwrap();
    let mut foreign = fact("1");
    foreign.scope = EventScope("other".into());
    publish(&store, foreign).await.unwrap();

    let first = publish(&store, fact("1")).await.unwrap();
    let mut event = fact("2");
    event.occurred_at -= chrono::Duration::days(1);
    event.cause = Some(first.id);
    let second = publish(&store, event.clone()).await.unwrap();
    let through = history.head().await.unwrap();
    assert_eq!(through, second.position);
    publish(&store, fact("3")).await.unwrap();
    let subject = Some(&event.event.subject());
    for limit in [0, MAX_EVENT_PAGE + 1] {
        assert!(history.read(START, through, subject, limit).await.is_err());
    }
    let page = history.read(START, through, subject, 1).await.unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].reference, first);
    let tail = history
        .read(first.position, through, subject, MAX_EVENT_PAGE)
        .await
        .unwrap();
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0].reference, second);
    assert_eq!(tail[0].cause, event.cause);
    assert_eq!(tail[0].occurred_at, event.occurred_at);
    assert_eq!(
        tail[0].decode::<IssueRunSettled>().unwrap(),
        Some(event.event)
    );
    assert!(
        history
            .read(second.position, through, subject, 1)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn an_event_that_loses_a_field_cannot_enter_the_log() {
    #[derive(serde::Serialize, serde::Deserialize, PartialEq)]
    struct Decision {
        id: u64,
        #[serde(skip)]
        accepted: bool,
    }

    impl Event for Decision {
        const PRODUCER: &'static str = "test";
        const KIND: &'static str = "Decision";
        const VERSION: u32 = 1;

        fn subject(&self) -> EventSubject {
            EventSubject::new("request", self.id)
        }
    }

    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("db")).await.unwrap();
    let decision = Decision {
        id: 1,
        accepted: true,
    };
    assert!(matches!(
        publish(&store, envelope("lossy", decision)).await,
        Err(StorageError::Storage(_))
    ));
    assert_eq!(store.events.replay(scope()).head().await.unwrap(), START);
}

#[tokio::test]
async fn a_new_domain_can_publish_and_decode_without_a_shared_registry() {
    #[derive(serde::Serialize, serde::Deserialize, Debug, PartialEq)]
    struct DocumentReviewed {
        document_id: u64,
        accepted: bool,
    }

    impl Event for DocumentReviewed {
        const PRODUCER: &'static str = "review";
        const KIND: &'static str = "DocumentReviewed";
        const VERSION: u32 = 2;

        fn subject(&self) -> EventSubject {
            EventSubject::new("document", self.document_id)
        }
    }

    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("db")).await.unwrap();
    publish(&store, fact("one")).await.unwrap();
    let review = || DocumentReviewed {
        document_id: 42,
        accepted: true,
    };
    let saved = publish(&store, envelope("one", review())).await.unwrap();
    assert_eq!(
        publish(&store, envelope("one", review())).await.unwrap(),
        saved
    );
    let reader = store.events.subscribe(scope(), "reviewer".into(), 1);
    let page = reader.pending(2).await.unwrap();
    assert_eq!(page.events[0].decode::<DocumentReviewed>(), Ok(None));
    assert_eq!(page.events[1].decode::<IssueRunSettled>(), Ok(None));
    assert_eq!(
        page.events[1].decode::<DocumentReviewed>(),
        Ok(Some(review()))
    );
    let rows = store
        .events
        .replay(scope())
        .read(START, saved.position, Some(&review().subject()), 1)
        .await
        .unwrap();
    assert_eq!(rows, page.events[1..]);
}

async fn round_trip<E>(store: &Store, event: E, subject: &EventSubject)
where
    E: Event + Clone + PartialEq + std::fmt::Debug + Send + Sync + 'static,
{
    let history = store.events.replay(scope());
    let after = history.head().await.unwrap();
    let fact = envelope(E::KIND, event);
    let saved = publish(store, fact.clone()).await.unwrap();
    assert_eq!(publish(store, fact.clone()).await.unwrap(), saved);
    let page = history
        .read(after, saved.position, Some(subject), 1)
        .await
        .unwrap();
    assert_eq!(page[0].reference, saved);
    assert_eq!(page[0].decode::<E>().unwrap(), Some(fact.event));
}

#[tokio::test]
async fn all_event_kinds_round_trip_with_their_indexed_subjects() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("db")).await.unwrap();
    let work_id = WorkId::new();
    let attempt_id = AttemptId::new();
    let turn_id = TurnId::new();
    let work = work_subject(&work_id);

    round_trip(
        &store,
        settlement("r1", IssueRunOutcome::Cancelled),
        &issue_run_subject(&IssueRunId::from("r1")),
    )
    .await;
    round_trip(
        &store,
        WorkInputAssigned {
            work_id,
            input_seq: 1,
            source_event_id: EventId::new(),
        },
        &work,
    )
    .await;
    round_trip(
        &store,
        AttemptClaimed {
            work_id,
            attempt_id,
            session_id: SessionId::from("worker"),
            turn_id,
            through_seq: 1,
        },
        &work,
    )
    .await;
    round_trip(
        &store,
        AttemptEnded {
            work_id,
            attempt_id,
            turn_id,
        },
        &work,
    )
    .await;
    round_trip(
        &store,
        WorkCompleted {
            work_id,
            result_version: 1,
        },
        &work,
    )
    .await;
    round_trip(
        &store,
        NotificationRequested {
            work_id,
            result_version: 1,
            super_agent_session_id: SessionId::from("owner-session"),
        },
        &work,
    )
    .await;
    round_trip(&store, execution("j1"), &cron_job_subject("j1")).await;

    let payload: String = store
        .events
        .pool
        .interact("test.payload", |conn| {
            Ok(conn.query_row(
                "SELECT payload FROM event_log WHERE producer = ?1 AND kind = ?2",
                [WorkCompleted::PRODUCER, WorkCompleted::KIND],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&payload).unwrap(),
        serde_json::json!({"work_id": work_id, "result_version": 1})
    );
}

#[tokio::test]
async fn skipped_pages_advance_but_required_decode_failures_stop_only_their_reader() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("db")).await.unwrap();
    store
        .events
        .pool
        .interact_write("test.future_events", |conn| {
            let tx = conn.transaction()?;
            let payload = r#"{
                "project_id":"p1", "issue_id":"i1", "run_id":"r1",
                "timeline_id":"t1", "outcome":"done"
            }"#;
            let deep = format!("{}0{}", "[".repeat(150), "]".repeat(150));
            for (key, producer, kind, version, subject, data) in [
                ("skip", "project", "FutureKind", 99, "r1", deep.as_str()),
                ("other", "another", "IssueRunSettled", 99, "r1", "{}"),
                ("known", "project", "IssueRunSettled", 1, "r1", payload),
                ("future", "project", "IssueRunSettled", 2, "r1", payload),
                ("bad", "project", "IssueRunSettled", 1, "r1", "{}"),
                ("mismatch", "project", "IssueRunSettled", 1, "r2", payload),
                ("wrong-kind", "work", "AttemptClaimed", 1, "r1", payload),
            ] {
                tx.execute(
                    r#"INSERT INTO event_log
                       (event_id, scope, producer, dedup_key, kind, schema_version,
                        subject_kind, subject_id, occurred_at, payload)
                       VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'issue_run', ?7, 0, ?8)"#,
                    params![
                        EventId::new().to_string(),
                        scope().0,
                        producer,
                        key,
                        kind,
                        version,
                        subject,
                        data
                    ],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
        .unwrap();

    let reader = store.events.subscribe(scope(), "projection".into(), 1);
    for _ in 0..2 {
        let page = reader.pending(1).await.unwrap();
        let row = &page.events[0];
        assert_eq!(row.decode::<IssueRunSettled>(), Ok(None));
        assert!(
            reader
                .acknowledge(page.checkpoint, row.reference.position)
                .await
                .unwrap()
        );
    }
    let valid = reader.pending(1).await.unwrap();
    let row = &valid.events[0];
    assert_eq!(
        row.decode::<IssueRunSettled>().unwrap(),
        Some(fact("known").event)
    );
    assert_eq!(publish(&store, fact("known")).await.unwrap(), row.reference);
    assert!(
        reader
            .acknowledge(valid.checkpoint, row.reference.position)
            .await
            .unwrap()
    );
    let pending = reader.pending(4).await.unwrap();
    let rows = &pending.events;
    assert_eq!(
        rows[0].decode::<IssueRunSettled>(),
        Err(EventDecodeError::UnsupportedVersion {
            position: rows[0].reference.position,
            version: 2,
        })
    );
    for row in &rows[1..=2] {
        assert_eq!(
            row.decode::<IssueRunSettled>(),
            Err(EventDecodeError::InvalidPayload {
                position: row.reference.position
            })
        );
    }
    assert_eq!(
        rows[3].decode::<AttemptClaimed>(),
        Err(EventDecodeError::InvalidPayload {
            position: rows[3].reference.position
        })
    );
    for key in ["future", "bad", "mismatch"] {
        assert!(matches!(
            publish(&store, fact(key)).await,
            Err(StorageError::Conflict(_))
        ));
    }

    let counter = store.events.subscribe(scope(), "count".into(), 1);
    let mut expected = START;
    for event in counter.pending(7).await.unwrap().events {
        assert_eq!(event.decode::<CronExecutionRecorded>(), Ok(None));
        assert!(
            counter
                .acknowledge(expected, event.reference.position)
                .await
                .unwrap()
        );
        expected = event.reference.position;
    }
    assert_eq!(expected, rows[3].reference.position);
    assert_eq!(reader.pending(4).await.unwrap(), pending);
}

#[tokio::test]
async fn adding_the_log_preserves_existing_sessions_and_does_not_backfill() {
    use baybo_model::{ChannelType, ChatMessage, ContentBlock, User};
    use baybo_session::SessionManager;

    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let message = ChatMessage::user(vec![ContentBlock::Text("before upgrade".into())]);
    let session_id = {
        let store = Store::open(&path).await.unwrap();
        let sessions = SessionManager::new(store.session.clone(), store.session_folder.clone());
        let user = User {
            id: "owner".into(),
            name: None,
            channel: ChannelType::tui(),
        };
        let session = sessions
            .create_session(user, ChannelType::tui())
            .await
            .unwrap();
        store
            .session
            .append_session_message(&session.id, &message)
            .await
            .unwrap();
        assert!(store.session.set_hidden(&session.id, true).await.unwrap());

        // Reconstruct the supported pre-log schema without copying the baseline DDL.
        store
            .events
            .pool
            .interact_write("test.pre_log_schema", |conn| {
                let tx = conn.transaction()?;
                tx.execute_batch("DROP TABLE event_checkpoints; DROP TABLE event_log;")?;
                tx.commit()?;
                Ok(())
            })
            .await
            .unwrap();
        session.id
    };
    let store = Store::open(&path).await.unwrap();
    let count: i64 = store
        .events
        .pool
        .interact("test.no_backfill", |conn| {
            Ok(conn.query_row("SELECT COUNT(*) FROM event_log", [], |row| row.get(0))?)
        })
        .await
        .unwrap();
    assert_eq!(count, 0);
    let first = publish(&store, fact("1")).await.unwrap();
    let reader = |s: &Store| s.events.subscribe(scope(), "reader".into(), 1);
    assert!(
        reader(&store)
            .acknowledge(START, first.position)
            .await
            .unwrap()
    );
    drop(store);
    for _ in 0..2 {
        let store = Store::open(&path).await.unwrap();
        let restored = store.session.get(&session_id).await.unwrap().unwrap();
        assert!(restored.hidden);
        let messages = store
            .session
            .load_active_session_messages(&session_id)
            .await
            .unwrap();
        assert_eq!(messages.as_slice(), std::slice::from_ref(&message));
        assert_eq!(publish(&store, fact("1")).await.unwrap(), first);
        let pending = reader(&store).pending(1).await.unwrap();
        assert_eq!(pending.checkpoint, first.position);
        assert!(pending.events.is_empty());
    }
}

#[tokio::test]
async fn committed_events_reject_updates_and_deletes() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("db")).await.unwrap();
    publish(&store, fact("1")).await.unwrap();
    store
        .events
        .pool
        .interact_write("test.append_only", |conn| {
            let tx = conn.transaction()?;
            assert!(
                tx.execute("UPDATE event_log SET kind = 'changed'", [])
                    .is_err()
            );
            assert!(tx.execute("DELETE FROM event_log", []).is_err());
            Ok(())
        })
        .await
        .unwrap();
}
