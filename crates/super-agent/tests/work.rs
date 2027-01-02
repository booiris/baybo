use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;

use baybo_model::event_log::{EventFact, EventPosition, EventScope};
use baybo_model::{
    AttemptId, EventId, IssueEventId, IssueId, IssueRunId, ProjectId, SessionId, TurnId, WorkId,
};
use baybo_storage::Store;
use baybo_store::event_log::{Event, LoggedEvent};
use baybo_store::project::{IssueRunOutcome, IssueRunSettled};
use baybo_store::work::{
    AttemptClaimed, AttemptEnded, Commit, NotificationRequested, WorkChange, WorkCompleted,
    WorkExecutionDenied, WorkInputAssigned, WorkStateChanged, work_subject,
};
use baybo_super_agent::*;
use baybo_turn::TurnIdle;
use chrono::{DateTime, Duration, Utc};
use rusqlite::Connection;
use tempfile::tempdir;

const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;
const OWNER: &str = "owner";

fn scope() -> EventScope {
    EventScope("instance/owner".into())
}

fn grant() -> Grant {
    Grant {
        agent: baybo_store::work::AgentGrant {
            owner: OWNER.into(),
            profile: baybo_model::AgentProfileId::builtin(),
            channel: baybo_model::ChannelType::tui(),
            workspace: "/workspace".into(),
            basis: "profile-policy-v1".into(),
            access: Default::default(),
        },
        revision: 1,
        expires_at: NOW + Duration::days(1),
        project_run: Some(IssueRunId::from("watched")),
        private_draft: false,
    }
}

fn spec(goal: EventId) -> WorkSpec {
    WorkSpec {
        goal,
        required: Deliverable::Summary,
        grant: grant(),
        super_agent_session_id: SessionId::from("owner-session"),
        notify: true,
        attempt_limit: 5,
        calls_per_attempt: NonZeroU32::new(3).unwrap(),
        retry_limit: 2,
    }
}

struct Fixture {
    store: Store,
    manager: SuperAgentManager,
}

impl Fixture {
    async fn open(path: &Path) -> Self {
        let store = Store::open(path).await.unwrap();
        let manager = SuperAgentManager::new(store.work.clone(), scope(), NonZeroU32::MIN);
        Self { store, manager }
    }

    async fn source(&self, run: &str) -> EventId {
        self.store
            .events
            .publish_for_test(EventFact {
                scope: scope(),
                dedup_key: run.into(),
                cause: None,
                occurred_at: NOW,
                event: IssueRunSettled {
                    project_id: ProjectId::parse("demo").unwrap(),
                    issue_id: IssueId::from("item"),
                    run_id: IssueRunId::from(run),
                    timeline_id: IssueEventId::from(run.to_string()),
                    outcome: IssueRunOutcome::Failed,
                },
            })
            .await
            .unwrap()
            .id
    }

    async fn create(&self, source: &str) -> WorkId {
        let id = WorkId::new();
        self.manager
            .create(id, spec(self.source(source).await), NOW)
            .await
            .unwrap();
        id
    }

    async fn claim(&self, id: WorkId) -> ExecutionRequest {
        self.manager
            .claim(id, &grant(), NOW)
            .await
            .unwrap()
            .unwrap()
    }

    async fn history(&self, id: WorkId) -> Vec<LoggedEvent> {
        let replay = self.store.events.replay(scope());
        replay
            .read(
                EventPosition::default(),
                replay.head().await.unwrap(),
                Some(&work_subject(&id)),
                128,
            )
            .await
            .unwrap()
    }
}

fn report(req: &ExecutionRequest, outcome: Outcome) -> Execution {
    Execution::structured(
        serde_json::to_value(WorkerReport {
            version: REPORT_VERSION,
            work_id: req.work_id,
            session_id: req.session_id.clone(),
            attempt: req.attempt,
            grant_revision: req.grant.revision,
            outcome,
        })
        .unwrap(),
    )
}

fn ready(req: &ExecutionRequest) -> Execution {
    report(
        req,
        Outcome::Ready {
            result: req.attempt.turn_id,
            deliverable: req.required,
        },
    )
}

fn facts<E: Event>(history: &[LoggedEvent]) -> Vec<E> {
    history.iter().filter_map(|e| e.decode().unwrap()).collect()
}

