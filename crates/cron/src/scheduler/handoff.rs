use super::*;
use crate::NeverShutdown;
use baybo_model::{WorkId, event_log::EventPosition};
use baybo_storage::Store;
use baybo_store::cron::{cron_event_scope, cron_job_subject};
use baybo_store::event_log::LoggedEvent;

fn scheduler(store: &Store) -> (CronScheduler, mpsc::Receiver<CronTriggerEvent>) {
    let (tx, rx) = mpsc::channel(8);
    (
        CronScheduler::new(store.cron.clone(), tx, Arc::new(NeverShutdown)),
        rx,
    )
}

fn alarm(id: &str, recurring: bool) -> CronJob {
    let due = DateTime::UNIX_EPOCH + chrono::Duration::days(1);
    CronJob {
        id: id.into(),
        target: CronTarget::SuperAgent {
            work_id: WorkId::new(),
            schedule_revision: 7,
        },
        preflight: None,
        user_id: "owner".into(),
        channel: ChannelType::owner(),
        title: "private".into(),
        schedule: if recurring {
            CronSchedule::cron("0 9 * * *")
        } else {
            CronSchedule::at(due)
        },
        prompt: String::new(),
        timezone: "UTC".into(),
        status: CronStatus::Enabled,
        last_triggered_at: None,
        next_trigger_at: Some(due),
        created_at: due,
        updated_at: due,
        project_id: None,
        origin_session_id: Some("private-origin".into()),
        deleted_at: None,
        pinned: false,
        builtin: false,
    }
}

