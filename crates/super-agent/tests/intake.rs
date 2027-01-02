use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use baybo_model::event_log::{EventPosition, EventScope};
use baybo_model::{AgentProfileId, AttemptId, ChannelType, EventId, WorkId};
use baybo_storage::Store;
use baybo_store::event_log::{Event, LoggedEvent};
use baybo_store::work::intake::{InputCommit, SuperAgentInputAccepted, content_digest};
use baybo_store::work::{NotificationRequested, WorkInputAssigned};
use baybo_super_agent::intake::*;
use baybo_super_agent::*;
use chrono::Utc;
use rusqlite::Connection;
use tempfile::tempdir;
use uuid::Uuid;

const OWNER: &str = "owner";
const NEW: InputIntent = InputIntent::New { access: None };
const NOTE: &str = "Private note for the first assignment";

struct Fixture {
    store: Store,
    manager: SuperAgentManager,
    intake: Intake,
    revision: Arc<AtomicU64>,
    wakes: Arc<AtomicU64>,
    grant: Grant,
}

impl Fixture {
    async fn open(path: &Path) -> Self {
        Self::scoped(path, OWNER, DEFAULT_LIMITS).await
    }

    async fn scoped(path: &Path, owner: &str, limits: IntakeLimits) -> Self {
        let store = Store::open(path).await.unwrap();
        let root = path.parent().unwrap();
        let scope = EventScope(format!("super-agent/instance/{owner}"));
        let manager =
            SuperAgentManager::new(store.work.clone(), scope, NonZeroU32::new(2).unwrap());
        let grant = Grant {
            agent: AgentGrant {
                owner: owner.into(),
                profile: AgentProfileId::builtin(),
                channel: ChannelType::owner(),
                workspace: root.to_owned(),
                basis: "test-policy".into(),
                access: WorkAccess::Inherit,
            },
            revision: 1,
            expires_at: Utc::now() + chrono::Duration::hours(1),
            project_run: None,
            private_draft: false,
        };
        let revision = Arc::new(AtomicU64::new(1));
        let wakes = Arc::new(AtomicU64::new(0));
        let intake = Intake::from_config(IntakeConfig {
            manager: manager.clone(),
            owner: owner.to_owned(),
            workspace: root.to_owned(),
            limits,
            current_grant: {
                let revision = revision.clone();
                let grant = grant.clone();
                Arc::new(move |_| {
                    Ok(Grant {
                        revision: revision.load(Ordering::SeqCst),
                        ..grant.clone()
                    })
                })
            },
            attempt_limit: NonZeroU32::new(8).unwrap(),
            calls_per_attempt: NonZeroU32::new(10).unwrap(),
            retry_limit: 2,
        })
        .unwrap();
        Self {
            store,
            manager,
            intake,
            revision,
            wakes,
            grant,
        }
    }

    async fn accept(
        &self,
        key: Uuid,
        intent: InputIntent,
        text: String,
    ) -> Result<Receipt, SuperAgentError> {
        self.intake
            .accept(key, intent, text, || {
                self.wakes.fetch_add(1, Ordering::SeqCst);
            })
            .await
    }

    async fn read(&self, event: &LoggedEvent) -> Result<AcceptedInput, SuperAgentError> {
        let input = event.decode::<SuperAgentInputAccepted>().unwrap().unwrap();
        self.intake
            .read_accepted_input(event.reference, &input)
            .await
    }

    async fn submit(&self, intent: InputIntent) -> Receipt {
        self.accept(Uuid::new_v4(), intent, NOTE.into())
            .await
            .unwrap()
    }

    async fn claim(&self, work: WorkId) -> ExecutionRequest {
        self.manager
            .claim(work, &self.grant, Utc::now())
            .await
            .unwrap()
            .unwrap()
    }