#[tokio::test]
async fn last_attempt_retains_effect_verification_and_cannot_spend_an_answer() {
    for outcome in [
        Execution::UncertainEffects,
        Execution::RetrySafe,
        Execution::InvalidReport,
    ] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("db");
        let db = Fixture::open(&path).await;
        let id = WorkId::new();
        let mut task = spec(db.source("goal").await);
        task.attempt_limit = 1;
        db.manager.create(id, task, NOW).await.unwrap();
        db.manager
            .assign(id, db.source("extra").await, NOW)
            .await
            .unwrap();
        let req = db.claim(id).await;
        if outcome != Execution::UncertainEffects {
            db.manager.begin_effect(&req).await.unwrap();
        }
        assert!(matches!(
            db.manager.assign(id, db.source("late").await, NOW).await,
            Err(SuperAgentError::BudgetExhausted)
        ));
        let question_id = req.attempt.attempt_id;
        assert_eq!(
            db.manager
                .settle(id, req.attempt, outcome, &grant(), NOW)
                .await
                .unwrap(),
            Settlement::Applied(Decision::WaitingUser)
        );
        drop(db);

        let db = Fixture::open(&path).await;
        let state = db.manager.snapshot(id).await.unwrap();
        assert_eq!(
            (state.remaining, state.input_seq, state.consumed_seq),
            (0, 2, 0)
        );
        assert_eq!(
            state.state,
            WorkState::WaitingUser {
                question_id,
                question: Question::VerifyEffects
            }
        );
        assert!(matches!(
            db.manager
                .answer(id, question_id, db.source("answer").await, NOW)
                .await,
            Err(SuperAgentError::BudgetExhausted)
        ));
        assert_eq!(db.manager.snapshot(id).await.unwrap(), state);
        assert!(db.manager.candidates(NOW, None).await.unwrap().is_empty());
        assert!(db.manager.claim(id, &grant(), NOW).await.unwrap().is_none());
        let history = db.history(id).await;
        assert_eq!(facts::<AttemptClaimed>(&history).len(), 1);
        assert_eq!(facts::<NotificationRequested>(&history).len(), 1);
        assert_eq!(
            facts::<WorkStateChanged>(&history)[0].decision,
            Decision::WaitingUser
        );
    }
}

#[tokio::test]
async fn expired_execution_preserves_uncertainty_and_releases_capacity_across_restart() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Fixture::open(&path).await;
    let id = db.create("goal").await;
    let request = db.claim(id).await;
    db.manager.begin_effect(&request).await.unwrap();
    let expiry = request.grant.expires_at;
    assert_eq!(
        db.manager
            .settle(id, request.attempt, Execution::RetrySafe, &grant(), expiry)
            .await
            .unwrap(),
        Settlement::Applied(Decision::Failed(Failure::Permission))
    );
    drop(db);
    let db = Fixture::open(&path).await;
    let snapshot = db.manager.owner_snapshot(id, OWNER).await.unwrap();
    assert_eq!(
        snapshot.denial,
        Some(ExecutionDenial {
            reason: GrantDenial::Expired,
            verify_effects: Some(request.attempt.attempt_id)
        })
    );
    assert_eq!(snapshot.consumed_seq, 0);
    assert!(db.manager.owner_snapshot(id, "someone else").await.is_err());
    assert_eq!(
        db.manager
            .settle(id, request.attempt, ready(&request), &grant(), NOW)
            .await
            .unwrap(),
        Settlement::Duplicate(Decision::Failed(Failure::Permission))
    );
    let history = db.history(id).await;
    assert_eq!(facts::<WorkExecutionDenied>(&history).len(), 1);
    assert_eq!(facts::<NotificationRequested>(&history).len(), 1);
    assert!(facts::<WorkCompleted>(&history).is_empty());
    let other = db.create("other").await;
    db.claim(other).await;
}

#[tokio::test]
async fn later_source_first_follow_up_survives_restart_and_supersedes_result() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Fixture::open(&path).await;
    let early = db.source("10").await;
    let late = db.source("11").await;
    let id = db.create("11").await;
    db.manager.create(id, spec(late), NOW).await.unwrap();
    let first = db.claim(id).await;
    assert_eq!(first.call_limit.get(), 3);
    assert_eq!(first.inputs[0].source_event_id, late);
    assert_eq!(db.manager.assign(id, early, NOW).await.unwrap(), 2);
    assert_eq!(db.manager.assign(id, early, NOW).await.unwrap(), 2);
    drop(db);

    let db = Fixture::open(&path).await;
    let m = &db.manager;
    assert_eq!(
        m.redeliver(id, first.attempt, &grant(), NOW).await.unwrap(),
        first
    );
    assert_eq!(
        m.settle(id, first.attempt, ready(&first), &grant(), NOW)
            .await
            .unwrap(),
        Settlement::Applied(Decision::Queued)
    );
    let snapshot = m.snapshot(id).await.unwrap();
    assert_eq!((snapshot.input_seq, snapshot.consumed_seq), (2, 1));
    let history = db.history(id).await;
    assert!(facts::<NotificationRequested>(&history).is_empty());
    assert!(facts::<WorkCompleted>(&history).is_empty());
    let second = db.claim(id).await;
    assert_eq!(second.session_id, first.session_id);
    assert_eq!(second.inputs.len(), 1);
    assert_eq!(second.inputs[0].source_event_id, early);
    assert_eq!(second.attempt.after_seq, 1);
    assert_eq!(
        m.settle(id, second.attempt, ready(&second), &grant(), NOW)
            .await
            .unwrap(),
        Settlement::Applied(Decision::Completed)
    );
    let final_state = m.snapshot(id).await.unwrap();
    assert_eq!(
        final_state.state,
        WorkState::Done {
            result: second.attempt.turn_id
        }
    );
    assert_eq!(final_state.consumed_seq, 2);
    assert!(m.assign(id, db.source("12").await, NOW).await.is_err());
    m.stop(id, OWNER, NOW).await.unwrap();
    assert_eq!(m.snapshot(id).await.unwrap(), final_state);
    let history = db.history(id).await;
    assert_eq!(facts::<WorkInputAssigned>(&history).len(), 2);
    assert_eq!(facts::<AttemptEnded>(&history).len(), 2);
    assert_eq!(
        facts::<NotificationRequested>(&history)[0].result_version,
        final_state.version
    );
    assert_eq!(
        history.last().unwrap().cause,
        Some(history[history.len() - 2].reference.id)
    );
}

