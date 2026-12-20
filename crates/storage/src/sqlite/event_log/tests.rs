use baybo_store::error::EventDecodeError;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tempfile::tempdir;

use super::*;

const START: EventPosition = EventPosition(0);

fn scope() -> EventScope {
    EventScope("owner".into())
}

#[derive(Serialize, Deserialize, PartialEq, Debug)]
struct Decision {
    accepted: bool,
}

fn fact(key: &str) -> EventFact {
    EventFact {
        scope: scope(),
        producer: "fixture".into(),
        dedup_key: key.into(),
        kind: "Decided".into(),
        schema_version: 1,
        subject: EventSubject {
            kind: "request".into(),
            id: "r1".into(),
        },
        cause: None,
        occurred_at: DateTime::<Utc>::UNIX_EPOCH,
        payload: serde_json::to_value(Decision { accepted: true }).unwrap(),
    }
}

async fn publish(store: &Store, event: EventFact) -> Result<EventRef, StorageError> {
    let id = EventId::new();
    store
        .event_pool
        .interact_write("test.publish", move |conn| {
            let tx = conn.transaction()?;
            let reference = append_in_tx(&tx, id, &event)?;
            tx.commit()?;
            Ok(reference)
        })
        .await
}

// Example producer for sibling adapters. Even a failure *after* append must
// unwind the entire transaction.
async fn decide(
    store: &Store,
    request: i64,
    event: EventFact,
) -> Result<Option<EventRef>, StorageError> {
    let id = EventId::new();
    store
        .event_pool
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
        .event_pool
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
    conflict.payload = json!({"accepted": false});
    assert!(matches!(
        decide(&store, 2, conflict).await,
        Err(StorageError::Conflict(_))
    ));
    assert!(decide(&store, 3, fact("later")).await.is_err());
    let history = store.event_replay(scope());
    assert_eq!(history.head().await.unwrap(), saved.position);
    store
        .event_pool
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
async fn reject_unreadable_envelopes_and_invalid_subscriptions_before_delivery() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("db")).await.unwrap();
    let mut deep = fact("nested");
    for _ in 0..150 {
        deep.payload = serde_json::Value::Array(vec![deep.payload]);
    }
    assert!(publish(&store, deep).await.is_err());
    let mut invalid = fact("bad-version");
    invalid.schema_version = 0;
    assert!(publish(&store, invalid).await.is_err());
    assert_eq!(store.event_replay(scope()).head().await.unwrap(), START);
    publish(&store, fact("valid")).await.unwrap();
    for (consumer, version) in [("reader", 0), (" ", 1)] {
        let reader = store.event_subscription(scope(), consumer.into(), version);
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
    other.payload = json!({"accepted": false});
    let (left, right) = tokio::join!(publish(&a, fact("race")), publish(&b, other));
    assert!(matches!(
        (left, right),
        (Ok(_), Err(StorageError::Conflict(_))) | (Err(StorageError::Conflict(_)), Ok(_))
    ));
    event.producer = "another".into();
    let third = publish(&b, event).await.unwrap();
    let rows = a
        .event_replay(scope())
        .read(START, third.position, None, 10)
        .await
        .unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].reference, first);
    assert_eq!(rows[2].reference, third);
}

#[tokio::test]
async fn independent_restart_before_and_after_ack_and_read_only_replay() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let open_a = |s: &Store| s.event_subscription(scope(), "A".into(), 1);
    let open_b = |s: &Store| s.event_subscription(scope(), "B".into(), 1);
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

    let replay = store.event_replay(scope());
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
            .event_subscription(scope(), "A".into(), 2)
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
    let other = store.event_subscription(foreign.scope.clone(), "reader".into(), 1);
    let gap = publish(&store, foreign).await.unwrap().position;
    let p2 = publish(&store, fact("2")).await.unwrap().position;
    let a = store.event_subscription(scope(), "reader".into(), 1);
    let b = peer.event_subscription(scope(), "reader".into(), 1);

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
    let history = store.event_replay(scope());
    assert_eq!(history.head().await.unwrap(), START);
    let mut wrong_type = fact("other-type");
    wrong_type.subject.kind = "other".into();
    publish(&store, wrong_type).await.unwrap();
    let mut wrong_id = fact("other-id");
    wrong_id.subject.id = "other".into();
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
    let subject = Some(&event.subject);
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
    assert_eq!(
        tail,
        [LoggedEvent {
            reference: second,
            fact: event.clone()
        }]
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
async fn skipped_pages_advance_but_required_decode_failures_stop_only_their_reader() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("db")).await.unwrap();
    let mut unrelated = fact("skip");
    unrelated.kind = "Other".into();
    unrelated.schema_version = 99;
    let first = publish(&store, unrelated).await.unwrap();
    let mut future = fact("future");
    future.schema_version = 2;
    let second = publish(&store, future).await.unwrap();
    let mut malformed = fact("bad");
    malformed.payload = json!({"accepted": "wrong type"});
    let third = publish(&store, malformed).await.unwrap();

    let reader = store.event_subscription(scope(), "projection".into(), 1);
    let page = reader.pending(1).await.unwrap();
    assert_eq!(
        page.events[0]
            .decode::<Decision>("fixture", "Decided", 1)
            .unwrap(),
        None
    );
    assert!(
        reader
            .acknowledge(page.checkpoint, first.position)
            .await
            .unwrap()
    );
    let pending = reader.pending(2).await.unwrap();
    assert_eq!(
        pending.events[0].decode::<Decision>("different", "Decided", 1),
        Ok(None)
    );
    assert_eq!(
        pending.events[0].decode::<Decision>("fixture", "Decided", 1),
        Err(EventDecodeError::UnsupportedVersion {
            position: second.position,
            version: 2
        })
    );
    assert_eq!(
        pending.events[1].decode::<Decision>("fixture", "Decided", 1),
        Err(EventDecodeError::InvalidPayload {
            position: third.position
        })
    );
    assert_eq!(
        pending.events[0]
            .decode::<Decision>("fixture", "Decided", 2)
            .unwrap(),
        Some(Decision { accepted: true })
    );
    let counter = store.event_subscription(scope(), "count".into(), 1);
    let mut expected = START;
    for event in counter.pending(3).await.unwrap().events {
        assert!(
            counter
                .acknowledge(expected, event.reference.position)
                .await
                .unwrap()
        );
        expected = event.reference.position;
    }
    assert_eq!(expected, third.position);
    assert_eq!(reader.pending(2).await.unwrap(), pending);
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
            .event_pool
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
        .event_pool
        .interact("test.no_backfill", |conn| {
            Ok(conn.query_row("SELECT COUNT(*) FROM event_log", [], |row| row.get(0))?)
        })
        .await
        .unwrap();
    assert_eq!(count, 0);
    let first = publish(&store, fact("1")).await.unwrap();
    let reader = |s: &Store| s.event_subscription(scope(), "reader".into(), 1);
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
        .event_pool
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