    async fn history(&self) -> Vec<LoggedEvent> {
        let replay = self.store.events.replay(self.intake.scope().clone());
        replay
            .read(
                EventPosition::default(),
                replay.head().await.unwrap(),
                None,
                256,
            )
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn restored_policy_does_not_reauthorize_a_denied_receipt_or_pending_notice() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    let receipt = db.submit(NEW).await;
    let id = receipt.work_ids[0];
    let revoked: CurrentGrant = Arc::new(|_| Err(GrantError::Denied(GrantDenial::Revoked)));
    db.manager
        .reconcile_queued(id, OWNER, &revoked, true)
        .await
        .unwrap();
    let view = db
        .intake
        .receipt(receipt.receipt_id)
        .await
        .unwrap()
        .1
        .remove(0);
    assert!(!view.authorized);
    assert!(!db.intake.work(id).await.unwrap().authorized);
    assert!(!db.intake.page(None, 10).await.unwrap().items[0].authorized);
    assert_eq!(
        view.status,
        WorkStatus::Failed {
            reason: Failure::Permission,
            needs_effect_verification: false,
        }
    );
    let history = db.history().await;
    let event = history.last().unwrap();
    let notice = event.decode::<NotificationRequested>().unwrap().unwrap();
    let delivery = db
        .manager
        .super_agent_session_notice(
            event.reference.id,
            &notice,
            db.intake.super_agent_session_id(),
            OWNER,
            Ok(&db.grant),
            Utc::now(),
        )
        .await
        .unwrap();
    assert!(delivery.is_none());
    assert!(
        !db.store
            .work
            .notification_pending(db.intake.scope(), event.reference.id, &notice)
            .await
            .unwrap()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_duplicates_share_a_receipt_and_reopen_before_session_append() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let a = Fixture::open(&path).await;
    let b = Fixture::open(&path).await;
    let key = Uuid::new_v4();
    let (first, second) = tokio::join!(
        a.accept(key, NEW, NOTE.into()),
        b.accept(key, NEW, NOTE.into())
    );
    let receipt = first.unwrap();
    assert_eq!(second.unwrap(), receipt);
    assert_eq!(
        a.wakes.load(Ordering::SeqCst) + b.wakes.load(Ordering::SeqCst),
        1
    );
    let events = a.history().await;
    assert_eq!(events.len(), 2);
    let original = events[0]
        .decode::<SuperAgentInputAccepted>()
        .unwrap()
        .unwrap();
    let assignment = events[1].decode::<WorkInputAssigned>().unwrap().unwrap();
    assert_eq!(events[0].reference.id, receipt.receipt_id);
    assert_eq!(assignment.source_event_id, receipt.receipt_id);
    assert_eq!(assignment.input_seq, 1);
    assert_eq!(original.client_event_id, key.to_string());
    assert_eq!(original.owner, OWNER);
    assert_eq!(
        original.super_agent_session_id,
        *a.intake.super_agent_session_id()
    );
    assert_eq!(receipt.work_ids, [assignment.work_id]);
    assert_eq!(events[1].cause, Some(receipt.receipt_id));
    let usage = a.intake.material_usage().await.unwrap();
    assert_eq!(usage.count - usage.unreferenced_count, 1);
    assert_eq!(usage.bytes - usage.unreferenced_bytes, NOTE.len() as u64);
    drop((a, b));
    let cold = Fixture::open(&path).await;
    assert_eq!(cold.accept(key, NEW, NOTE.into()).await.unwrap(), receipt);
    assert_eq!(
        cold.intake.receipt(receipt.receipt_id).await.unwrap().0,
        receipt
    );
    let approved = cold.read(&events[0]).await.unwrap();
    assert_eq!(approved.receipt_id, receipt.receipt_id);
    assert_eq!(approved.client_event_id, key.to_string());
    assert_eq!(approved.owner, OWNER);
    assert_eq!(approved.text, NOTE);
    assert_eq!(
        approved.super_agent_session_id,
        original.super_agent_session_id
    );
    assert!(
        cold.intake
            .read_accepted_input(events[1].reference, &original)
            .await
            .is_err()
    );
    assert_eq!(cold.history().await, events);
    assert_eq!(cold.wakes.load(Ordering::SeqCst), 0);
    assert_eq!(cold.intake.material_usage().await.unwrap(), usage);

    let conn = Connection::open(&path).unwrap();
    let (payload, token): (String,String) = conn.query_row(
        "SELECT (SELECT group_concat(payload) FROM event_log),read_token FROM blobs WHERE uploader_identity LIKE ?1",
        [format!("%:{}:%",original.material_id)], |row| Ok((row.get(0)?,row.get(1)?))).unwrap();
    for forbidden in [NOTE, &token, "sha256:", "blob_id", "/v1/blobs/"] {
        assert!(!payload.contains(forbidden));
    }
    let claim = cold.claim(receipt.work_ids[0]).await;
    assert_eq!(claim.goal, receipt.receipt_id);
    assert_eq!(
        cold.intake
            .read_input(receipt.work_ids[0], claim.goal)
            .await
            .unwrap()
            .as_deref(),
        Some(NOTE)
    );
    conn.execute(
        "UPDATE blobs SET uploader_identity='other' WHERE uploader_identity LIKE ?1",
        [format!("%:{}:%", original.material_id)],
    )
    .unwrap();
    assert!(
        cold.intake
            .read_input(receipt.work_ids[0], claim.goal)
            .await
            .unwrap()
            .is_none()
    );
    assert!(cold.read(&events[0]).await.is_err());
}

#[tokio::test]
async fn conflicting_submissions_and_changed_targets_cannot_replace_the_winner() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let a = Fixture::open(&path).await;
    let b = Fixture::open(&path).await;
    let key = Uuid::new_v4();
    let (first, second) = tokio::join!(
        a.accept(key, NEW, "first".into()),
        b.accept(key, NEW, "second".into())
    );
    let (receipt, text) = match (first, second) {
        (Ok(winner), Err(SuperAgentError::InputConflict)) => (winner, "first"),
        (Err(SuperAgentError::InputConflict), Ok(winner)) => (winner, "second"),
        other => panic!("unexpected race outcome {other:?}"),
    };
    let follow = InputIntent::FollowUp {
        work_id: receipt.work_ids[0],
    };
    for changed in [
        InputIntent::New {
            access: Some(WorkAccess::ReadOnly),
        },
        follow,
    ] {
        assert!(matches!(
            a.accept(key, changed, text.into()).await,
            Err(SuperAgentError::InputConflict)
        ));
    }
    assert_eq!(a.history().await.len(), 2);
    assert_eq!(a.read(&a.history().await[0]).await.unwrap().text, text);
    let key = Uuid::new_v4();
    let (one, two) = tokio::join!(
        a.accept(key, follow, text.into()),
        b.accept(key, follow, text.into())
    );
    assert_eq!(one.unwrap(), two.unwrap());
    let other = a.submit(NEW).await;
    assert!(matches!(
        a.accept(
            key,
            InputIntent::FollowUp {
                work_id: other.work_ids[0]
            },
            text.into()
        )
        .await,
        Err(SuperAgentError::InputConflict)
    ));
    assert_eq!(
        a.intake.work(receipt.work_ids[0]).await.unwrap().input_seq,
        2
    );
    assert_eq!(a.intake.work(other.work_ids[0]).await.unwrap().input_seq, 1);
    let events = a.history().await;
    let inputs: Vec<_> = events
        .iter()
        .filter_map(|e| e.decode::<SuperAgentInputAccepted>().unwrap())
        .collect();
    assert_ne!(inputs[0].material_id, inputs[1].material_id);
    assert_eq!(inputs[0].content_digest, inputs[1].content_digest);
}

#[tokio::test]
async fn failed_last_append_rolls_back_everything_and_charges_unreferenced_bytes() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Fixture::scoped(
        &path,
        OWNER,
        IntakeLimits {
            material_bytes: (2 * NOTE.len()) as u64,
            ..DEFAULT_LIMITS
        },
    )
    .await;
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(&format!(
        "CREATE TRIGGER reject_assignment BEFORE INSERT ON event_log WHEN NEW.kind='{}' BEGIN SELECT RAISE(ABORT,'test failure'); END;",
        WorkInputAssigned::KIND
    )).unwrap();
    let key = Uuid::new_v4();
    assert!(matches!(
        db.accept(key, NEW, NOTE.into()).await,
        Err(SuperAgentError::Storage(_))
    ));
    assert!(db.history().await.is_empty());
    assert!(db.intake.page(None, 10).await.unwrap().items.is_empty());
    assert_eq!(db.wakes.load(Ordering::SeqCst), 0);
    assert_eq!(
        db.intake.material_usage().await.unwrap().unreferenced_bytes,
        NOTE.len() as u64
    );
    conn.execute_batch("DROP TRIGGER reject_assignment")
        .unwrap();
    let receipt = db.accept(key, NEW, NOTE.into()).await.unwrap();
    assert_eq!(db.accept(key, NEW, NOTE.into()).await.unwrap(), receipt);
    assert!(matches!(
        db.accept(Uuid::new_v4(), NEW, "X".into()).await,
        Err(SuperAgentError::Full)
    ));
    let usage = db.intake.material_usage().await.unwrap();
    assert_eq!((usage.count, usage.unreferenced_count), (2, 1));
    assert_eq!(db.read(&db.history().await[0]).await.unwrap().text, NOTE);
}