#[tokio::test]
async fn two_pools_one_claim_and_one_settlement() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let a = Fixture::open(&path).await;
    let b = Fixture::open(&path).await;
    let id = a.create("1").await;
    let policy = grant();
    let (x, y) = tokio::join!(
        a.manager.claim(id, &policy, NOW),
        b.manager.claim(id, &policy, NOW)
    );
    let (x, y) = (x.unwrap(), y.unwrap());
    assert_ne!(x.is_some(), y.is_some());
    let req = x.or(y).unwrap();
    let (x, y) = tokio::join!(
        a.manager.settle(id, req.attempt, ready(&req), &policy, NOW),
        b.manager.settle(id, req.attempt, ready(&req), &policy, NOW)
    );
    let outcomes = [x.unwrap(), y.unwrap()];
    assert!(outcomes.contains(&Settlement::Applied(Decision::Completed)));
    assert!(outcomes.contains(&Settlement::Duplicate(Decision::Completed)));
    let history = a.history(id).await;
    assert_eq!(facts::<AttemptClaimed>(&history).len(), 1);
    assert_eq!(facts::<AttemptEnded>(&history).len(), 1);
    assert_eq!(facts::<WorkCompleted>(&history).len(), 1);
    assert_eq!(facts::<NotificationRequested>(&history).len(), 1);
    assert_eq!(a.manager.snapshot(id).await.unwrap().remaining, 4);
}

#[tokio::test]
async fn first_effect_invalidates_an_in_flight_retry_decision() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Fixture::open(&path).await;
    let executor = Fixture::open(&path).await;
    let id = WorkId::new();
    let mut work = spec(db.source("goal").await);
    work.grant.agent.workspace = dir.path().to_owned();
    let policy = work.grant.clone();
    db.manager.create(id, work, NOW).await.unwrap();
    let request = db.manager.claim(id, &policy, NOW).await.unwrap().unwrap();
    let attempt = request.attempt;
    // Pause a retry between reading the Running row and its conditional write.
    let mut stale = db.store.work.load(&scope(), id).await.unwrap().unwrap();
    stale.version += 1;
    stale.retries += 1;
    stale.state = WorkState::Queued {
        retry_at: NOW + Duration::seconds(1),
    };
    let end = WorkChange::End {
        attempt,
        decision: Decision::Queued,
        notify: false,
    };
    executor.manager.begin_effect(&request).await.unwrap();
    let before = db.history(id).await;
    assert_eq!(
        db.store.work.commit(stale, end, NOW).await.unwrap(),
        Commit::Stale
    );
    assert_eq!(db.history(id).await.len(), before.len());
    assert_eq!(
        db.manager
            .settle(id, attempt, Execution::RetrySafe, &policy, NOW)
            .await
            .unwrap(),
        Settlement::Applied(Decision::WaitingUser)
    );
    assert_eq!(
        db.manager.snapshot(id).await.unwrap().state,
        WorkState::WaitingUser {
            question_id: attempt.attempt_id,
            question: Question::VerifyEffects
        }
    );
    assert!(matches!(
        executor.manager.begin_effect(&request).await,
        Err(SuperAgentError::StaleAttempt)
    ));

    db.manager
        .answer(id, attempt.attempt_id, db.source("verified").await, NOW)
        .await
        .unwrap();
    let next = db.manager.claim(id, &policy, NOW).await.unwrap().unwrap();
    assert_eq!(
        db.manager
            .settle(id, next.attempt, Execution::RetrySafe, &policy, NOW)
            .await
            .unwrap(),
        Settlement::Applied(Decision::Queued),
        "the previous Turn's effect does not apply to a new attempt"
    );
}

