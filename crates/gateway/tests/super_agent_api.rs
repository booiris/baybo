use std::{num::NonZeroU32, sync::Arc};

use axum::{
    Router,
    body::{self, Body},
    http::{Request, StatusCode},
};
use baybo_gateway::api::admin::super_agent::SuperAgentApi;
use baybo_gateway::auth::{DEVICE_ID_HEADER, OWNER_USER_ID};
use baybo_gateway::server::build_admin_router_for_tests;
use baybo_gateway::test_support::{TEST_ADMIN_TOKEN, TestGateway, build_test_deps};
use baybo_model::event_log::{EventPosition, EventScope};
use baybo_model::{AgentProfileId, AttemptId, ChannelType, EventId, WorkId};
use baybo_store::work::intake::SuperAgentInputAccepted;
use baybo_super_agent::intake::test_support::{create_work, echo};
use baybo_super_agent::{intake::*, *};
use chrono::Utc;
use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const KEY: &str = "906364a1-cd5d-4039-96eb-412a93533c55";
const INPUT: &str = "/inputs";

struct Fixture {
    gateway: TestGateway,
    router: Router,
    policy: Arc<RwLock<Option<Grant>>>,
    manager: SuperAgentManager,
    intake: Intake,
    grants: Arc<Mutex<usize>>,
    stops: Arc<Mutex<Vec<WorkId>>>,
}