#[tokio::test]
async fn intake_replaces_damaged_shared_bytes_before_issuing_a_receipt() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Fixture::open(&path).await;
    let blob = db
        .store
        .blob
        .put(NOTE.as_bytes(), "text/plain", None)
        .await
        .unwrap();
    let file = db
        .store
        .blob
        .local_path(&blob.blob_id)
        .await
        .unwrap()
        .unwrap();
    std::fs::write(&file, vec![b'!'; NOTE.len()]).unwrap();

    let receipt = db.submit(NEW).await;
    drop(db);
    let cold = Fixture::open(&path).await;
    assert_eq!(
        cold.read(&cold.history().await[0]).await.unwrap().text,
        NOTE
    );
    assert_eq!(
        cold.store.blob.get(&blob.blob_id).await.unwrap(),
        NOTE.as_bytes()
    );
    let id = receipt.work_ids[0];
    cold.claim(id).await;
    assert_eq!(
        cold.intake
            .read_input(id, receipt.receipt_id)
            .await
            .unwrap()
            .as_deref(),
        Some(NOTE)
    );
}

#[tokio::test]
async fn failed_blob_install_leaves_no_receipt_or_work_and_can_be_retried() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    let blob = db
        .store
        .blob
        .put(NOTE.as_bytes(), "text/plain", None)
        .await
        .unwrap();
    let file = db
        .store
        .blob
        .local_path(&blob.blob_id)
        .await
        .unwrap()
        .unwrap();
    db.store.blob.delete(&blob.blob_id).await.unwrap();
    std::fs::create_dir(&file).unwrap();
    let key = Uuid::new_v4();
    assert!(matches!(
        db.accept(key, NEW, NOTE.into()).await,
        Err(SuperAgentError::Storage(_))
    ));
    assert!(db.history().await.is_empty());
    assert!(db.intake.page(None, 1).await.unwrap().items.is_empty());
    assert_eq!(db.wakes.load(Ordering::SeqCst), 0);
    assert_eq!(
        db.intake.material_usage().await.unwrap().unreferenced_count,
        1
    );
    std::fs::remove_dir(&file).unwrap();
    let receipt = db.accept(key, NEW, NOTE.into()).await.unwrap();
    assert_eq!(db.accept(key, NEW, NOTE.into()).await.unwrap(), receipt);
    assert_eq!(db.read(&db.history().await[0]).await.unwrap().text, NOTE);
    assert_eq!(db.wakes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn material_quota_and_usage_isolate_scopes_with_a_shared_prefix() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let limits = IntakeLimits {
        materials: 1,
        material_bytes: NOTE.len() as u64,
        ..DEFAULT_LIMITS
    };
    let parent = Fixture::scoped(&path, "用户", limits).await;
    let nested = Fixture::scoped(&path, "用户:b", limits).await;
    nested.submit(NEW).await;
    let empty = parent.intake.material_usage().await.unwrap();
    assert_eq!(
        (
            empty.count,
            empty.bytes,
            empty.unreferenced_count,
            empty.unreferenced_bytes
        ),
        (0, 0, 0, 0)
    );
    parent.submit(NEW).await;
    for db in [&parent, &nested] {
        let usage = db.intake.material_usage().await.unwrap();
        assert_eq!((usage.count, usage.bytes), (1, NOTE.len() as u64));
        assert_eq!((usage.unreferenced_count, usage.unreferenced_bytes), (0, 0));
        assert!(matches!(
            db.accept(Uuid::new_v4(), NEW, NOTE.into()).await,
            Err(SuperAgentError::Full)
        ));
        assert_eq!(db.read(&db.history().await[0]).await.unwrap().text, NOTE);
    }
}