#[tokio::test]
async fn retry_keeps_input_changes_both_ids_and_fences_old_reports() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Fixture::open(&path).await;
    let id = db.create("1").await;
    let other = db.create("2").await;
    let req = db.claim(id).await;
    let m = &db.manager;
    m.settle(id, req.attempt, Execution::RetrySafe, &grant(), NOW)
        .await
        .unwrap();
    assert!(m.claim(id, &grant(), NOW).await.unwrap().is_none());
    let later = NOW + Duration::seconds(1);
    let retry = m.claim(id, &grant(), later).await.unwrap().unwrap();
    assert_ne!(retry.attempt.attempt_id, req.attempt.attempt_id);
    assert_ne!(retry.attempt.turn_id, req.attempt.turn_id);
    assert_eq!(retry.inputs, req.inputs);
    let before = m.snapshot(id).await.unwrap();
    drop(db);
    let db = Fixture::open(&path).await;
    let m = &db.manager;
    assert_eq!(
        m.settle(id, req.attempt, ready(&req), &grant(), later)
            .await
            .unwrap(),
        Settlement::Duplicate(Decision::Queued)
    );
    assert!(matches!(
        m.settle(id, retry.attempt, ready(&req), &grant(), later)
            .await,
        Err(SuperAgentError::StaleAttempt)
    ));
    let mut invalid = retry.attempt;
    invalid.turn_id = req.attempt.turn_id;
    assert!(matches!(
        m.settle(id, invalid, ready(&req), &grant(), later).await,
        Err(SuperAgentError::StaleAttempt)
    ));
    assert_eq!(m.snapshot(id).await.unwrap(), before);
    assert!(m.claim(other, &grant(), later).await.unwrap().is_none());
    assert_eq!(
        m.settle(
            id,
            retry.attempt,
            Execution::UncertainEffects,
            &grant(),
            later
        )
        .await
        .unwrap(),
        Settlement::Applied(Decision::WaitingUser)
    );
    assert!(m.claim(other, &grant(), later).await.unwrap().is_some());
}

#[tokio::test]
async fn stop_wins_and_retains_capacity_until_exact_exit() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Fixture::open(&path).await;
    let id = db.create("1").await;
    let other = db.create("2").await;
    let queued = db.manager.snapshot(other).await.unwrap();
    assert!(matches!(
        db.manager.stop(other, "another owner", NOW).await,
        Err(SuperAgentError::Denied)
    ));
    assert_eq!(db.manager.snapshot(other).await.unwrap(), queued);
    let req = db.claim(id).await;
    assert_eq!(
        db.manager.stop(id, OWNER, NOW).await.unwrap(),
        Some(req.clone())
    );
    drop(db);
    let db = Fixture::open(&path).await;
    let m = &db.manager;
    assert_eq!(m.stop(id, OWNER, NOW).await.unwrap(), Some(req.clone()));
    assert!(m.redeliver(id, req.attempt, &grant(), NOW).await.is_err());
    assert_eq!(
        m.settle(id, req.attempt, ready(&req), &grant(), NOW)
            .await
            .unwrap(),
        Settlement::Suppressed
    );
    for idle in [TurnIdle::TimedOut, TurnIdle::Unconfirmed] {
        m.confirm_exit(id, req.attempt, idle, NOW).await.unwrap();
        assert!(m.claim(other, &grant(), NOW).await.unwrap().is_none());
        assert_eq!(
            m.snapshot(id).await.unwrap().state,
            WorkState::Stopping {
                active: req.attempt
            }
        );
    }
    m.confirm_exit(id, req.attempt, TurnIdle::Exited, NOW)
        .await
        .unwrap();
    assert_eq!(m.snapshot(id).await.unwrap().state, WorkState::Cancelled);
    assert_eq!(
        m.settle(id, req.attempt, ready(&req), &grant(), NOW)
            .await
            .unwrap(),
        Settlement::Duplicate(Decision::Suppressed)
    );
    assert!(m.claim(other, &grant(), NOW).await.unwrap().is_some());
    let history = db.history(id).await;
    assert!(facts::<NotificationRequested>(&history).is_empty());
    assert_eq!(facts::<AttemptEnded>(&history).len(), 1);
}

#[tokio::test]
async fn only_current_answer_and_matching_run_wake_waiters() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    let m = &db.manager;
    let id = db.create("1").await;
    let mut stale = AttemptId::new();
    for name in ["first", "second"] {
        let req = db.claim(id).await;
        assert!(req.verification.is_none());
        let ask = report(
            &req,
            Outcome::NeedInput {
                question: Question::Material,
            },
        );
        m.settle(id, req.attempt, ask, &grant(), NOW).await.unwrap();
        let source = db.source(name).await;
        let waiting = m.snapshot(id).await.unwrap();
        assert!(m.answer(id, stale, source, NOW).await.is_err());
        assert!(m.assign(id, source, NOW).await.is_err());
        assert_eq!(m.snapshot(id).await.unwrap(), waiting);
        stale = req.attempt.attempt_id;
        m.answer(id, stale, source, NOW).await.unwrap();
    }
    let req = db.claim(id).await;
    assert_eq!(req.grant, grant());
    let wait = report(
        &req,
        Outcome::Wait {
            run_id: IssueRunId::from("watched"),
        },
    );
    assert_eq!(
        m.settle(id, req.attempt, wait, &grant(), NOW)
            .await
            .unwrap(),
        Settlement::Applied(Decision::WaitingEvent)
    );
    assert!(m.assign(id, db.source("wrong").await, NOW).await.is_err());
    assert!(m.claim(id, &grant(), NOW).await.unwrap().is_none());
    let source = db.source("watched").await;
    m.assign(id, source, NOW).await.unwrap();
    assert_eq!(db.claim(id).await.inputs[0].source_event_id, source);
}