async fn send(
    router: &Router,
    path: &str,
    data: Option<Value>,
    device: bool,
    expected: StatusCode,
) -> Value {
    let mut req = Request::builder()
        .uri(format!("/v1/super-agent{path}"))
        .header("authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
        .header("content-type", "application/json")
        .method(if data.is_some() { "POST" } else { "GET" });
    if device {
        let key = device_proto::delegation::generate_signing_key();
        req = req.header(
            DEVICE_ID_HEADER,
            device_proto::delegation::device_id_for(&key.verifying_key()),
        );
    }
    let req = req
        .body(match data {
            None | Some(Value::Null) => Body::empty(),
            Some(value) => Body::from(serde_json::to_vec(&value).unwrap()),
        })
        .unwrap();
    let response = router.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let bytes = body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        status,
        expected,
        "{path} {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
}

fn new_input() -> Value {
    json!({"client_event_id":Uuid::new_v4(),"content":"Review the release notes."})
}

fn receipt_id(receipt: &Value) -> EventId {
    receipt["receipt_id"].as_str().unwrap().parse().unwrap()
}

impl Fixture {
    async fn new() -> Self {
        Self::with_limits(NonZeroU32::new(5).unwrap(), DEFAULT_LIMITS.materials).await
    }

    async fn with_limits(attempt_limit: NonZeroU32, materials: u32) -> Self {
        let mut gateway = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
        let scope = EventScope(format!("super-agent/{}/{OWNER_USER_ID}", Uuid::new_v4()));
        let manager = SuperAgentManager::new(
            gateway.deps.stores.work.clone(),
            scope,
            NonZeroU32::new(2).unwrap(),
        );
        let policy = Arc::new(RwLock::new(Some(Grant {
            agent: AgentGrant {
                owner: OWNER_USER_ID.into(),
                profile: AgentProfileId::builtin(),
                channel: ChannelType::owner(),
                workspace: gateway.deps.workspace_paths.root().to_owned(),
                basis: "ordinary-agent".into(),
                access: WorkAccess::Inherit,
            },
            revision: 8,
            expires_at: Utc::now() + chrono::Duration::hours(1),
            project_run: None,
            private_draft: false,
        })));
        let grants = Arc::new(Mutex::new(0));
        let stops = Arc::new(Mutex::new(Vec::new()));
        let intake = Intake::from_config(IntakeConfig {
            manager: manager.clone(),
            owner: OWNER_USER_ID.into(),
            workspace: gateway.deps.workspace_paths.root().to_owned(),
            current_grant: {
                let policy = policy.clone();
                let grants = grants.clone();
                Arc::new(move |_| {
                    *grants.lock() += 1;
                    policy.read().clone().ok_or(GrantError::Unavailable)
                })
            },
            limits: IntakeLimits {
                open_work: 3,
                materials,
                ..DEFAULT_LIMITS
            },
            attempt_limit,
            calls_per_attempt: NonZeroU32::new(8).unwrap(),
            retry_limit: 1,
        })
        .unwrap();
        gateway.deps.super_agent = Some(SuperAgentApi {
            intake: intake.clone(),
            dispatch: Arc::new(|_| panic!("unexpected dispatch operation")),
            stop: {
                let manager = manager.clone();
                let stops = stops.clone();
                Arc::new(move |owner, id, timeout| {
                    assert_eq!(owner, OWNER_USER_ID);
                    assert!(!timeout.is_zero());
                    stops.lock().push(id);
                    let manager = manager.clone();
                    Box::pin(async move {
                        manager.stop(id, owner, Utc::now()).await?;
                        Ok(manager.snapshot(id).await?)
                    })
                })
            },
        });
        let router = build_admin_router_for_tests(&gateway.deps);
        Self {
            gateway,
            router,
            policy,
            manager,
            intake,
            grants,
            stops,
        }
    }

    async fn post(&self, data: Value, status: StatusCode) -> Value {
        send(&self.router, INPUT, Some(data), false, status).await
    }

    async fn get(&self, path: &str) -> Value {
        send(&self.router, path, None, false, StatusCode::OK).await
    }

    async fn cancel(&self, id: WorkId) -> Value {
        send(
            &self.router,
            &format!("/work/{id}/cancel"),
            Some(Value::Null),
            false,
            StatusCode::OK,
        )
        .await
    }

    async fn echo(&self, receipt: &Value) -> EchoedInput {
        echo(
            &self.intake,
            &self.gateway.deps.session_manager,
            receipt_id(receipt),
        )
        .await
    }

    async fn create(&self) -> WorkId {
        let receipt = self.post(new_input(), StatusCode::ACCEPTED).await;
        let input = self.echo(&receipt).await;
        self.intake
            .assign_input(input, vec![create_work()])
            .await
            .unwrap()
            .work_ids[0]
    }

    async fn claim(&self, id: WorkId) -> ExecutionRequest {
        let grant = self.policy.read().clone().unwrap();
        self.manager
            .claim(id, &grant, Utc::now())
            .await
            .unwrap()
            .unwrap()
    }
}

#[tokio::test]
async fn disabled_missing_identity_and_forged_fields_fail_closed() {
    let gateway = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
    let router = build_admin_router_for_tests(&gateway.deps);
    send(
        &router,
        INPUT,
        Some(new_input()),
        false,
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    let db = Fixture::new().await;
    let unauthenticated = Request::builder()
        .method("POST")
        .uri("/v1/super-agent/inputs")
        .header("content-type", "application/json")
        .body(Body::from(new_input().to_string()))
        .unwrap();
    assert_eq!(
        db.router
            .clone()
            .oneshot(unauthenticated)
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let response = db
        .router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/super-agent/work")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    for field in [
        "owner",
        "instance",
        "home",
        "super_agent_session_id",
        "profile",
        "workspace",
        "revision",
        "blob_id",
        "material_id",
        "reply_to",
        "target",
    ] {
        let mut body = new_input();
        body[field] = json!("foreign");
        let error = db.post(body, StatusCode::BAD_REQUEST).await;
        assert!(!error.to_string().contains("foreign"));
    }
    for body in [
        json!({"client_event_id":"invalid","content":"bad key"}),
        json!([KEY, "positional"]),
        json!({"client_event_id":Uuid::nil(),"content":"nil key"}),
        json!({"client_event_id":KEY,"content":"   "}),
        json!({"client_event_id":KEY}),
        json!({"content":"no key"}),
        json!({"client_event_id":KEY,"content":null}),
        json!({}),
    ] {
        db.post(body, StatusCode::BAD_REQUEST).await;
    }
    let duplicate_key = Request::builder()
        .uri("/v1/super-agent/inputs")
        .method("POST")
        .header("authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
        .header("content-type", "application/json")
        .body(Body::from(format!(
            r#"{{"client_event_id":"{KEY}","content":"a","content":"b"}}"#
        )))
        .unwrap();
    assert_eq!(
        db.router
            .clone()
            .oneshot(duplicate_key)
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    for len in [MAX_TEXT_BYTES + 1, 3 * MAX_TEXT_BYTES] {
        let mut body = new_input();
        body["content"] = json!("a".repeat(len));
        db.post(body, StatusCode::PAYLOAD_TOO_LARGE).await;
    }
    for path in [
        "/work?owner=foreign",
        "/work?limit=0",
        "/work?limit=101",
        "/work?cursor=invalid",
    ] {
        send(&db.router, path, None, false, StatusCode::BAD_REQUEST).await;
    }
    assert_eq!(db.intake.material_usage().await.unwrap().count, 0);
    assert_eq!(*db.grants.lock(), 0);
}

#[tokio::test]
async fn extra_fields_are_rejected_before_replay_and_cannot_change_work() {
    let db = Fixture::new().await;
    let id = db.create().await;
    let existing = db.manager.snapshot(id).await.unwrap();
    let body = new_input();
    let receipt = db.post(body.clone(), StatusCode::ACCEPTED).await;
    let log = db
        .gateway
        .deps
        .stores
        .events
        .replay(db.intake.scope().clone());
    let before = log.head().await.unwrap();
    let usage = db.intake.material_usage().await.unwrap();
    for input in [body, new_input()] {
        for extra in [
            json!({"intent":"new"}),
            json!({"intent":"follow_up"}),
            json!({"intent":"answer"}),
            json!({"intent":"auto"}),
            json!({"intent":null}),
            json!({"intent":"follow_up", "target":{"work_id":id}}),
            json!({"intent":"answer", "target":{"work_id":id,"question_id":AttemptId::new()}}),
            json!({"target":{"work_id":id}}),
            json!({"restrictions":{"access":"read_only"}}),
            json!({"evidence":"confirmed_applied"}),
            json!({"unknown":null}),
        ] {
            let mut invalid = input.clone();
            invalid
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let error = db.post(invalid, StatusCode::BAD_REQUEST).await;
            assert_eq!(error, json!({"error":"invalid super agent request"}));
        }
    }
    assert_eq!(db.manager.snapshot(id).await.unwrap(), existing);
    assert_eq!(log.head().await.unwrap(), before);
    assert_eq!(db.intake.material_usage().await.unwrap(), usage);
    assert_eq!(
        db.intake.routing(receipt_id(&receipt)).await.unwrap(),
        Routing::AwaitingEcho
    );
    assert_eq!(db.get("/work").await["items"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn web_device_retry_links_one_accepted_input_and_shared_session() {
    let db = Fixture::new().await;
    let body = json!({"client_event_id":KEY,"content":"Review the release notes."});
    let address = db.get("/session").await;
    let receipt = db.post(body.clone(), StatusCode::ACCEPTED).await;
    assert_eq!(
        address["super_agent_session_id"],
        db.intake.super_agent_session_id().as_str()
    );
    assert_eq!(
        address["super_agent_session_id"],
        receipt["super_agent_session_id"]
    );
    assert_eq!(
        send(&db.router, "/session", None, true, StatusCode::OK).await,
        address
    );
    let retry = send(
        &db.router,
        INPUT,
        Some(body.clone()),
        true,
        StatusCode::ACCEPTED,
    )
    .await;
    assert_eq!(receipt, retry);
    assert_eq!(receipt["state"], "accepted");
    assert_eq!(receipt["work_ids"], json!([]));
    let mut changed = body.clone();
    changed["content"] = json!("different");
    db.post(changed, StatusCode::CONFLICT).await;
    let path = format!("/inputs/{}", receipt_id(&receipt));
    let pending = db.get(&path).await;
    assert_eq!(pending["state"], "pending");
    assert_eq!(pending["work_ids"], json!([]));
    assert_eq!(pending["work"], json!([]));
    assert_eq!(*db.grants.lock(), 0);
    assert!(
        db.gateway
            .deps
            .turn_lifecycle
            .list(None)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        db.manager
            .candidates(Utc::now(), None)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(db.get("/work").await["items"], json!([]));
    let work = WorkId::new();
    let input = db.echo(&receipt).await;
    db.intake
        .assign_input(
            input,
            vec![WorkAction::Create {
                work_id: work,
                access: Some(WorkAccess::MaterialsOnly),
            }],
        )
        .await
        .unwrap();
    let saved = db.get(&path).await;
    assert_eq!(saved["receipt_id"], receipt["receipt_id"]);
    assert_eq!(
        saved["super_agent_session_id"],
        address["super_agent_session_id"]
    );
    assert_eq!(saved["state"], "assigned");
    assert_eq!(saved["work_ids"], json!([work]));
    assert_eq!(saved["work"][0]["progress"]["state"], "queued");
    assert_eq!(saved["work"][0]["access"], "materials_only");
    let req = db.claim(work).await;
    assert_eq!(req.grant.agent.owner, OWNER_USER_ID);
    assert_eq!(req.grant.agent.channel, ChannelType::owner());
    assert_eq!(req.grant.agent.access, WorkAccess::MaterialsOnly);
    let mut secret = new_input();
    secret["content"] = json!("Confidential test AKIAIOSFODNN7EXAMPLE");
    let second = db.post(secret.clone(), StatusCode::ACCEPTED).await;
    assert_eq!(db.post(secret, StatusCode::ACCEPTED).await, second);
    let list = db.get("/work").await;
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    let public = json!([saved, list, second]).to_string();
    for sensitive in [
        "Review the release notes",
        "Confidential",
        "AKIAIOSFODNN7EXAMPLE",
        "ordinary-agent",
        "revision",
        "material_id",
        "blob_id",
        r#""session_id""#,
        "sha256:",
    ] {
        assert!(!public.contains(sensitive));
    }
    let events = db
        .gateway
        .deps
        .stores
        .events
        .replay(db.intake.scope().clone());
    let events = events
        .read(
            EventPosition::default(),
            events.head().await.unwrap(),
            None,
            32,
        )
        .await
        .unwrap();
    db.policy.write().as_mut().unwrap().expires_at = Utc::now();
    let lookups = *db.grants.lock();
    let replay = db.post(body, StatusCode::ACCEPTED).await;
    assert_eq!(replay["receipt_id"], receipt["receipt_id"]);
    assert_eq!(replay["work_ids"], json!([work]));
    assert_eq!(*db.grants.lock(), lookups);
    assert!(matches!(
        db.intake.read_input(work, req.goal).await,
        Err(SuperAgentError::Grant(GrantError::Denied(
            GrantDenial::Expired
        )))
    ));
    let mut inputs = Vec::new();
    for event in events {
        if let Some(input) = event.decode::<SuperAgentInputAccepted>().unwrap() {
            inputs.push(
                db.intake
                    .read_accepted_input(event.reference, &input)
                    .await
                    .unwrap(),
            );
        }
    }
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0].client_event_id, KEY);
    assert_eq!(inputs[0].owner, OWNER_USER_ID);
    assert_eq!(
        inputs[0].super_agent_session_id.as_str(),
        address["super_agent_session_id"]
    );
    assert_eq!(inputs[0].text, "Review the release notes.");
    assert!(inputs[1].text.contains("REDACTED_SECRET_"));
    assert!(!inputs[1].text.contains("AKIAIOSFODNN7EXAMPLE"));
    eprintln!(
        "client={KEY} receipt={} work={work} attempt={} turn={} super_agent_session_id={}",
        req.goal, req.attempt.attempt_id, req.attempt.turn_id, inputs[0].super_agent_session_id
    );
}

#[tokio::test]
async fn uuid_retries_share_one_receipt_and_keep_the_first_client_spelling() {
    let db = Fixture::new().await;
    let original = KEY.to_uppercase();
    let mut body = json!({"client_event_id": original, "content":"Review these notes"});
    let receipt = send(
        &db.router,
        INPUT,
        Some(body.clone()),
        true,
        StatusCode::ACCEPTED,
    )
    .await;
    body["client_event_id"] = json!(KEY);
    assert_eq!(db.post(body.clone(), StatusCode::ACCEPTED).await, receipt);
    body["content"] = json!("different");
    db.post(body, StatusCode::CONFLICT).await;
    assert_eq!(*db.grants.lock(), 0);
    assert_eq!(db.intake.material_usage().await.unwrap().count, 1);
    let log = db
        .gateway
        .deps
        .stores
        .events
        .replay(db.intake.scope().clone());
    let events = log
        .read(
            EventPosition::default(),
            log.head().await.unwrap(),
            None,
            10,
        )
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    let saved = events[0]
        .decode::<SuperAgentInputAccepted>()
        .unwrap()
        .unwrap();
    assert_eq!(events[0].reference.id, saved.receipt_id);
    assert_eq!(saved.client_event_id, original);
    assert_eq!(receipt["receipt_id"], json!(saved.receipt_id));
    assert!(serde_json::to_value(saved).unwrap().get("intent").is_none());
}

#[tokio::test]
async fn last_running_attempt_rejects_follow_up_without_losing_its_result() {
    let db = Fixture::with_limits(NonZeroU32::MIN, DEFAULT_LIMITS.materials).await;
    let work = db.create().await;
    let request = db.claim(work).await;
    let before = db.manager.snapshot(work).await.unwrap();
    assert_eq!(before.remaining, 0);
    let follow = db.post(new_input(), StatusCode::ACCEPTED).await;
    let input = db.echo(&follow).await;
    assert!(matches!(
        db.intake
            .assign_input(
                input,
                vec![WorkAction::Supplement {
                    work_id: work,
                    version: before.version,
                }]
            )
            .await,
        Err(SuperAgentError::BudgetExhausted)
    ));
    assert_eq!(db.manager.snapshot(work).await.unwrap(), before);
    assert_eq!(
        db.intake.routing(input.source.id).await.unwrap(),
        Routing::Ready(input)
    );
    let ready =
        WorkerOutput::from_proposal(&request, r#"{"outcome":"Ready","body":"Review complete."}"#)
            .unwrap();
    assert_eq!(
        db.manager
            .settle(
                work,
                request.attempt,
                Execution::Report(ready.report),
                &request.grant,
                Utc::now()
            )
            .await
            .unwrap(),
        Settlement::Applied(Decision::Completed)
    );
}

#[tokio::test]
async fn two_full_slots_still_accept_queue_follow_up_answer_and_precise_stop() {
    let db = Fixture::new().await;
    let a = db.create().await;
    let first = db.claim(a).await;
    let b = db.create().await;
    let second = db.claim(b).await;
    let c = db.create().await;
    let live = db.policy.read().clone().unwrap();
    assert!(
        db.manager
            .claim(c, &live, Utc::now())
            .await
            .unwrap()
            .is_none()
    );
    let queued = db.post(new_input(), StatusCode::ACCEPTED).await;
    let input = db.echo(&queued).await;
    assert!(matches!(
        db.intake.assign_input(input, vec![create_work()]).await,
        Err(SuperAgentError::Full)
    ));
    assert_eq!(db.cancel(c).await["progress"]["state"], "cancelled");
    assert_eq!(
        db.cancel(c).await["progress"]["needs_effect_verification"],
        false
    );
    let added = db.post(new_input(), StatusCode::ACCEPTED).await;
    let follow = db.echo(&added).await;
    db.intake
        .assign_input(
            follow,
            vec![WorkAction::Supplement {
                work_id: a,
                version: db.manager.snapshot(a).await.unwrap().version,
            }],
        )
        .await
        .unwrap();
    assert_eq!(db.manager.running_request(a).await.unwrap(), first);
    assert_eq!(db.get(&format!("/work/{a}")).await["input_seq"], 2);

    let ask = WorkerOutput::from_proposal(
        &second,
        r#"{"outcome":"NeedInput","question":"Clarification","body":"Which version should I review?"}"#,
    )
    .unwrap();
    db.manager
        .settle(
            b,
            second.attempt,
            Execution::Report(ask.report),
            &live,
            Utc::now(),
        )
        .await
        .unwrap();
    let question = db.get(&format!("/work/{b}")).await;
    assert_eq!(
        question["progress"]["question"]["question_id"],
        json!(second.attempt.attempt_id)
    );
    let p1 = db.get("/work?limit=1").await;
    let p2 = db
        .get(&format!(
            "/work?cursor={}",
            p1["next_cursor"].as_str().unwrap()
        ))
        .await;
    let mut states: Vec<_> = p1["items"]
        .as_array()
        .unwrap()
        .iter()
        .chain(p2["items"].as_array().unwrap())
        .map(|item| item["progress"]["state"].as_str().unwrap())
        .collect();
    states.sort();
    assert_eq!(states, ["cancelled", "running", "waiting_user"]);
    let ack = db.post(new_input(), StatusCode::ACCEPTED).await;
    let input = db.echo(&ack).await;
    let version = db.manager.snapshot(b).await.unwrap().version;
    let answer = |question_id| WorkAction::Answer {
        work_id: b,
        version,
        question_id,
    };
    assert!(
        db.intake
            .assign_input(input, vec![answer(AttemptId::new())])
            .await
            .is_err()
    );
    db.intake
        .assign_input(input, vec![answer(second.attempt.attempt_id)])
        .await
        .unwrap();
    let resumed = db.claim(b).await;
    assert_eq!(second.grant, resumed.grant);
    assert_eq!(resumed.inputs.len(), 1);
    db.manager.begin_effect(&first).await.unwrap();
    *db.policy.write() = None;
    assert_eq!(db.cancel(a).await["progress"]["state"], "stopping");
    assert_eq!(db.manager.running_request(b).await.unwrap(), resumed);
    assert_eq!(db.stops.lock().as_slice(), &[c, a]);
    assert_eq!(db.get(&format!("/work/{a}")).await["authorized"], false);
    db.manager
        .confirm_exit(a, first.attempt, baybo_turn::TurnIdle::Exited, Utc::now())
        .await
        .unwrap();
    assert_eq!(
        db.cancel(a).await["progress"],
        json!({
            "state": "cancelled", "needs_effect_verification": true,
        })
    );
    *db.policy.write() = Some(live.clone());
    db.manager
        .settle(
            b,
            resumed.attempt,
            Execution::InvalidReport,
            &live,
            Utc::now(),
        )
        .await
        .unwrap();
    assert_eq!(
        db.cancel(b).await["progress"],
        json!({"state":"failed","reason":"invalid_report","needs_effect_verification":false})
    );
    assert_eq!(db.stops.lock().as_slice(), &[c, a]);
}

#[tokio::test]
async fn denied_work_discloses_only_the_need_to_verify_external_changes() {
    let db = Fixture::new().await;
    for effect in [false, true] {
        let receipt = db.post(new_input(), StatusCode::ACCEPTED).await;
        let input = db.echo(&receipt).await;
        let work = db
            .intake
            .assign_input(input, vec![create_work()])
            .await
            .unwrap()
            .work_ids[0];
        let request = db.claim(work).await;
        if effect {
            db.manager.begin_effect(&request).await.unwrap();
        }
        let mut revoked = request.grant.clone();
        revoked.revision += 1;
        db.manager
            .settle(
                work,
                request.attempt,
                Execution::RetrySafe,
                &revoked,
                Utc::now(),
            )
            .await
            .unwrap();
        let item = db.get(&format!("/work/{work}")).await;
        assert_eq!(item["authorized"], false);
        assert_eq!(
            item["progress"],
            json!({
                "state": "failed", "reason": "permission", "needs_effect_verification": effect
            })
        );
        assert!(
            !item
                .to_string()
                .contains(&request.attempt.attempt_id.to_string())
        );
        let saved = db
            .get(&format!(
                "/inputs/{}",
                receipt["receipt_id"].as_str().unwrap()
            ))
            .await;
        assert_eq!(saved["work"][0], item);
        assert_eq!(db.cancel(work).await, item);
        assert!(
            db.get("/work").await["items"]
                .as_array()
                .unwrap()
                .contains(&item)
        );
    }
}

#[tokio::test]
async fn unavailable_policy_is_retryable_and_invalid_grants_are_denied() {
    let db = Fixture::new().await;
    let valid = db.policy.read().clone().unwrap();
    for change in [
        "missing",
        "expired",
        "owner",
        "workspace",
        "channel",
        "basis",
        "revision",
        "deny",
    ] {
        let mut grant = valid.clone();
        match change {
            "expired" => grant.expires_at = Utc::now(),
            "owner" => grant.agent.owner = "other".into(),
            "workspace" => grant.agent.workspace = "/elsewhere".into(),
            "channel" => grant.agent.channel = ChannelType::tui(),
            "basis" => grant.agent.basis.clear(),
            "revision" => grant.revision = 0,
            "deny" => grant.agent.access = WorkAccess::Deny,
            _ => {}
        }
        *db.policy.write() = (change != "missing").then_some(grant);
        let accepted = db.post(new_input(), StatusCode::ACCEPTED).await;
        let echo = db.echo(&accepted).await;
        let result = db.intake.assign_input(echo, vec![create_work()]).await;
        if change == "missing" {
            assert!(matches!(
                result,
                Err(SuperAgentError::Grant(GrantError::Unavailable))
            ));
        } else {
            assert!(matches!(result, Err(SuperAgentError::Denied)));
        }
        assert_eq!(
            db.intake.routing(echo.source.id).await.unwrap(),
            Routing::Ready(echo)
        );
    }
    let mut limited = valid;
    limited.agent.access = WorkAccess::ReadOnly;
    *db.policy.write() = Some(limited);
    let request = db.post(new_input(), StatusCode::ACCEPTED).await;
    let echo = db.echo(&request).await;
    assert!(matches!(
        db.intake
            .assign_input(
                echo,
                vec![WorkAction::Create {
                    work_id: WorkId::new(),
                    access: Some(WorkAccess::Inherit),
                }]
            )
            .await,
        Err(SuperAgentError::Denied)
    ));
    let work = db.create().await;
    assert_eq!(
        db.get(&format!("/work/{work}")).await["access"],
        "read_only"
    );
}

#[tokio::test(start_paused = true)]
async fn stop_timeout_and_lost_ack_report_only_committed_outcomes() {
    let mut db = Fixture::new().await;
    let id = db.create().await;
    let request = db.claim(id).await;
    let api = db.gateway.deps.super_agent.as_mut().unwrap();
    api.stop = Arc::new(|_, _, _| Box::pin(std::future::pending()));
    let router = build_admin_router_for_tests(&db.gateway.deps);
    let path = format!("/work/{id}/cancel");
    send(
        &router,
        &path,
        Some(json!({"owner":"other"})),
        false,
        StatusCode::BAD_REQUEST,
    )
    .await;
    send(
        &router,
        &path,
        Some(Value::Null),
        false,
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert_eq!(db.manager.running_request(id).await.unwrap(), request);
    db.manager
        .stop(id, OWNER_USER_ID, Utc::now())
        .await
        .unwrap();
    let stopping = send(&router, &path, Some(Value::Null), false, StatusCode::OK).await;
    assert_eq!(stopping["progress"]["state"], "stopping");
    assert_eq!(db.manager.candidates(Utc::now(), None).await.unwrap(), [id]);
}

#[tokio::test]
async fn receipt_progress_lists_zero_then_multiple_assignments_in_event_order() {
    let db = Fixture::new().await;
    let body = new_input();
    let (first, retry) = tokio::join!(
        db.post(body.clone(), StatusCode::ACCEPTED),
        db.post(body.clone(), StatusCode::ACCEPTED),
    );
    assert_eq!(first, retry);
    let path = format!("/inputs/{}", receipt_id(&first));
    let pending = db.get(&path).await;
    assert_eq!(
        pending,
        json!({
            "receipt_id": first["receipt_id"], "super_agent_session_id": first["super_agent_session_id"],
            "state": "pending", "work_ids": [], "work": []
        })
    );
    let input = db.echo(&first).await;
    assert_eq!(db.get(&path).await, pending);
    let mut ids = [db.create().await, db.create().await];
    ids.sort_by(|a, b| b.cmp(a));
    db.intake
        .assign_input(
            input,
            ids.map(|work_id| WorkAction::Supplement {
                work_id,
                version: 1,
            })
            .to_vec(),
        )
        .await
        .unwrap();
    let assigned = db.get(&path).await;
    assert_eq!(assigned["state"], "assigned");
    assert_eq!(assigned["work_ids"], json!(ids));
    assert_eq!(assigned["work"][0]["work_id"], json!(ids[0]));
    assert_eq!(assigned["work"][1]["work_id"], json!(ids[1]));
    let retry = db.post(body, StatusCode::ACCEPTED).await;
    assert_eq!(retry["receipt_id"], pending["receipt_id"]);
    assert_eq!(retry["work_ids"], assigned["work_ids"]);
    assert_eq!(db.get(&path).await, assigned);
}

#[tokio::test]
async fn handled_without_work_is_distinct_from_pending_after_echo() {
    let db = Fixture::new().await;
    let body = new_input();
    let receipt = db.post(body.clone(), StatusCode::ACCEPTED).await;
    let input = db.echo(&receipt).await;
    let path = format!("/inputs/{}", input.source.id);
    assert_eq!(db.get(&path).await["state"], "pending");
    db.intake
        .handle_input(input, HandledAs::Clarification)
        .await
        .unwrap();
    let handled = db.get(&path).await;
    assert_eq!(handled["state"], "handled");
    assert_eq!(handled["work_ids"], json!([]));
    assert_eq!(handled["work"], json!([]));
    assert_eq!(db.post(body, StatusCode::ACCEPTED).await, receipt);
    assert_eq!(*db.grants.lock(), 0);
}

#[tokio::test]
async fn material_quota_does_not_block_retrieving_the_original_receipt() {
    let db = Fixture::with_limits(NonZeroU32::MIN, 1).await;
    let input = new_input();
    let receipt = db.post(input.clone(), StatusCode::ACCEPTED).await;
    let error = db.post(new_input(), StatusCode::TOO_MANY_REQUESTS).await;
    assert_eq!(error, json!({"error":"owner intake capacity exhausted"}));
    assert_eq!(db.post(input, StatusCode::ACCEPTED).await, receipt);
    assert_eq!(db.intake.material_usage().await.unwrap().count, 1);
    assert_eq!(*db.grants.lock(), 0);
}

#[test]
fn input_schema_requires_exactly_two_named_fields() {
    let (_, spec) = baybo_gateway::api::admin::v1_router_and_spec();
    let spec = serde_json::to_value(spec).unwrap();
    let input = &spec["components"]["schemas"]["SuperAgentInput"];
    assert_eq!(input["type"], "object");
    assert_eq!(input["additionalProperties"], false);
    assert_eq!(input["required"], json!(["client_event_id", "content"]));
    assert_eq!(input["properties"].as_object().unwrap().len(), 2);
}