#[tokio::test]
async fn owner_scope_and_claim_range_protect_identical_materials() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Fixture::open(&path).await;
    let foreign = Fixture::scoped(&path, "other", DEFAULT_LIMITS).await;
    let key = Uuid::new_v4();
    let a = db.accept(key, NEW, NOTE.into()).await.unwrap();
    let b = db.submit(NEW).await;
    let other = foreign.accept(key, NEW, NOTE.into()).await.unwrap();
    assert_ne!(a, other);
    assert_ne!(
        db.intake.super_agent_session_id(),
        foreign.intake.super_agent_session_id()
    );
    assert!(!db.intake.super_agent_session_id().has_worker_prefix());
    assert!(matches!(
        foreign.intake.work(a.work_ids[0]).await,
        Err(SuperAgentError::NotFound)
    ));
    assert!(matches!(
        foreign.intake.receipt(a.receipt_id).await,
        Err(SuperAgentError::NotFound)
    ));
    let history = db.history().await;
    assert!(foreign.read(&history[0]).await.is_err());
    assert!(matches!(
        foreign
            .accept(
                Uuid::new_v4(),
                InputIntent::FollowUp {
                    work_id: a.work_ids[0]
                },
                NOTE.into()
            )
            .await,
        Err(SuperAgentError::NotFound)
    ));
    let claim = db.claim(a.work_ids[0]).await;
    let extra = db
        .submit(InputIntent::FollowUp {
            work_id: a.work_ids[0],
        })
        .await;
    for id in [
        b.receipt_id,
        other.receipt_id,
        history[1].reference.id,
        extra.receipt_id,
        EventId::new(),
    ] {
        assert!(
            db.intake
                .read_input(a.work_ids[0], id)
                .await
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(
        db.manager.running_request(a.work_ids[0]).await.unwrap(),
        claim
    );
    db.revision.store(2, Ordering::SeqCst);
    assert!(matches!(
        db.intake.read_input(a.work_ids[0], a.receipt_id).await,
        Err(SuperAgentError::Grant(GrantError::Denied(
            GrantDenial::Revoked
        )))
    ));
    assert_eq!(db.read(&history[0]).await.unwrap().text, NOTE);
    assert!(matches!(
        db.accept(
            Uuid::new_v4(),
            InputIntent::FollowUp {
                work_id: a.work_ids[0]
            },
            NOTE.into()
        )
        .await,
        Err(SuperAgentError::Grant(GrantError::Denied(
            GrantDenial::Revoked
        )))
    ));
    assert_eq!(db.accept(key, NEW, NOTE.into()).await.unwrap(), a);
    assert!(
        db.manager
            .stop(a.work_ids[0], OWNER, Utc::now())
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn only_current_attested_answer_crosses_frozen_batch_even_after_restart() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Fixture::open(&path).await;
    let other = Fixture::open(&path).await;
    let id = db
        .submit(InputIntent::New {
            access: Some(WorkAccess::MaterialsOnly),
        })
        .await
        .work_ids[0];
    let first = db.claim(id).await;
    let follow = InputIntent::FollowUp { work_id: id };
    for _ in 0..64 {
        db.submit(follow).await;
    }
    assert_eq!(db.manager.running_request(id).await.unwrap(), first);
    assert_eq!(
        db.manager
            .settle(
                id,
                first.attempt,
                Execution::UncertainEffects,
                &db.grant,
                Utc::now()
            )
            .await
            .unwrap(),
        Settlement::Applied(Decision::WaitingUser)
    );
    let question = first.attempt.attempt_id;
    let answer = |question_id, evidence| InputIntent::Answer {
        work_id: id,
        question_id,
        evidence,
    };
    let evidence = Some(EffectEvidence::ConfirmedApplied);
    for invalid in [
        follow,
        answer(AttemptId::new(), evidence),
        answer(question, None),
    ] {
        assert!(matches!(
            db.accept(Uuid::new_v4(), invalid, NOTE.into()).await,
            Err(SuperAgentError::InvalidInput)
        ));
    }
    let key = Uuid::new_v4();
    let reply = answer(question, evidence);
    let (a, b) = tokio::join!(
        db.accept(key, reply, "verified in the ledger".into()),
        other.accept(key, reply, "verified in the ledger".into())
    );
    let receipt = a.unwrap();
    assert_eq!(b.unwrap(), receipt);
    assert!(matches!(
        db.accept(Uuid::new_v4(), reply, NOTE.into()).await,
        Err(SuperAgentError::InvalidInput)
    ));
    drop((db, other));
    let db = Fixture::open(&path).await;
    let resumed = db.claim(id).await;
    assert_eq!(resumed.grant, first.grant);
    assert_eq!(resumed.grant.agent.access, WorkAccess::MaterialsOnly);
    let proof = resumed.verification.unwrap();
    assert_eq!(proof.answer.source_event_id, receipt.receipt_id);
    assert_eq!(proof.answer.input_seq, 66);
    assert!(proof.answer.input_seq > resumed.attempt.through_seq);
    assert!(
        db.intake
            .read_input(id, receipt.receipt_id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        db.intake
            .read_verification(id, &proof)
            .await
            .unwrap()
            .unwrap()
            .contains("verified in the ledger")
    );
    let mut forged = proof.clone();
    forged.question_id = AttemptId::new();
    assert!(
        db.intake
            .read_verification(id, &forged)
            .await
            .unwrap()
            .is_none()
    );
    let mut forged = proof.clone();
    forged.answer = resumed.inputs[0].clone();
    assert!(
        db.intake
            .read_verification(id, &forged)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        db.intake
            .read_verification(WorkId::new(), &proof)
            .await
            .unwrap()
            .is_none()
    );
    db.revision.store(2, Ordering::SeqCst);
    assert!(matches!(
        db.intake.read_verification(id, &proof).await,
        Err(SuperAgentError::Grant(GrantError::Denied(
            GrantDenial::Revoked
        )))
    ));
}

#[tokio::test]
async fn capacity_is_atomic_across_pools_and_never_blocks_queries_or_stop() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let limits = IntakeLimits {
        open_work: 1,
        pending_per_work: 2,
        ..DEFAULT_LIMITS
    };
    let a = Fixture::scoped(&path, OWNER, limits).await;
    let b = Fixture::scoped(&path, OWNER, limits).await;
    let (one, two) = tokio::join!(
        a.accept(Uuid::new_v4(), NEW, NOTE.into()),
        b.accept(Uuid::new_v4(), NEW, NOTE.into())
    );
    let id = match (one, two) {
        (Ok(receipt), Err(SuperAgentError::Full)) | (Err(SuperAgentError::Full), Ok(receipt)) => {
            receipt.work_ids[0]
        }
        other => panic!("open work race: {other:?}"),
    };
    let follow = InputIntent::FollowUp { work_id: id };
    a.submit(follow).await;
    assert!(matches!(
        b.accept(Uuid::new_v4(), follow, NOTE.into()).await,
        Err(SuperAgentError::Full)
    ));
    assert_eq!(b.intake.work(id).await.unwrap().input_seq, 2);
    assert!(
        b.manager
            .stop(id, OWNER, Utc::now())
            .await
            .unwrap()
            .is_none()
    );
    let next = a.submit(NEW).await;
    let page = a.intake.page(None, 1).await.unwrap();
    let page2 = b.intake.page(page.next_cursor, 1).await.unwrap();
    assert!(page.next_cursor.is_some() && page2.next_cursor.is_none());
    assert!(page.items[0].work_id < page2.items[0].work_id);
    assert_eq!(
        a.intake.work(id).await.unwrap().status,
        WorkStatus::Cancelled {
            needs_effect_verification: false
        }
    );
    assert!(matches!(
        b.intake.work(next.work_ids[0]).await.unwrap().status,
        WorkStatus::Queued { .. }
    ));
    assert!(
        a.history()
            .await
            .iter()
            .all(|e| e.decode::<NotificationRequested>().unwrap().is_none())
    );
}

#[tokio::test]
async fn unassigned_receipt_survives_restart_and_later_links_several_work_items() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Fixture::open(&path).await;
    let key = Uuid::new_v4();
    let input = SuperAgentInputAccepted {
        receipt_id: EventId::new(),
        client_event_id: key.to_string(),
        owner: OWNER.into(),
        super_agent_session_id: db.intake.super_agent_session_id().clone(),
        intent: NEW,
        material_id: Uuid::new_v4(),
        content_digest: content_digest(NOTE),
    };
    let scope = db.intake.scope();
    let store = &db.store.work;
    let no_capacity = IntakeLimits {
        open_work: 0,
        ..DEFAULT_LIMITS
    };
    assert!(matches!(
        store
            .stage_input(scope, &input, NOTE.into(), 0, no_capacity)
            .await
            .unwrap(),
        InputCommit::Saved
    ));
    assert!(matches!(
        store
            .accept(scope, &input, vec![], no_capacity, Utc::now())
            .await
            .unwrap(),
        InputCommit::Saved
    ));
    drop(db);

    let db = Fixture::open(&path).await;
    let id = input.receipt_id;
    let (pending, work) = db.intake.receipt(id).await.unwrap();
    assert!(pending.work_ids.is_empty() && work.is_empty());
    assert_eq!(db.accept(key, NEW, NOTE.into()).await.unwrap(), pending);
    assert!(
        db.manager
            .candidates(Utc::now(), None)
            .await
            .unwrap()
            .is_empty()
    );
    let events = db.history().await;
    assert_eq!(events.len(), 1);
    let accepted = db.read(&events[0]).await.unwrap();
    assert_eq!(accepted.text, NOTE);
    assert_eq!(accepted.client_event_id, input.client_event_id);

    let mut ids = [WorkId::new(), WorkId::new()];
    ids.sort_by(|a, b| b.cmp(a));
    for work_id in ids {
        assert!(db.intake.read_input(work_id, id).await.unwrap().is_none());
        db.manager
            .create(
                work_id,
                WorkSpec {
                    goal: id,
                    required: Deliverable::Summary,
                    grant: db.grant.clone(),
                    super_agent_session_id: accepted.super_agent_session_id.clone(),
                    notify: true,
                    attempt_limit: 2,
                    calls_per_attempt: NonZeroU32::MIN,
                    retry_limit: 0,
                },
                Utc::now(),
            )
            .await
            .unwrap();
        db.claim(work_id).await;
        assert_eq!(
            db.intake.read_input(work_id, id).await.unwrap().as_deref(),
            Some(NOTE)
        );
    }
    let (assigned, work) = db.intake.receipt(id).await.unwrap();
    assert_eq!(assigned.receipt_id, pending.receipt_id);
    assert_eq!(assigned.work_ids, ids);
    assert_eq!(work.iter().map(|w| w.work_id).collect::<Vec<_>>(), ids);
    assert_eq!(db.accept(key, NEW, NOTE.into()).await.unwrap(), assigned);
    assert_eq!(db.wakes.load(Ordering::SeqCst), 0);
    assert_eq!(db.intake.material_usage().await.unwrap().count, 1);
    assert_eq!(
        db.history()
            .await
            .iter()
            .filter(|e| e.decode::<SuperAgentInputAccepted>().unwrap().is_some())
            .count(),
        1
    );
}

#[tokio::test]
async fn session_reader_requires_the_original_fact_and_targeted_input_cannot_be_reassigned() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    let a = db.submit(NEW).await.work_ids[0];
    let b = db.submit(NEW).await.work_ids[0];
    let follow = db.submit(InputIntent::FollowUp { work_id: a }).await;
    let restricted = db
        .submit(InputIntent::New {
            access: Some(WorkAccess::MaterialsOnly),
        })
        .await;
    for source in [follow.receipt_id, restricted.receipt_id] {
        assert!(matches!(
            db.manager.assign(b, source, Utc::now()).await,
            Err(SuperAgentError::InvalidInput)
        ));
        assert!(db.intake.read_input(b, source).await.unwrap().is_none());
    }
    assert_eq!(db.intake.work(b).await.unwrap().input_seq, 1);

    let event = &db.history().await[0];
    let input = event.decode::<SuperAgentInputAccepted>().unwrap().unwrap();
    let mut reference = event.reference;
    reference.position.0 += 1;
    assert!(
        db.intake
            .read_accepted_input(reference, &input)
            .await
            .is_err()
    );
    for forged in [
        SuperAgentInputAccepted {
            owner: "other".into(),
            ..input.clone()
        },
        SuperAgentInputAccepted {
            super_agent_session_id: baybo_model::SessionId::new(),
            ..input.clone()
        },
        SuperAgentInputAccepted {
            material_id: Uuid::new_v4(),
            ..input.clone()
        },
        SuperAgentInputAccepted {
            client_event_id: Uuid::new_v4().to_string(),
            ..input.clone()
        },
    ] {
        assert!(
            db.intake
                .read_accepted_input(event.reference, &forged)
                .await
                .is_err()
        );
    }
    let fake = db
        .store
        .events
        .publish_for_test(baybo_model::event_log::EventFact {
            scope: db.intake.scope().clone(),
            dedup_key: Uuid::new_v4().to_string(),
            cause: None,
            occurred_at: Utc::now(),
            event: input.clone(),
        })
        .await
        .unwrap();
    assert!(db.intake.read_accepted_input(fake, &input).await.is_err());
    assert_eq!(db.read(event).await.unwrap().text, NOTE);
}