#[tokio::test]
async fn expired_execution_authority_does_not_cancel_waiting_intent() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Fixture::open(&path).await;
    let id = db.create("goal").await;
    let req = db.claim(id).await;
    let run_id = IssueRunId::from("watched");
    let wait = report(
        &req,
        Outcome::Wait {
            run_id: run_id.clone(),
        },
    );
    db.manager
        .settle(id, req.attempt, wait, &grant(), NOW)
        .await
        .unwrap();
    drop(db);

    let db = Fixture::open(&path).await;
    let m = &db.manager;
    let unavailable: CurrentGrant = Arc::new(|_| Err(GrantError::Unavailable));
    assert!(matches!(
        m.authorized_snapshot(id, OWNER, &unavailable).await,
        Err(SuperAgentError::Grant(GrantError::Denied(
            GrantDenial::Expired
        )))
    ));
    assert!(m.candidates(Utc::now(), None).await.unwrap().is_empty());
    assert_eq!(
        m.owner_snapshot(id, OWNER).await.unwrap().state,
        WorkState::WaitingEvent { run_id }
    );
    m.stop(id, OWNER, Utc::now()).await.unwrap();
    assert_eq!(
        m.owner_snapshot(id, OWNER).await.unwrap().state,
        WorkState::Cancelled
    );
}

#[tokio::test]
async fn queued_denial_and_notification_commit_together_without_claiming() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Fixture::open(&path).await;
    let id = db.create("goal").await;
    let m = &db.manager;
    let before = m.snapshot(id).await.unwrap();
    let initial = db.history(id).await;
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        r#"CREATE TRIGGER reject BEFORE INSERT ON event_log
        WHEN NEW.kind='WorkExecutionDenied' BEGIN SELECT RAISE(ABORT,'injected'); END;"#,
    )
    .unwrap();
    let unavailable: CurrentGrant = Arc::new(|_| Err(GrantError::Unavailable));
    assert!(
        m.reconcile_queued(id, OWNER, &unavailable, false)
            .await
            .is_err()
    );
    assert_eq!(m.snapshot(id).await.unwrap(), before);
    assert_eq!(db.history(id).await, initial);
    conn.execute_batch("DROP TRIGGER reject").unwrap();
    for _ in 0..2 {
        assert!(
            m.reconcile_queued(id, OWNER, &unavailable, false)
                .await
                .unwrap()
                .is_none()
        );
    }
    let after = m.snapshot(id).await.unwrap();
    assert_eq!(after.denial.unwrap().reason, GrantDenial::Expired);
    assert_eq!(after.remaining, before.remaining);
    let history = db.history(id).await;
    assert!(facts::<AttemptClaimed>(&history).is_empty());
    assert_eq!(facts::<WorkExecutionDenied>(&history).len(), 1);
    assert_eq!(facts::<NotificationRequested>(&history).len(), 1);
}

#[tokio::test]
async fn failed_notification_rolls_back_conclusion_watermark_and_release() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Fixture::open(&path).await;
    let m = &db.manager;
    let id = db.create("1").await;
    let other = db.create("2").await;
    let req = db.claim(id).await;
    let before = m.snapshot(id).await.unwrap();
    let history = db.history(id).await;
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        r#"CREATE TRIGGER reject BEFORE INSERT ON event_log
        WHEN NEW.kind='NotificationRequested' BEGIN SELECT RAISE(ABORT,'injected'); END;"#,
    )
    .unwrap();
    assert!(
        m.settle(id, req.attempt, ready(&req), &grant(), NOW)
            .await
            .is_err()
    );
    assert_eq!(m.snapshot(id).await.unwrap(), before);
    assert_eq!(db.history(id).await, history);
    assert!(m.claim(other, &grant(), NOW).await.unwrap().is_none());
    conn.execute_batch("DROP TRIGGER reject").unwrap();
    m.settle(id, req.attempt, ready(&req), &grant(), NOW)
        .await
        .unwrap();
    assert!(m.claim(other, &grant(), NOW).await.unwrap().is_some());
}

