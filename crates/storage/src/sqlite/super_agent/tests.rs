use std::num::NonZeroU32;

use baybo_model::{IssueRunId, SessionId, TurnId};
use tempfile::tempdir;

use super::*;
use crate::Store;
use crate::sqlite::{has_column, init_db};

fn insert_item(conn: &mut Connection, state: WorkState) -> WorkRow {
    let row = WorkRow {
        scope: EventScope("instance/owner".into()),
        id: WorkId::new(),
        version: 8,
        input_seq: 5,
        consumed_seq: 2,
        spec: WorkSpec {
            goal: EventId::new(),
            required: Deliverable::PrivateDraft,
            super_agent_session_id: SessionId::new(),
            notify: false,
            grant: Grant {
                agent: baybo_store::work::AgentGrant {
                    owner: "owner".into(),
                    profile: baybo_model::AgentProfileId::builtin(),
                    channel: baybo_model::ChannelType::tui(),
                    workspace: "/workspace".into(),
                    basis: "profile-policy-v1".into(),
                    access: Default::default(),
                },
                revision: u64::MAX,
                expires_at: DateTime::from_timestamp(1_900_000_000, 123_456_789).unwrap(),
                project_run: Some(IssueRunId::from("watched")),
                private_draft: true,
            },
            attempt_limit: 9,
            calls_per_attempt: NonZeroU32::new(4).unwrap(),
            retry_limit: 3,
        },
        session_id: SessionId::new(),
        remaining: 6,
        retries: 2,
        effect_turn: None,
        denial: None,
        state,
    };
    let tx = conn.transaction().unwrap();
    assert_eq!(columns::insert(&tx, &row).unwrap(), 1);
    tx.commit().unwrap();
    row
}

fn attempt() -> Attempt {
    Attempt {
        attempt_id: AttemptId::new(),
        turn_id: TurnId::new(),
        after_seq: 2,
        through_seq: 4,
    }
}

#[tokio::test]
async fn bad_candidate_keys_cannot_end_or_repeat_a_page() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let mut conn = Connection::open(&path).unwrap();
    init_db(&mut conn).unwrap();
    let now = Utc::now();
    let queued = WorkState::Queued { retry_at: now };
    for bad_key in ["!broken", "7zzzzzzzzzzzzzzzzzzzzzzzzz"] {
        let row = insert_item(&mut conn, queued.clone());
        conn.execute(
            "UPDATE work_items SET work_id=?1 WHERE work_id=?2",
            params![bad_key, row.id.to_string()],
        )
        .unwrap();
    }
    let first = insert_item(&mut conn, queued.clone());
    let second = insert_item(&mut conn, queued);
    let mut expected = [first.id, second.id];
    expected.sort();
    drop(conn);
    let store = Store::open(&path).await.unwrap();
    let mut after = None;
    for id in expected {
        let page = store
            .work
            .candidates(&first.scope, now, after, 1)
            .await
            .unwrap();
        assert_eq!(page, [id]);
        after = Some(id);
    }
    assert!(
        store
            .work
            .candidates(&first.scope, now, after, 1)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn work_columns_preserve_all_states_and_full_precision_across_reopens() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let mut conn = Connection::open(&path).unwrap();
    init_db(&mut conn).unwrap();
    let items = [
        WorkState::Queued {
            retry_at: DateTime::from_timestamp_micros(123_456).unwrap(),
        },
        WorkState::Running { active: attempt() },
        WorkState::Stopping { active: attempt() },
        WorkState::WaitingUser {
            question_id: AttemptId::new(),
            question: Question::Clarification,
        },
        WorkState::WaitingEvent {
            run_id: IssueRunId::from("watched"),
        },
        WorkState::Done {
            result: TurnId::new(),
        },
        WorkState::Failed {
            reason: Failure::RetryLimit,
        },
        WorkState::Cancelled,
    ]
    .map(|state| insert_item(&mut conn, state));
    drop(conn);
    for _ in 0..2 {
        let store = Store::open(&path).await.unwrap();
        for row in &items {
            let saved = store.work.load(&row.scope, row.id).await.unwrap().unwrap();
            assert_eq!(&saved, row);
        }
        let conn = Connection::open(&path).unwrap();
        assert!(!has_column(&conn, "work_items", "data").unwrap());
        let generated: i64 = conn
            .query_row(
                "SELECT count(*) FROM pragma_table_xinfo('work_items') WHERE hidden != 0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(generated, 0);
        let key: String = conn
            .query_row(
                "SELECT name FROM pragma_index_info('idx_work_active') WHERE seqno=1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(key, "attempt_id");
        let count: i64 = conn
            .query_row("SELECT count(*) FROM event_log", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }
}

#[test]
fn empty_pre_dispatch_table_accepts_new_work_without_grant_defaults() {
    let mut conn = Connection::open_in_memory().unwrap();
    init_db(&mut conn).unwrap();
    for column in [
        "grant_owner",
        "grant_profile",
        "grant_channel",
        "grant_workspace",
        "grant_basis",
        "grant_access",
        "effect_turn",
    ] {
        conn.execute(&format!("ALTER TABLE work_items DROP COLUMN {column}"), [])
            .unwrap();
    }
    init_db(&mut conn).unwrap();
    init_db(&mut conn).unwrap();
    insert_item(&mut conn, WorkState::Running { active: attempt() });
    assert!(!has_column(&conn, "work_agent_scopes", "work_id").unwrap());
    assert!(
        conn.execute("UPDATE work_items SET grant_owner = NULL", [])
            .is_err()
    );
}

#[test]
fn existing_work_without_an_owner_is_preserved_without_granting_access() {
    let mut conn = Connection::open_in_memory().unwrap();
    init_db(&mut conn).unwrap();
    let row = insert_item(&mut conn, WorkState::Running { active: attempt() });
    conn.execute("ALTER TABLE work_items DROP COLUMN grant_owner", [])
        .unwrap();
    assert!(init_db(&mut conn).is_err());
    assert!(!has_column(&conn, "work_items", "grant_owner").unwrap());
    let id: String = conn
        .query_row("SELECT work_id FROM work_items", [], |r| r.get(0))
        .unwrap();
    assert_eq!(id, row.id.to_string());
}

#[test]
fn inconsistent_state_columns_and_budgets_are_rejected() {
    let mut conn = Connection::open_in_memory().unwrap();
    init_db(&mut conn).unwrap();
    insert_item(&mut conn, WorkState::Running { active: attempt() });
    for patch in [
        "grant_access='Unknown'",
        "state='Done'",
        "turn_id=NULL",
        "attempt_id=NULL",
        "through_seq=consumed_seq",
        "through_seq=input_seq+1",
        "retry_at=0",
        "result_turn_id=turn_id",
        "question_id=attempt_id",
        "wait_run_id='another'",
        "failure_reason='Budget'",
        "remaining=-1",
        "retries=retry_limit+1",
        "calls_per_attempt=0",
    ] {
        let error = conn
            .execute(&format!("UPDATE work_items SET {patch}"), [])
            .unwrap_err();
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::ConstraintViolation),
            "{patch}"
        );
    }
}