async fn history(store: &Store, id: &str) -> Vec<LoggedEvent> {
    let replay = store.events.replay(cron_event_scope());
    replay
        .read(
            EventPosition::default(),
            replay.head().await.unwrap(),
            Some(&cron_job_subject(id)),
            10,
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn cron_handoff_survives_exit_between_record_and_advance() {
    const CHILD: &str = "BAYBO_TEST_CRON_HANDOFF_DB";
    const RECORDED: i32 = 42;
    if let Some(path) = std::env::var_os(CHILD) {
        let store = Store::open(path).await.unwrap();
        for (id, recurring) in [("once", false), ("periodic", true), ("manual", false)] {
            let job = alarm(id, recurring);
            store.cron.create(&job).await.unwrap();
            if id == "manual" {
                let (scheduler, _rx) = scheduler(&store);
                scheduler.trigger_now(&job.id).await.unwrap();
                continue;
            }
            let exec = CronExecution::pending(&job, job.next_trigger_at.unwrap(), Utc::now());
            assert!(
                store
                    .cron
                    .record_execution_if_job_unchanged(&exec, &job, None)
                    .await
                    .unwrap()
            );
        }
        std::process::exit(RECORDED);
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cron.db");
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "scheduler::handoff::cron_handoff_survives_exit_between_record_and_advance",
        ])
        .env(CHILD, &path)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(RECORDED));
    let store = Store::open(path).await.unwrap();
    let (scheduler, mut rx) = scheduler(&store);
    assert_eq!(
        store
            .cron
            .list_due(Utc::now().timestamp_micros())
            .await
            .unwrap()
            .len(),
        2
    );
    scheduler.recover_pending().await;
    scheduler.tick().await;
    let advanced = scheduler.get_job("periodic").await.unwrap().unwrap();
    assert!(advanced.next_trigger_at.unwrap() > Utc::now());
    scheduler.tick().await;
    for id in ["once", "periodic", "manual"] {
        let job = scheduler.get_job(id).await.unwrap().unwrap();
        if id == "periodic" {
            assert_eq!(job.status, CronStatus::Enabled);
            assert_eq!(job.next_trigger_at, advanced.next_trigger_at);
            assert_eq!(job.updated_at, advanced.updated_at);
        } else {
            assert_eq!(job.status, CronStatus::Executed);
            assert_eq!(job.next_trigger_at, None);
        }
        let executions = scheduler.list_executions(id).await.unwrap();
        assert_eq!(executions.len(), 1);
        let exec = &executions[0];
        assert_eq!(exec.status, ExecutionStatus::Dispatched);
        assert!(exec.fire_session_id.is_none());
        let events = history(&store, id).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].dedup_key, exec.id);
        let event = events[0]
            .decode::<CronExecutionRecorded>()
            .unwrap()
            .unwrap();
        assert_eq!(event.execution_id, exec.id);
        assert_eq!(
            scheduler.execution_target(&event).await.unwrap(),
            job.target
        );
        assert_eq!(history(&store, id).await, events);
    }
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn manual_and_scheduled_handoffs_bypass_preflight_actor_and_delivery() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).await.unwrap();
    let (scheduler, mut rx) = scheduler(&store);
    let mut job = alarm("periodic", true);
    job.preflight = Some(CronPreflight {
        command: "exit 10".into(),
        workdir: None,
        timeout_seconds: 1,
        secret_env: vec!["SECRET".into()],
    });
    store.cron.create(&job).await.unwrap();
    let manual = scheduler.trigger_now(&job.id).await.unwrap();
    assert_eq!(manual.status, ExecutionStatus::Dispatched);
    assert_eq!(
        scheduler
            .get_job(&job.id)
            .await
            .unwrap()
            .unwrap()
            .next_trigger_at,
        job.next_trigger_at
    );
    scheduler.tick().await;
    scheduler.tick().await;
    let execs = scheduler.list_executions(&job.id).await.unwrap();
    assert_eq!(execs.len(), 2);
    assert!(
        execs
            .iter()
            .all(|exec| exec.status == ExecutionStatus::Dispatched
                && exec.preflight_result.is_none())
    );
    assert_eq!(history(&store, &job.id).await.len(), 2);

    let once = alarm("once", false);
    store.cron.create(&once).await.unwrap();
    let first = scheduler.trigger_now(&once.id).await.unwrap();
    assert_ne!(Some(first.scheduled_fire_time), once.next_trigger_at);
    let second = scheduler.trigger_now(&once.id).await.unwrap();
    assert_ne!(first.id, second.id);
    scheduler.recover_pending().await;
    scheduler.tick().await;
    assert_eq!(history(&store, &once.id).await.len(), 2);
    // Even a stray completion must not enter the router's boot replay.
    store
        .cron
        .record_execution_completion(
            &first.id,
            ExecutionCompletion {
                fire_session_id: "stray".into(),
                outcome: baybo_model::ExecutionOutcome::Blank,
                reply_ordinal: None,
                completed_at: Utc::now(),
            },
        )
        .await
        .unwrap();
    assert!(
        CronDeliveryLedger::new(store.cron.clone())
            .list_executions_awaiting_delivery()
            .await
            .unwrap()
            .is_empty()
    );
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn stale_targets_and_deletion_cannot_change_committed_handoffs() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).await.unwrap();
    let (scheduler, mut rx) = scheduler(&store);
    let job = alarm("edit", true);
    store.cron.create(&job).await.unwrap();
    let slot = job.next_trigger_at.unwrap();
    let stale = CronExecution::pending(&job, slot, Utc::now());
    let mut newer = job.clone();
    let CronTarget::SuperAgent {
        schedule_revision, ..
    } = &mut newer.target
    else {
        unreachable!()
    };
    *schedule_revision += 1;
    assert!(store.cron.save_if_unchanged(&newer, &job).await.unwrap());
    assert!(
        !store
            .cron
            .record_execution_if_job_unchanged(&stale, &job, None)
            .await
            .unwrap()
    );
    assert!(
        !store
            .cron
            .record_execution_if_job_unchanged(&stale, &newer, None)
            .await
            .unwrap()
    );
    assert!(history(&store, &job.id).await.is_empty());
    let edited = scheduler
        .update_job(
            &job.id,
            CronJobPatch {
                prompt: Some(String::new()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(edited.target, newer.target);
    let other = Store::open(dir.path().join("test.db")).await.unwrap();
    let (peer, mut peer_rx) = self::scheduler(&other);
    tokio::join!(scheduler.tick(), peer.tick());
    let events = history(&store, &job.id).await;
    assert_eq!(events.len(), 1);
    let mut event = events[0]
        .decode::<CronExecutionRecorded>()
        .unwrap()
        .unwrap();
    let mut current = scheduler.get_job(&job.id).await.unwrap().unwrap();
    current.target = CronTarget::Agent;
    current.prompt = "ordinary".into();
    store.cron.save(&current).await.unwrap();
    let now = Utc::now();
    let deleted = CronExecution::pending(&current, now, now);
    scheduler.delete_job(&job.id).await.unwrap();
    assert!(
        !store
            .cron
            .record_execution_if_job_unchanged(&deleted, &current, None)
            .await
            .unwrap()
    );
    assert!(scheduler.trigger_now(&job.id).await.is_err());
    assert_eq!(
        scheduler.execution_target(&event).await.unwrap(),
        newer.target
    );
    event.job_id = "other".into();
    assert!(scheduler.execution_target(&event).await.is_err());
    assert_eq!(history(&store, &job.id).await, events);
    assert!(rx.try_recv().is_err());
    assert!(peer_rx.try_recv().is_err());
}

#[tokio::test]
async fn recovery_routes_by_snapshot_and_skips_an_invalid_pending_alarm() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).await.unwrap();
    let (scheduler, mut rx) = scheduler(&store);
    let mut job = alarm("recover", true);
    let alarm_target = job.target;
    job.target = CronTarget::Agent;
    job.prompt = "original".into();
    store.cron.create(&job).await.unwrap();
    let exec = CronExecution::pending(&job, job.next_trigger_at.unwrap(), Utc::now());
    assert!(
        store
            .cron
            .record_execution_if_job_unchanged(&exec, &job, None)
            .await
            .unwrap()
    );
    job.target = alarm_target;
    store.cron.save(&job).await.unwrap();
    scheduler.delete_job(&job.id).await.unwrap();
    scheduler.restore_job(&job.id).await.unwrap();
    assert_eq!(
        scheduler.get_job(&job.id).await.unwrap().unwrap().target,
        alarm_target
    );
    scheduler.recover_pending().await;
    let trigger = rx.try_recv().unwrap();
    assert_eq!(trigger.execution_id, exec.id);
    assert_eq!(trigger.prompt, "original");
    let handoff = scheduler.trigger_now(&job.id).await.unwrap();
    store
        .cron
        .update_execution_status(&handoff.id, ExecutionStatus::Pending)
        .await
        .unwrap();
    job.target = CronTarget::Agent;
    store.cron.save(&job).await.unwrap();
    scheduler.recover_pending().await;
    assert!(rx.try_recv().is_err());
    assert_eq!(history(&store, &job.id).await.len(), 2);
}