#[tokio::test]
async fn scope_permissions_and_report_ownership_are_checked() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    let m = &db.manager;
    let other = SuperAgentManager::new(
        db.store.work.clone(),
        EventScope("another".into()),
        NonZeroU32::MIN,
    );
    let id = db.create("1").await;
    assert!(other.snapshot(id).await.is_err());
    assert!(
        other
            .create(id, spec(db.source("1").await), NOW)
            .await
            .is_err()
    );
    let revoked = Grant {
        revision: 2,
        ..grant()
    };
    assert!(m.claim(id, &revoked, NOW).await.is_err());
    assert!(m.claim(id, &grant(), grant().expires_at).await.is_err());
    let req = db.claim(id).await;
    assert!(m.redeliver(id, req.attempt, &revoked, NOW).await.is_err());
    let invalid = report(
        &req,
        Outcome::Ready {
            result: TurnId::new(),
            deliverable: req.required,
        },
    );
    assert_eq!(
        m.settle(id, req.attempt, invalid, &grant(), NOW)
            .await
            .unwrap(),
        Settlement::Applied(Decision::Failed(Failure::InvalidReport))
    );
    assert!(matches!(
        m.snapshot(id).await.unwrap().state,
        WorkState::Failed { .. }
    ));
    assert!(facts::<WorkCompleted>(&db.history(id).await).is_empty());
}

#[tokio::test]
async fn stop_and_completion_commit_in_exactly_one_order() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let a = Fixture::open(&path).await;
    let b = Fixture::open(&path).await;
    let id = a.create("1").await;
    let req = a.claim(id).await;
    let policy = grant();
    let (stop, settled) = tokio::join!(
        a.manager.stop(id, OWNER, NOW),
        b.manager.settle(id, req.attempt, ready(&req), &policy, NOW)
    );
    let expected = match stop.unwrap() {
        Some(target) => {
            assert_eq!(target, req);
            assert_eq!(settled.unwrap(), Settlement::Suppressed);
            a.manager
                .confirm_exit(id, target.attempt, TurnIdle::Exited, NOW)
                .await
                .unwrap();
            WorkState::Cancelled
        }
        None => {
            assert_eq!(settled.unwrap(), Settlement::Applied(Decision::Completed));
            WorkState::Done {
                result: req.attempt.turn_id,
            }
        }
    };
    assert_eq!(a.manager.snapshot(id).await.unwrap().state, expected);
    let history = a.history(id).await;
    assert_eq!(facts::<AttemptEnded>(&history).len(), 1);
    assert_eq!(
        facts::<NotificationRequested>(&history).len(),
        usize::from(matches!(expected, WorkState::Done { .. }))
    );
}

#[tokio::test]
async fn upgrade_preserves_existing_log_and_reopens_with_active_and_due_work() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let old = Fixture::open(&path).await;
    let goal = old.source("1").await;
    drop(old);
    Connection::open(&path)
        .unwrap()
        .execute_batch("DROP TABLE work_items")
        .unwrap();
    let db = Fixture::open(&path).await;
    let id = WorkId::new();
    db.manager.create(id, spec(goal), NOW).await.unwrap();
    let req = db.claim(id).await;
    let due = db.create("2").await;
    let stopped = db.create("3").await;
    db.manager.stop(stopped, OWNER, NOW).await.unwrap();
    drop(db);
    let db = Fixture::open(&path).await;
    let mut expected = [id, due];
    expected.sort();
    assert_eq!(db.manager.candidates(NOW, None).await.unwrap(), expected);
    assert_eq!(
        db.manager.candidates(NOW, Some(expected[0])).await.unwrap(),
        &expected[1..]
    );
    assert_eq!(
        db.manager
            .redeliver(id, req.attempt, &grant(), NOW)
            .await
            .unwrap(),
        req
    );
    assert_eq!(
        db.manager.snapshot(stopped).await.unwrap().state,
        WorkState::Cancelled
    );
}

#[tokio::test]
async fn assignments_must_fit_the_remaining_batches() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    let m = &db.manager;
    let id = WorkId::new();
    let mut work = spec(db.source("goal").await);
    work.attempt_limit = 2;
    m.create(id, work, NOW).await.unwrap();
    let first = db.claim(id).await;
    for i in 1..=64 {
        m.assign(id, db.source(&i.to_string()).await, NOW)
            .await
            .unwrap();
    }
    let extra = db.source("outside budget").await;
    assert!(matches!(
        m.assign(id, extra, NOW).await,
        Err(SuperAgentError::BudgetExhausted)
    ));
    assert_eq!(
        m.settle(id, first.attempt, ready(&first), &grant(), NOW)
            .await
            .unwrap(),
        Settlement::Applied(Decision::Queued)
    );
    assert!(matches!(
        m.assign(id, extra, NOW).await,
        Err(SuperAgentError::BudgetExhausted)
    ));
    let last = db.claim(id).await;
    assert_eq!(last.inputs.len(), 64);
    assert_eq!(
        m.assign(id, last.inputs[0].source_event_id, NOW)
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        m.settle(id, last.attempt, ready(&last), &grant(), NOW)
            .await
            .unwrap(),
        Settlement::Applied(Decision::Completed)
    );
}

