use std::num::NonZeroU32;

use baybo_model::{IssueRunId, SessionId, TurnId};
use tempfile::tempdir;

use super::*;
use crate::Store;
use crate::sqlite::{has_column, init_work_items};

const OLD_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS work_items (
    scope TEXT NOT NULL CHECK (length(trim(scope)) > 0),
    work_id TEXT NOT NULL,
    version INTEGER NOT NULL CHECK (version > 0),
    input_seq INTEGER NOT NULL CHECK (input_seq > 0),
    consumed_seq INTEGER NOT NULL CHECK (consumed_seq BETWEEN 0 AND input_seq),
    data TEXT NOT NULL CHECK (json_valid(data)),
    state TEXT AS (json_extract(data, '$.state.kind')) NOT NULL,
    retry_at INTEGER AS (json_extract(data, '$.state.retry_at')),
    active_id TEXT AS (json_extract(data, '$.state.active.attempt_id')),
    PRIMARY KEY (scope, work_id),
    CHECK ((state IN ('Running','Stopping')) = (active_id IS NOT NULL)),
    CHECK ((state = 'Queued') = (retry_at IS NOT NULL))
);
CREATE INDEX IF NOT EXISTS idx_work_due ON work_items(scope, state, retry_at);
CREATE UNIQUE INDEX IF NOT EXISTS idx_work_active
    ON work_items(scope, active_id) WHERE active_id IS NOT NULL;
"#;

fn old_item(conn: &Connection, state: WorkState) -> WorkRow {
    let row = WorkRow {
        scope: EventScope("instance/owner".into()),
        id: WorkId::new(),
        version: 8,
        input_seq: 5,
        consumed_seq: 2,
        spec: WorkSpec {
            goal: EventId::new(),
            required: Deliverable::PrivateDraft,
            home: SessionId::new(),
            notify: false,
            grant: Grant {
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
        state,
    };
    let data = serde_json::json!({
        "spec":row.spec,"session_id":row.session_id,"remaining":row.remaining,
        "retries":row.retries,"state":row.state,
    });
    conn.execute(
        "INSERT INTO work_items(scope,work_id,version,input_seq,consumed_seq,data) VALUES(?1,?2,8,5,2,?3)",
        params![row.scope.0,row.id.to_string(),data.to_string()],
    ).unwrap();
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
async fn upgrade_preserves_all_states_and_full_precision_across_reopens() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(OLD_SCHEMA).unwrap();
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
    .map(|state| old_item(&conn, state));
    drop(conn);
    for _ in 0..2 {
        let store = Store::open(&path).await.unwrap();
        for row in &items {
            let saved = store.work.load(&row.scope, row.id).await.unwrap().unwrap();
            assert_eq!(&saved, row);
        }
        let conn = Connection::open(&path).unwrap();
        assert!(!has_column(&conn, "work_items", "data").unwrap());
        assert!(!has_column(&conn, "work_items_legacy", "data").unwrap());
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
fn malformed_legacy_claim_rolls_back_the_whole_conversion() {
    let dir = tempdir().unwrap();
    let mut conn = Connection::open(dir.path().join("db")).unwrap();
    conn.execute_batch(OLD_SCHEMA).unwrap();
    old_item(&conn, WorkState::Cancelled);
    let active = Attempt {
        after_seq: 0,
        ..attempt()
    };
    old_item(&conn, WorkState::Running { active });
    assert!(init_work_items(&mut conn).is_err());
    assert!(has_column(&conn, "work_items", "data").unwrap());
    assert!(!has_column(&conn, "work_items_legacy", "data").unwrap());
    let (count, original): (i64, String) = conn
        .query_row("SELECT count(*),max(active_id) FROM work_items", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(count, 2);
    assert_eq!(original, active.attempt_id.to_string());
}

#[test]
fn inconsistent_state_columns_and_budgets_are_rejected() {
    let dir = tempdir().unwrap();
    let mut conn = Connection::open(dir.path().join("db")).unwrap();
    conn.execute_batch(OLD_SCHEMA).unwrap();
    old_item(&conn, WorkState::Running { active: attempt() });
    init_work_items(&mut conn).unwrap();
    for patch in [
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
