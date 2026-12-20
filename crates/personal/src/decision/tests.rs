use baybo_model::event_log::EventScope;
use baybo_model::{AttemptId, EventId};
use baybo_store::work::{WorkData, WorkSpec};

use super::*;

const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;

fn running() -> (WorkRow, WorkerReport) {
    let attempt = Attempt {
        attempt_id: AttemptId::new(),
        turn_id: TurnId::new(),
        after_seq: 1,
        through_seq: 2,
    };
    let grant = Grant {
        revision: 1,
        expires_at: NOW + Duration::hours(1),
        project_run: None,
        private_draft: false,
    };
    let report = WorkerReport {
        version: REPORT_VERSION,
        work_id: WorkId::new(),
        session_id: SessionId::new(),
        attempt,
        grant_revision: grant.revision,
        outcome: Outcome::Ready {
            result: attempt.turn_id,
            deliverable: Deliverable::Summary,
        },
    };
    let row = WorkRow {
        scope: EventScope("test".into()),
        id: report.work_id,
        version: 4,
        input_seq: 2,
        consumed_seq: 1,
        data: WorkData {
            spec: WorkSpec {
                goal: EventId::new(),
                required: Deliverable::Summary,
                grant,
                home: SessionId::new(),
                notify: true,
                attempt_limit: 3,
                calls_per_attempt: std::num::NonZeroU32::MIN,
                retry_limit: 1,
            },
            session_id: report.session_id.clone(),
            remaining: 1,
            retries: 0,
            state: WorkState::Running { active: attempt },
        },
    };
    (row, report)
}

#[test]
fn malformed_reports_cannot_complete_or_escalate() {
    let (row, report) = running();
    let grant = &row.data.spec.grant;
    let mut value = serde_json::to_value(&report).unwrap();
    value["outcome"]["command"] = "test".into();
    assert_eq!(Execution::structured(value), Execution::InvalidReport);
    for result in [
        Execution::InvalidReport,
        Execution::Report(WorkerReport {
            version: 0,
            ..report.clone()
        }),
        Execution::Report(WorkerReport {
            grant_revision: 99,
            ..report.clone()
        }),
        Execution::Report(WorkerReport {
            outcome: Outcome::Wait {
                run_id: IssueRunId::from("other"),
            },
            ..report.clone()
        }),
        Execution::Report(WorkerReport {
            outcome: Outcome::Ready {
                result: report.attempt.turn_id,
                deliverable: Deliverable::PrivateDraft,
            },
            ..report.clone()
        }),
    ] {
        let mut copy = row.clone();
        assert_eq!(
            conclude(&mut copy, report.attempt, &result, grant, NOW).unwrap(),
            Decision::Failed(Failure::InvalidReport)
        );
        assert_eq!(copy.consumed_seq, row.consumed_seq);
    }
}

#[test]
fn wrong_identity_and_range_do_not_settle() {
    let (mut row, report) = running();
    let before = row.clone();
    for invalid in [
        WorkerReport {
            work_id: WorkId::new(),
            ..report.clone()
        },
        WorkerReport {
            session_id: SessionId::new(),
            ..report.clone()
        },
        WorkerReport {
            attempt: Attempt {
                through_seq: 3,
                ..report.attempt
            },
            ..report.clone()
        },
        WorkerReport {
            attempt: Attempt {
                after_seq: 0,
                ..report.attempt
            },
            ..report.clone()
        },
    ] {
        assert!(
            conclude(
                &mut row,
                report.attempt,
                &Execution::Report(invalid),
                &before.data.spec.grant,
                NOW
            )
            .is_err()
        );
        assert_eq!(row, before);
    }
}

#[test]
fn retry_and_grant_limits_fail_closed() {
    let (mut row, report) = running();
    let grant = row.data.spec.grant.clone();
    let attempt = report.attempt;
    assert_eq!(
        conclude(
            &mut row.clone(),
            attempt,
            &Execution::Report(report),
            &grant,
            grant.expires_at
        )
        .unwrap(),
        Decision::Failed(Failure::Permission)
    );
    row.data.retries = 1;
    assert_eq!(
        conclude(
            &mut row.clone(),
            attempt,
            &Execution::RetrySafe,
            &grant,
            NOW
        )
        .unwrap(),
        Decision::Failed(Failure::RetryLimit)
    );
    row.data.retries = 0;
    row.data.remaining = 0;
    assert_eq!(
        conclude(&mut row, attempt, &Execution::RetrySafe, &grant, NOW).unwrap(),
        Decision::Failed(Failure::Budget)
    );
    assert_eq!(row.consumed_seq, attempt.after_seq);
}

#[test]
fn blocker_requires_user_action_or_fails() {
    let (row, report) = running();
    for (missing, decision) in [
        (None, Decision::Failed(Failure::Blocked)),
        (Some(Question::Clarification), Decision::WaitingUser),
    ] {
        let execution = Execution::Report(WorkerReport {
            outcome: Outcome::Blocked { missing },
            ..report.clone()
        });
        assert_eq!(
            conclude(
                &mut row.clone(),
                report.attempt,
                &execution,
                &row.data.spec.grant,
                NOW
            )
            .unwrap(),
            decision
        );
    }
}