#[tokio::test]
async fn bounded_claims_drain_backlog_without_publishing_intermediate_results() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    let id = WorkId::new();
    let mut silent = spec(db.source("0").await);
    silent.notify = false;
    let m = &db.manager;
    m.create(id, silent, NOW).await.unwrap();
    for i in 1..=64 {
        m.assign(id, db.source(&i.to_string()).await, NOW)
            .await
            .unwrap();
    }
    let req = db.claim(id).await;
    assert_eq!(req.inputs.len(), 64);
    assert_eq!(
        m.settle(id, req.attempt, ready(&req), &grant(), NOW)
            .await
            .unwrap(),
        Settlement::Applied(Decision::Queued)
    );
    let next = db.claim(id).await;
    assert_eq!(next.inputs.len(), 1);
    assert_eq!(next.inputs[0].input_seq, 65);
    m.settle(id, next.attempt, ready(&next), &grant(), NOW)
        .await
        .unwrap();
    let history = db.history(id).await;
    assert_eq!(facts::<WorkCompleted>(&history).len(), 1);
    assert!(facts::<NotificationRequested>(&history).is_empty());
}

#[tokio::test]
async fn failed_assignment_and_claim_preserve_the_previous_version_and_capacity() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Fixture::open(&path).await;
    let m = &db.manager;
    let id = db.create("1").await;
    let before = m.snapshot(id).await.unwrap();
    let source = db.source("2").await;
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        r#"CREATE TRIGGER reject BEFORE INSERT ON event_log
        WHEN NEW.producer='work' BEGIN SELECT RAISE(ABORT,'injected'); END;"#,
    )
    .unwrap();
    assert!(m.assign(id, source, NOW).await.is_err());
    assert!(m.claim(id, &grant(), NOW).await.is_err());
    assert!(m.stop(id, OWNER, NOW).await.is_err());
    assert_eq!(m.snapshot(id).await.unwrap(), before);
    conn.execute_batch("DROP TRIGGER reject").unwrap();
    let (x, y) = tokio::join!(m.assign(id, source, NOW), m.assign(id, source, NOW));
    assert_eq!((x.unwrap(), y.unwrap()), (2, 2));
    assert_eq!(db.claim(id).await.inputs.len(), 2);
}

#[tokio::test]
async fn additions_only_update_input_position_and_version() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Fixture::open(&path).await;
    let id = db.create("goal").await;
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TRIGGER immutable_work_fields BEFORE UPDATE OF
            goal_event_id, required, session_id, super_agent_session_id, notify,
            grant_revision, grant_expires_at, grant_expires_subus_ns, grant_project_run,
            grant_private_draft, attempt_limit, calls_per_attempt, retry_limit
        ON work_items BEGIN SELECT RAISE(ABORT, 'rewrote commitment'); END;
        CREATE TRIGGER assignment_fields BEFORE UPDATE OF
            consumed_seq, remaining, retries, state, retry_at, attempt_id, turn_id, through_seq,
            question_id, question, wait_run_id, result_turn_id, failure_reason
        ON work_items WHEN NEW.input_seq != OLD.input_seq
        BEGIN SELECT RAISE(ABORT, 'rewrote execution'); END;
    "#,
    )
    .unwrap();
    let manager = &db.manager;
    manager
        .assign(id, db.source("queued").await, NOW)
        .await
        .unwrap();
    let first = db.claim(id).await;
    manager
        .assign(id, db.source("running").await, NOW)
        .await
        .unwrap();
    assert_eq!(
        manager
            .redeliver(id, first.attempt, &grant(), NOW)
            .await
            .unwrap(),
        first
    );
    manager
        .settle(id, first.attempt, ready(&first), &grant(), NOW)
        .await
        .unwrap();
    let next = db.claim(id).await;
    assert_eq!(next.attempt.after_seq, 2);
    assert_eq!(next.attempt.through_seq, 3);
    manager.stop(id, OWNER, NOW).await.unwrap();
    manager
        .confirm_exit(id, next.attempt, TurnIdle::Exited, NOW)
        .await
        .unwrap();
    assert_eq!(
        manager.snapshot(id).await.unwrap().state,
        WorkState::Cancelled
    );
}

