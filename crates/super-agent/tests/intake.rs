use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use baybo_model::event_log::{EventPosition, EventScope};
use baybo_model::{AgentProfileId, AttemptId, ChannelType, EventId, WorkId};
use baybo_session::SessionManager;
use baybo_storage::Store;
use baybo_store::event_log::{Event, LoggedEvent};
use baybo_store::work::intake::SuperAgentInputAccepted;
use baybo_store::work::{NotificationRequested, WorkInputAssigned};
use baybo_super_agent::intake::test_support::{create_work, echo};
use baybo_super_agent::intake::*;
use baybo_super_agent::*;
use chrono::Utc;
use rusqlite::Connection;
use tempfile::tempdir;
use uuid::Uuid;

const OWNER: &str = "owner";
const NOTE: &str = "Private note for the first assignment";

struct Fixture {
    store: Store,
    manager: SuperAgentManager,
    intake: Intake,
    revision: Arc<AtomicU64>,
    sessions: SessionManager,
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
        let sessions = SessionManager::new(store.session.clone(), store.session_folder.clone());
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
            sessions,
            grant,
        }
    }

    async fn echo(&self, receipt: &Receipt) -> EchoedInput {
        echo(&self.intake, &self.sessions, receipt.receipt_id).await
    }

    async fn ready(&self, text: &str) -> EchoedInput {
        let receipt = self
            .intake
            .accept(Uuid::new_v4(), text.into())
            .await
            .unwrap();
        self.echo(&receipt).await
    }

    async fn create(&self) -> Receipt {
        self.intake
            .assign_input(self.ready(NOTE).await, vec![create_work()])
            .await
            .unwrap()
    }

    async fn supplement(&self, work_id: WorkId) -> Result<Receipt, SuperAgentError> {
        let version = self.manager.snapshot(work_id).await?.version;
        self.intake
            .assign_input(
                self.ready(NOTE).await,
                vec![WorkAction::Supplement { work_id, version }],
            )
            .await
    }

    async fn read(&self, event: &LoggedEvent) -> Result<AcceptedInput, SuperAgentError> {
        let input = event.decode::<SuperAgentInputAccepted>().unwrap().unwrap();
        self.intake
            .read_accepted_input(event.reference, &input)
            .await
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
    let receipt = db.create().await;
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
        .work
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
        a.intake.accept(key, NOTE.into()),
        b.intake.accept(key, NOTE.into())
    );
    let receipt = first.unwrap();
    assert_eq!(second.unwrap(), receipt);
    let events = a.history().await;
    assert_eq!(events.len(), 1);
    let original = events[0]
        .decode::<SuperAgentInputAccepted>()
        .unwrap()
        .unwrap();
    assert_eq!(events[0].reference.id, receipt.receipt_id);
    assert_eq!(original.client_event_id, key.to_string());
    assert_eq!(original.owner, OWNER);
    assert_eq!(
        original.super_agent_session_id,
        *a.intake.super_agent_session_id()
    );
    assert!(receipt.work_ids.is_empty());
    assert_eq!(
        a.intake.routing(receipt.receipt_id).await.unwrap(),
        Routing::AwaitingEcho
    );
    assert!(
        a.intake
            .pending_inputs(EventPosition::default(), 1)
            .await
            .unwrap()
            .is_empty()
    );
    let usage = a.intake.material_usage().await.unwrap();
    assert_eq!(usage.count - usage.unreferenced_count, 1);
    assert_eq!(usage.bytes - usage.unreferenced_bytes, NOTE.len() as u64);
    drop((a, b));
    let cold = Fixture::open(&path).await;
    assert_eq!(cold.intake.accept(key, NOTE.into()).await.unwrap(), receipt);
    assert_eq!(
        cold.intake
            .receipt(receipt.receipt_id)
            .await
            .unwrap()
            .receipt,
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
    assert_eq!(cold.history().await, events);
    assert_eq!(cold.intake.material_usage().await.unwrap(), usage);

    let conn = Connection::open(&path).unwrap();
    let (payload, token): (String,String) = conn.query_row(
        "SELECT (SELECT group_concat(payload) FROM event_log),read_token FROM blobs WHERE uploader_identity LIKE ?1",
        [format!("%:{}:%",original.material_id)], |row| Ok((row.get(0)?,row.get(1)?))).unwrap();
    for forbidden in [NOTE, &token, "sha256:", "blob_id", "/v1/blobs/"] {
        assert!(!payload.contains(forbidden));
    }
    let stored: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(
        stored,
        serde_json::json!({
            "receipt_id": receipt.receipt_id,
            "client_event_id": key,
            "owner": OWNER,
            "super_agent_session_id": cold.intake.super_agent_session_id(),
            "material_id": original.material_id,
            "content_digest": original.content_digest,
        })
    );
    assert_eq!(SuperAgentInputAccepted::VERSION, 1);
    let input = cold.echo(&receipt).await;
    let receipt = cold
        .intake
        .assign_input(input, vec![create_work()])
        .await
        .unwrap();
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
async fn conflicting_submissions_cannot_replace_the_winner() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let a = Fixture::open(&path).await;
    let b = Fixture::open(&path).await;
    let key = Uuid::new_v4();
    let (first, second) = tokio::join!(
        a.intake.accept(key, "first".into()),
        b.intake.accept(key, "second".into())
    );
    let (receipt, text) = match (first, second) {
        (Ok(winner), Err(SuperAgentError::InputConflict)) => (winner, "first"),
        (Err(SuperAgentError::InputConflict), Ok(winner)) => (winner, "second"),
        other => panic!("unexpected race outcome {other:?}"),
    };
    assert_eq!(a.history().await.len(), 1);
    assert_eq!(a.read(&a.history().await[0]).await.unwrap().text, text);
    assert_eq!(a.intake.accept(key, text.into()).await.unwrap(), receipt);
    let key = Uuid::new_v4();
    let (one, two) = tokio::join!(
        a.intake.accept(key, text.into()),
        b.intake.accept(key, text.into())
    );
    assert_eq!(one.unwrap(), two.unwrap());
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
        "CREATE TRIGGER reject_acceptance BEFORE INSERT ON event_log WHEN NEW.kind='{}' BEGIN SELECT RAISE(ABORT,'test failure'); END;",
        SuperAgentInputAccepted::KIND
    )).unwrap();
    let key = Uuid::new_v4();
    assert!(matches!(
        db.intake.accept(key, NOTE.into()).await,
        Err(SuperAgentError::Storage(_))
    ));
    assert!(db.history().await.is_empty());
    assert!(db.intake.page(None, 10).await.unwrap().items.is_empty());
    assert_eq!(
        db.intake.material_usage().await.unwrap().unreferenced_bytes,
        NOTE.len() as u64
    );
    conn.execute_batch("DROP TRIGGER reject_acceptance")
        .unwrap();
    let receipt = db.intake.accept(key, NOTE.into()).await.unwrap();
    assert_eq!(db.intake.accept(key, NOTE.into()).await.unwrap(), receipt);
    assert!(matches!(
        db.intake.accept(Uuid::new_v4(), "X".into()).await,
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

    let receipt = db.create().await;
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
        db.intake.accept(key, NOTE.into()).await,
        Err(SuperAgentError::Storage(_))
    ));
    assert!(db.history().await.is_empty());
    assert!(db.intake.page(None, 1).await.unwrap().items.is_empty());
    assert_eq!(
        db.intake.material_usage().await.unwrap().unreferenced_count,
        1
    );
    std::fs::remove_dir(&file).unwrap();
    let receipt = db.intake.accept(key, NOTE.into()).await.unwrap();
    assert_eq!(db.intake.accept(key, NOTE.into()).await.unwrap(), receipt);
    assert_eq!(db.read(&db.history().await[0]).await.unwrap().text, NOTE);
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
    nested.create().await;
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
    parent.create().await;
    for db in [&parent, &nested] {
        let usage = db.intake.material_usage().await.unwrap();
        assert_eq!((usage.count, usage.bytes), (1, NOTE.len() as u64));
        assert_eq!((usage.unreferenced_count, usage.unreferenced_bytes), (0, 0));
        assert!(matches!(
            db.intake.accept(Uuid::new_v4(), NOTE.into()).await,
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
    let pending = db.intake.accept(key, NOTE.into()).await.unwrap();
    let a = db
        .intake
        .assign_input(db.echo(&pending).await, vec![create_work()])
        .await
        .unwrap();
    let b = db.create().await;
    let other = foreign.intake.accept(key, NOTE.into()).await.unwrap();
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
    let foreign_echo = foreign.echo(&other).await;
    assert!(matches!(
        foreign
            .intake
            .assign_input(
                foreign_echo,
                vec![WorkAction::Supplement {
                    work_id: a.work_ids[0],
                    version: 1
                }]
            )
            .await,
        Err(SuperAgentError::NotFound)
    ));
    assert!(matches!(
        db.intake.read_pending(foreign_echo).await,
        Err(SuperAgentError::NotFound)
    ));
    let claim = db.claim(a.work_ids[0]).await;
    let extra = db.supplement(a.work_ids[0]).await.unwrap();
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
        db.supplement(a.work_ids[0]).await,
        Err(SuperAgentError::Grant(GrantError::Denied(
            GrantDenial::Revoked
        )))
    ));
    assert_eq!(db.intake.accept(key, NOTE.into()).await.unwrap(), a);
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
    let id = WorkId::new();
    db.intake
        .assign_input(
            db.ready(NOTE).await,
            vec![WorkAction::Create {
                work_id: id,
                access: Some(WorkAccess::MaterialsOnly),
            }],
        )
        .await
        .unwrap();
    let first = db.claim(id).await;
    for _ in 0..64 {
        db.supplement(id).await.unwrap();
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
    let version = db.manager.snapshot(id).await.unwrap().version;
    let input = db.ready("verified in the ledger").await;
    let evidence = EffectEvidence::ConfirmedApplied;
    for invalid in [
        WorkAction::Supplement {
            work_id: id,
            version,
        },
        WorkAction::Answer {
            work_id: id,
            version,
            question_id: question,
        },
    ] {
        assert!(matches!(
            db.intake.assign_input(input, vec![invalid]).await,
            Err(SuperAgentError::InvalidInput)
        ));
    }
    assert!(matches!(
        db.intake
            .confirm_effect(input, id, version, AttemptId::new(), evidence)
            .await,
        Err(SuperAgentError::InvalidInput)
    ));
    let (a, b) = tokio::join!(
        db.intake
            .confirm_effect(input, id, version, question, evidence),
        other
            .intake
            .confirm_effect(input, id, version, question, evidence),
    );
    let receipt = a.unwrap();
    assert_eq!(b.unwrap(), receipt);
    assert!(matches!(
        db.intake
            .confirm_effect(db.ready(NOTE).await, id, version, question, evidence)
            .await,
        Err(SuperAgentError::Conflict)
    ));
    assert!(matches!(
        db.intake
            .confirm_effect(
                input,
                id,
                version,
                question,
                EffectEvidence::ConfirmedNotApplied
            )
            .await,
        Err(SuperAgentError::DecisionConflict)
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
    let first = a.ready(NOTE).await;
    let second = b.ready(NOTE).await;
    let (one, two) = tokio::join!(
        a.intake.assign_input(first, vec![create_work()]),
        b.intake.assign_input(second, vec![create_work()])
    );
    let id = match (one, two) {
        (Ok(receipt), Err(SuperAgentError::Full)) | (Err(SuperAgentError::Full), Ok(receipt)) => {
            receipt.work_ids[0]
        }
        other => panic!("open work race: {other:?}"),
    };
    a.supplement(id).await.unwrap();
    assert!(matches!(b.supplement(id).await, Err(SuperAgentError::Full)));
    assert_eq!(b.intake.work(id).await.unwrap().input_seq, 2);
    assert!(
        b.manager
            .stop(id, OWNER, Utc::now())
            .await
            .unwrap()
            .is_none()
    );
    let next = a.create().await;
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
    let accepted = db.intake.accept(key, NOTE.into()).await.unwrap();
    drop(db);

    let db = Fixture::open(&path).await;
    let id = accepted.receipt_id;
    let progress = db.intake.receipt(id).await.unwrap();
    assert_eq!(progress.state, InputState::Pending);
    let pending = progress.receipt;
    assert!(pending.work_ids.is_empty() && progress.work.is_empty());
    assert_eq!(db.intake.accept(key, NOTE.into()).await.unwrap(), pending);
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
    assert_eq!(accepted.client_event_id, key.to_string());

    let mut ids = [WorkId::new(), WorkId::new()];
    ids.sort_by(|a, b| b.cmp(a));
    let actions = ids
        .map(|work_id| WorkAction::Create {
            work_id,
            access: None,
        })
        .to_vec();
    for work_id in ids {
        assert!(db.intake.read_input(work_id, id).await.unwrap().is_none());
    }
    let echo = db.echo(&pending).await;
    let assigned = db.intake.assign_input(echo, actions.clone()).await.unwrap();
    drop(db);
    let db = Fixture::open(&path).await;
    assert_eq!(
        db.intake.assign_input(echo, actions).await.unwrap(),
        assigned
    );
    assert!(
        db.intake
            .pending_inputs(EventPosition::default(), 1)
            .await
            .unwrap()
            .is_empty()
    );
    for work_id in ids {
        db.claim(work_id).await;
        assert_eq!(
            db.intake.read_input(work_id, id).await.unwrap().as_deref(),
            Some(NOTE)
        );
    }
    let progress = db.intake.receipt(id).await.unwrap();
    assert_eq!(progress.state, InputState::Assigned);
    assert_eq!(progress.receipt, assigned);
    let work = progress.work;
    assert_eq!(assigned.receipt_id, pending.receipt_id);
    assert_eq!(assigned.work_ids, ids);
    assert_eq!(work.iter().map(|w| w.work_id).collect::<Vec<_>>(), ids);
    assert_eq!(db.intake.accept(key, NOTE.into()).await.unwrap(), assigned);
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
async fn session_reader_requires_the_original_fact_and_decided_input_cannot_be_reassigned() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    let a = db.create().await.work_ids[0];
    let b = db.create().await.work_ids[0];
    let follow = db.supplement(a).await.unwrap();
    let restricted = db
        .intake
        .assign_input(
            db.ready(NOTE).await,
            vec![WorkAction::Create {
                work_id: WorkId::new(),
                access: Some(WorkAccess::MaterialsOnly),
            }],
        )
        .await
        .unwrap();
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
        let accepted = intake.accept(key, NOTE.into()).await.unwrap();
        let input = db.echo(&accepted).await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let result = intake.assign_input(input, vec![create_work()]).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        if revoke {
            assert!(matches!(
                result,
                Err(SuperAgentError::Grant(GrantError::Denied(
                    GrantDenial::Revoked
                )))
            ));
            assert_eq!(
                db.intake.routing(accepted.receipt_id).await.unwrap(),
                Routing::Ready(input)
            );
            assert_eq!(intake.material_usage().await.unwrap().unreferenced_count, 0);
        } else {
            let receipt = result.unwrap();
            assert_eq!(receipt.work_ids, [*first_id.get().unwrap()]);
            let same = intake.accept(key, NOTE.into()).await.unwrap();
            assert_eq!(same, receipt);
            assert_eq!(calls.load(Ordering::SeqCst), 2);
        }
    }
}

#[tokio::test]
async fn session_address_only_depends_on_the_trusted_instance_and_owner_scope() {
    let dir = tempdir().unwrap();
    let db = Fixture::open(&dir.path().join("db")).await;
    let receipt = db.create().await;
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
        let id = db.create().await.work_ids[0];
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
        db.intake
            .confirm_effect(
                db.ready(NOTE).await,
                id,
                db.manager.snapshot(id).await.unwrap().version,
                first.attempt.attempt_id,
                evidence,
            )
            .await
            .unwrap();
        drop(db);
        let cold = Fixture::open(&path).await;
        cold.supplement(id).await.unwrap();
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
        let id = db.create().await.work_ids[0];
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

#[tokio::test]
async fn pending_pages_revisit_late_echoes_and_skip_notices_and_durable_decisions() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Fixture::open(&path).await;
    let start = EventPosition::default();
    let late = db
        .intake
        .accept(Uuid::new_v4(), "late".into())
        .await
        .unwrap();
    let reference = db.history().await[0].reference;
    let forged = EchoedInput {
        source: reference,
        ordinal: 0,
    };
    assert!(db.intake.read_pending(forged).await.is_err());
    assert!(
        db.intake
            .handle_input(forged, HandledAs::Reply)
            .await
            .is_err()
    );
    assert!(
        db.intake
            .assign_input(forged, vec![create_work()])
            .await
            .is_err()
    );
    let first = db.ready("first").await;
    let work = db.create().await.work_ids[0];
    let request = db.claim(work).await;
    assert!(
        db.manager
            .assign(work, late.receipt_id, Utc::now())
            .await
            .is_err()
    );
    assert!(
        db.intake
            .read_input(work, late.receipt_id)
            .await
            .unwrap()
            .is_none()
    );
    db.manager
        .settle(
            work,
            request.attempt,
            Execution::InvalidReport,
            &db.grant,
            Utc::now(),
        )
        .await
        .unwrap();
    assert!(
        db.history()
            .await
            .last()
            .unwrap()
            .decode::<NotificationRequested>()
            .unwrap()
            .is_some()
    );
    let second = db.ready("second").await;
    assert_eq!(db.intake.pending_inputs(start, 1).await.unwrap(), [first]);
    assert_eq!(
        db.intake
            .pending_inputs(first.source.position, 1)
            .await
            .unwrap(),
        [second]
    );
    assert!(
        db.intake
            .pending_inputs(second.source.position, 1)
            .await
            .unwrap()
            .is_empty()
    );
    for size in [0, MAX_PAGE_SIZE + 1] {
        assert!(matches!(
            db.intake.pending_inputs(start, size).await,
            Err(SuperAgentError::InvalidRequest)
        ));
    }
    let late = db.echo(&late).await;
    assert!(late.ordinal > second.ordinal);
    assert!(late.source.position < first.source.position);
    let before = db.history().await;
    for _ in 0..2 {
        assert_eq!(
            db.intake.pending_inputs(start, 3).await.unwrap(),
            [late, first, second]
        );
        assert_eq!(db.intake.read_pending(late).await.unwrap().text, "late");
    }
    assert_eq!(db.history().await, before);
    assert!(
        db.intake
            .read_pending(EchoedInput {
                ordinal: first.ordinal,
                ..late
            })
            .await
            .is_err()
    );
    let other = Fixture::open(&path).await;
    let (one, two) = tokio::join!(
        db.intake.handle_input(first, HandledAs::Reply),
        other.intake.handle_input(first, HandledAs::Reply),
    );
    assert_eq!(one.unwrap(), two.unwrap());
    db.intake
        .handle_input(second, HandledAs::Clarification)
        .await
        .unwrap();
    drop((db, other));

    let cold = Fixture::open(&path).await;
    let before = cold.history().await;
    for (input, outcome) in [
        (first, HandledAs::Reply),
        (second, HandledAs::Clarification),
    ] {
        let id = input.source.id;
        let progress = cold.intake.receipt(id).await.unwrap();
        assert_eq!(progress.state, InputState::Handled);
        assert!(progress.work.is_empty() && progress.receipt.work_ids.is_empty());
        let Routing::Decided(decision) = cold.intake.routing(id).await.unwrap() else {
            panic!()
        };
        assert_eq!(decision.disposition, InputDisposition::Handled(outcome));
        assert_eq!(decision.ordinal, input.ordinal);
        let facts: Vec<_> = before.iter().filter(|e| e.cause == Some(id)).collect();
        assert_eq!(facts.len(), 1);
        assert_eq!(
            facts[0]
                .decode::<SuperAgentInputDecided>()
                .unwrap()
                .unwrap(),
            decision
        );
        assert!(cold.intake.read_pending(input).await.is_err());
        cold.intake.handle_input(input, outcome).await.unwrap();
        let mut wrong_position = input;
        wrong_position.source.position.0 += 1;
        assert!(matches!(
            cold.intake.handle_input(wrong_position, outcome).await,
            Err(SuperAgentError::InvalidInput)
        ));
        assert!(matches!(
            cold.intake.assign_input(input, vec![create_work()]).await,
            Err(SuperAgentError::DecisionConflict)
        ));
    }
    assert!(matches!(
        cold.intake
            .handle_input(first, HandledAs::Clarification)
            .await,
        Err(SuperAgentError::DecisionConflict)
    ));
    assert_eq!(cold.intake.pending_inputs(start, 10).await.unwrap(), [late]);
    assert_eq!(cold.history().await, before);
}

#[tokio::test]
async fn decision_and_all_assignments_commit_once_or_roll_back_together() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Fixture::open(&path).await;
    let other = Fixture::open(&path).await;
    let id = db.create().await.work_ids[0];
    let echo = db.ready(NOTE).await;
    let existing = db.manager.snapshot(id).await.unwrap();
    let new = create_work();
    let supplement = WorkAction::Supplement {
        work_id: id,
        version: existing.version,
    };
    let actions = vec![new, supplement];
    for invalid in [
        vec![],
        vec![new, new],
        vec![
            new,
            WorkAction::Supplement {
                work_id: id,
                version: existing.version + 1,
            },
        ],
    ] {
        assert!(db.intake.assign_input(echo, invalid).await.is_err());
    }
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(&format!(
        "CREATE TRIGGER reject_decision BEFORE INSERT ON event_log WHEN NEW.kind='{}' BEGIN SELECT RAISE(ABORT,'decision failed'); END;",
        SuperAgentInputDecided::KIND
    )).unwrap();
    let before = db.history().await;
    assert!(matches!(
        db.intake.assign_input(echo, actions.clone()).await,
        Err(SuperAgentError::Storage(_))
    ));
    assert_eq!(db.history().await, before);
    assert_eq!(db.manager.snapshot(id).await.unwrap(), existing);
    assert!(db.manager.snapshot(new.work_id()).await.is_err());
    assert_eq!(
        db.intake.routing(echo.source.id).await.unwrap(),
        Routing::Ready(echo)
    );
    conn.execute_batch("DROP TRIGGER reject_decision").unwrap();
    let (a, b) = tokio::join!(
        db.intake.assign_input(echo, actions.clone()),
        other.intake.assign_input(echo, actions.clone())
    );
    assert_eq!(a.unwrap(), b.unwrap());
    assert_eq!(db.manager.snapshot(id).await.unwrap().input_seq, 2);
    let assigned: Vec<_> = db
        .history()
        .await
        .into_iter()
        .filter(|e| e.cause == Some(echo.source.id))
        .filter_map(|e| e.decode::<WorkInputAssigned>().unwrap())
        .map(|fact| (fact.work_id, fact.input_seq))
        .collect();
    assert_eq!(assigned, [(new.work_id(), 1), (id, 2)]);
    assert!(matches!(
        db.intake.assign_input(echo, vec![supplement, new]).await,
        Err(SuperAgentError::DecisionConflict)
    ));
    assert!(matches!(
        db.intake.handle_input(echo, HandledAs::Reply).await,
        Err(SuperAgentError::DecisionConflict)
    ));
}