#[tokio::test]
async fn grant_is_bound_to_the_allocated_id_and_rechecked_before_commit() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    for revoke in [true, false] {
        let calls = Arc::new(AtomicU64::new(0));
        let first_id = Arc::new(std::sync::OnceLock::new());
        let intake = Intake::from_config(IntakeConfig {
            manager: db.manager.clone(),
            owner: OWNER.into(),
            workspace: dir.path().to_owned(),
            current_grant: {
                let calls = calls.clone();
                let first_id = first_id.clone();
                let grant = db.grant.clone();
                Arc::new(move |id| {
                    assert_eq!(*first_id.get_or_init(|| id), id);
                    let mut grant = grant.clone();
                    grant.agent.basis = format!("native/work/{id}");
                    grant.expires_at = Utc::now() + chrono::Duration::hours(1);
                    if calls.fetch_add(1, Ordering::SeqCst) > 0 && revoke {
                        grant.revision += 1;
                    }
                    Ok(grant)
                })
            },
            limits: DEFAULT_LIMITS,
            attempt_limit: NonZeroU32::MIN,
            calls_per_attempt: NonZeroU32::MIN,
            retry_limit: 0,
        })
        .unwrap();
        let key = Uuid::new_v4();
        let result = intake
            .accept(key, NEW, NOTE.into(), || assert!(!revoke))
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        if revoke {
            assert!(matches!(
                result,
                Err(SuperAgentError::Grant(GrantError::Denied(
                    GrantDenial::Revoked
                )))
            ));
            assert!(db.history().await.is_empty());
            assert_eq!(intake.material_usage().await.unwrap().unreferenced_count, 1);
        } else {
            let receipt = result.unwrap();
            assert_eq!(receipt.work_ids, [*first_id.get().unwrap()]);
            let same = intake
                .accept(key, NEW, NOTE.into(), || panic!("duplicate wake"))
                .await
                .unwrap();
            assert_eq!(same, receipt);
            assert_eq!(calls.load(Ordering::SeqCst), 2);
        }
    }
}