#[tokio::test]
async fn acceptance_verification_answer_reaches_first_resumed_request() {
    for (initial, added) in [(63, 0), (64, 0), (129, 2)] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("db");
        let db = Fixture::open(&path).await;
        let id = db.create("goal").await;
        let mut sources = vec![db.source("goal").await];
        for index in 2..=initial {
            let source = db.source(&format!("material-{index}")).await;
            assert_eq!(db.manager.assign(id, source, NOW).await.unwrap(), index);
            sources.push(source);
        }
        let original = db.claim(id).await;
        assert_eq!(original.inputs.len(), initial.min(64) as usize);
        assert!(original.verification.is_none());
        for index in 1..=added {
            let source = db.source(&format!("during-{index}")).await;
            db.manager.assign(id, source, NOW).await.unwrap();
            sources.push(source);
        }
        let result = db
            .manager
            .settle(
                id,
                original.attempt,
                Execution::UncertainEffects,
                &grant(),
                NOW,
            )
            .await
            .unwrap();
        assert_eq!(result, Settlement::Applied(Decision::WaitingUser));
        let question_id = original.attempt.attempt_id;
        let answer = db.source("verification").await;
        assert!(db.manager.claim(id, &grant(), NOW).await.unwrap().is_none());
        assert!(
            db.manager
                .answer(id, AttemptId::new(), answer, NOW)
                .await
                .is_err()
        );
        assert!(db.manager.assign(id, answer, NOW).await.is_err());
        for _ in 0..2 {
            assert_eq!(
                db.manager
                    .answer(id, question_id, answer, NOW)
                    .await
                    .unwrap(),
                initial + added + 1
            );
        }
        sources.push(answer);
        let extra = db.source("after answer").await;
        assert!(
            db.manager
                .answer(id, question_id, extra, NOW)
                .await
                .is_err()
        );
        db.manager.assign(id, extra, NOW).await.unwrap();
        sources.push(extra);
        drop(db);

        let db = Fixture::open(&path).await;
        let revoked = Grant {
            revision: 2,
            ..grant()
        };
        assert!(matches!(
            db.manager.claim(id, &revoked, NOW).await,
            Err(SuperAgentError::Denied)
        ));
        let resumed = db.claim(id).await;
        assert_eq!(resumed.attempt.after_seq, 0);
        assert_eq!(resumed.attempt.through_seq, 64);
        assert_eq!(resumed.grant, original.grant);
        let verification = resumed.verification.as_ref().unwrap();
        assert_eq!(verification.question_id, question_id);
        assert_eq!(verification.answer.source_event_id, answer);
        assert_eq!(verification.answer.input_seq, initial + added + 1);
        let later = db.source("after claim").await;
        db.manager.assign(id, later, NOW).await.unwrap();
        sources.push(later);
        drop(db);

        let db = Fixture::open(&path).await;
        let m = &db.manager;
        assert_eq!(
            m.redeliver(id, resumed.attempt, &grant(), NOW)
                .await
                .unwrap(),
            resumed
        );
        assert!(matches!(
            m.redeliver(id, resumed.attempt, &revoked, NOW).await,
            Err(SuperAgentError::Denied)
        ));
        let mut req = resumed;
        let mut seen = Vec::new();
        loop {
            assert!(req.inputs.len() <= 64);
            seen.extend(req.inputs.iter().map(|i| i.source_event_id));
            let settled = m
                .settle(id, req.attempt, ready(&req), &grant(), NOW)
                .await
                .unwrap();
            assert_eq!(
                m.snapshot(id).await.unwrap().consumed_seq,
                seen.len() as u64
            );
            if settled == Settlement::Applied(Decision::Completed) {
                break;
            }
            assert_eq!(settled, Settlement::Applied(Decision::Queued));
            req = db.claim(id).await;
            assert!(req.verification.is_none());
        }
        assert_eq!(seen, sources);
    }
}

#[tokio::test]
async fn newest_verification_supersedes_old_answer_and_survives_safe_retry_and_stop() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Fixture::open(&path).await;
    let m = &db.manager;
    let id = db.create("goal").await;
    let first = db.claim(id).await;
    let old = db.source("old").await;
    m.settle(
        id,
        first.attempt,
        Execution::UncertainEffects,
        &grant(),
        NOW,
    )
    .await
    .unwrap();
    m.answer(id, first.attempt.attempt_id, old, NOW)
        .await
        .unwrap();
    let second = db.claim(id).await;
    assert_eq!(
        second.verification.as_ref().unwrap().answer.source_event_id,
        old
    );
    m.settle(
        id,
        second.attempt,
        Execution::UncertainEffects,
        &grant(),
        NOW,
    )
    .await
    .unwrap();
    let answer = db.source("new").await;
    assert!(
        m.answer(id, first.attempt.attempt_id, answer, NOW)
            .await
            .is_err()
    );
    assert_eq!(
        m.answer(id, first.attempt.attempt_id, old, NOW)
            .await
            .unwrap(),
        2
    );
    assert!(m.claim(id, &grant(), NOW).await.unwrap().is_none());
    m.answer(id, second.attempt.attempt_id, answer, NOW)
        .await
        .unwrap();
    let third = db.claim(id).await;
    let verification = third.verification.as_ref().unwrap();
    assert_eq!(verification.question_id, second.attempt.attempt_id);
    assert_eq!(verification.answer.source_event_id, answer);
    m.settle(id, third.attempt, Execution::RetrySafe, &grant(), NOW)
        .await
        .unwrap();
    let later = NOW + Duration::seconds(1);
    let retry = m.claim(id, &grant(), later).await.unwrap().unwrap();
    assert_eq!(retry.verification, third.verification);
    assert_eq!(m.stop(id, OWNER, later).await.unwrap(), Some(retry.clone()));
    drop(db);
    let db = Fixture::open(&path).await;
    assert_eq!(
        db.manager.stop(id, OWNER, later).await.unwrap(),
        Some(retry)
    );
}