#[tokio::test]
async fn session_address_only_depends_on_the_trusted_instance_and_owner_scope() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    let receipt = db.submit(NEW).await;
    let rebind = |manager, workspace| {
        Intake::from_config(IntakeConfig {
            manager,
            owner: OWNER.into(),
            workspace,
            current_grant: Arc::new(|_| panic!("owner input must not require execution policy")),
            limits: DEFAULT_LIMITS,
            attempt_limit: NonZeroU32::MIN,
            calls_per_attempt: NonZeroU32::MIN,
            retry_limit: 0,
        })
        .unwrap()
    };
    let moved = rebind(db.manager.clone(), dir.path().join("moved"));
    let other = rebind(
        SuperAgentManager::new(
            db.store.work.clone(),
            EventScope(format!("super-agent/other/{OWNER}")),
            NonZeroU32::MIN,
        ),
        dir.path().to_owned(),
    );
    assert_eq!(
        moved.super_agent_session_id(),
        db.intake.super_agent_session_id()
    );
    assert_ne!(
        other.super_agent_session_id(),
        db.intake.super_agent_session_id()
    );
    let event = &db.history().await[0];
    let fact = event.decode::<SuperAgentInputAccepted>().unwrap().unwrap();
    assert_eq!(receipt.receipt_id, event.reference.id);
    assert_eq!(
        moved
            .read_accepted_input(event.reference, &fact)
            .await
            .unwrap()
            .text,
        NOTE
    );
    assert!(
        other
            .read_accepted_input(event.reference, &fact)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn verification_narrows_only_confirmed_writes_and_survives_reopen_and_followup() {
    for (evidence, expected) in [
        (EffectEvidence::ConfirmedApplied, WorkAccess::ReadOnly),
        (EffectEvidence::ConfirmedNotApplied, WorkAccess::Inherit),
    ] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("db");
        let db = Fixture::open(&path).await;
        let id = db.submit(NEW).await.work_ids[0];
        let first = db.claim(id).await;
        db.manager.begin_effect(&first).await.unwrap();
        db.manager
            .settle(
                id,
                first.attempt,
                Execution::RetrySafe,
                &db.grant,
                Utc::now(),
            )
            .await
            .unwrap();
        db.submit(InputIntent::Answer {
            work_id: id,
            question_id: first.attempt.attempt_id,
            evidence: Some(evidence),
        })
        .await;
        drop(db);
        let cold = Fixture::open(&path).await;
        cold.submit(InputIntent::FollowUp { work_id: id }).await;
        let next = cold.claim(id).await;
        assert_eq!(next.grant.agent.access, expected);
        assert_eq!(
            cold.manager.begin_effect(&next).await.is_ok(),
            expected == WorkAccess::Inherit
        );
    }
}

#[tokio::test]
async fn cancellation_preserves_an_outstanding_effect_warning_even_after_revocation() {
    for waiting in [true, false] {
        let dir = tempdir().unwrap();
        let db = Fixture::open(&dir.path().join("db")).await;
        let id = db.submit(NEW).await.work_ids[0];
        let first = db.claim(id).await;
        db.manager.begin_effect(&first).await.unwrap();
        if waiting {
            db.manager
                .settle(
                    id,
                    first.attempt,
                    Execution::RetrySafe,
                    &db.grant,
                    Utc::now(),
                )
                .await
                .unwrap();
        }
        db.revision.fetch_add(1, Ordering::SeqCst);
        if let Some(request) = db.manager.stop(id, OWNER, Utc::now()).await.unwrap() {
            db.manager
                .confirm_exit(
                    id,
                    request.attempt,
                    baybo_turn::TurnIdle::Exited,
                    Utc::now(),
                )
                .await
                .unwrap();
        }
        let view = db.intake.work(id).await.unwrap();
        assert!(!view.authorized);
        assert_eq!(
            view.status,
            WorkStatus::Cancelled {
                needs_effect_verification: true
            }
        );
    }
}
