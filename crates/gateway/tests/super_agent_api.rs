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
use baybo_model::{AgentProfileId, AttemptId, ChannelType, WorkId};
use baybo_store::work::intake::SuperAgentInputAccepted;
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
    wakes: Arc<Mutex<usize>>,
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
    json!({"client_event_id":Uuid::new_v4(),"intent":"new","content":"Review the release notes."})
}

fn id(receipt: &Value) -> WorkId {
    receipt["work_ids"][0].as_str().unwrap().parse().unwrap()
}

impl Fixture {
    async fn new() -> Self {
        Self::with_attempt_limit(NonZeroU32::new(5).unwrap()).await
    }

    async fn with_attempt_limit(attempt_limit: NonZeroU32) -> Self {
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
        let wakes = Arc::new(Mutex::new(0));
        let stops = Arc::new(Mutex::new(Vec::new()));
        let intake = Intake::from_config(IntakeConfig {
            manager: manager.clone(),
            owner: OWNER_USER_ID.into(),
            workspace: gateway.deps.workspace_paths.root().to_owned(),
            current_grant: {
                let policy = policy.clone();
                Arc::new(move |_| policy.read().clone().ok_or(GrantError::Unavailable))
            },
            limits: IntakeLimits {
                open_work: 3,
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
            wake: {
                let wakes = wakes.clone();
                Arc::new(move || *wakes.lock() += 1)
            },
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
            wakes,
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
        json!({"intent":"new","client_event_id":"invalid","content":"bad key"}),
        json!({"intent":"new","client_event_id":Uuid::nil(),"content":"nil key"}),
        json!({"intent":"auto","client_event_id":KEY,"content":"unspecified"}),
        json!({"intent":"answer","client_event_id":KEY,"content":"ok","target":{"work_id":WorkId::new()}}),
        json!({"intent":"follow_up","client_event_id":KEY,"content":"ok","target":{"work_id":WorkId::new()},"restrictions":{"access":"inherit"}}),
        json!({"intent":"new","client_event_id":KEY,"content":"empty","restrictions":{"access":"read_only","revision":2}}),
        json!({"intent":"new","client_event_id":KEY,"content":"   "}),
    ] {
        db.post(body, StatusCode::BAD_REQUEST).await;
    }
    for len in [MAX_TEXT_BYTES + 1, 3 * MAX_TEXT_BYTES] {
        let mut body = new_input();
        body["content"] = json!("a".repeat(len));
        db.post(body, StatusCode::PAYLOAD_TOO_LARGE).await;
    }
    db.post(json!({"intent":"follow_up","client_event_id":KEY,"content":"detail","target":{"work_id":WorkId::new()}}),StatusCode::NOT_FOUND).await;
    for path in [
        "/work?owner=foreign",
        "/work?limit=0",
        "/work?limit=101",
        "/work?cursor=invalid",
    ] {
        send(&db.router, path, None, false, StatusCode::BAD_REQUEST).await;
    }
    assert_eq!(db.intake.material_usage().await.unwrap().count, 0);
    assert_eq!(*db.wakes.lock(), 0);
}

#[tokio::test]
async fn web_device_retry_links_one_accepted_input_and_shared_session() {
    let db = Fixture::new().await;
    let body = json!({"client_event_id":KEY,"intent":"new","content":"Review the release notes.","restrictions":{"access":"materials_only"}});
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
    let work = id(&receipt);
    assert_eq!(*db.wakes.lock(), 1);
    assert_eq!(receipt["state"], "accepted");
    let mut changed = body.clone();
    changed["restrictions"]["access"] = json!("inherit");
    db.post(changed, StatusCode::CONFLICT).await;
    let saved = db
        .get(&format!(
            "/inputs/{}",
            receipt["receipt_id"].as_str().unwrap()
        ))
        .await;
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
    assert_eq!(list["items"].as_array().unwrap().len(), 2);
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
    assert_eq!(db.post(body, StatusCode::ACCEPTED).await, receipt);
    assert_eq!(*db.wakes.lock(), 2);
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
    let mut body =
        json!({"client_event_id": original, "intent":"new", "content":"Review these notes"});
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
    assert_eq!(*db.wakes.lock(), 1);
    assert_eq!(db.intake.material_usage().await.unwrap().count, 1);
    let saved = db
        .gateway
        .deps
        .stores
        .work
        .accepted(db.intake.scope(), KEY.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.client_event_id, original);
    assert_eq!(receipt["receipt_id"], json!(saved.receipt_id));
}

#[tokio::test]
async fn last_running_attempt_rejects_follow_up_without_losing_its_result() {
    let db = Fixture::with_attempt_limit(NonZeroU32::MIN).await;
    let body = new_input();
    let receipt = db.post(body.clone(), StatusCode::ACCEPTED).await;
    let work = id(&receipt);
    let request = db.claim(work).await;
    let before = db.manager.snapshot(work).await.unwrap();
    assert_eq!(before.remaining, 0);
    let follow = json!({"intent":"follow_up","client_event_id":KEY,"content":"more","target":{"work_id":work}});
    db.post(follow, StatusCode::CONFLICT).await;
    assert_eq!(db.post(body, StatusCode::ACCEPTED).await, receipt);
    assert_eq!(db.manager.snapshot(work).await.unwrap(), before);
    assert_eq!(*db.wakes.lock(), 1);
    assert_eq!(db.intake.material_usage().await.unwrap().count, 1);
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
    let a = id(&db.post(new_input(), StatusCode::ACCEPTED).await);
    let first = db.claim(a).await;
    let b = id(&db.post(new_input(), StatusCode::ACCEPTED).await);
    let second = db.claim(b).await;
    let c = id(&db.post(new_input(), StatusCode::ACCEPTED).await);
    let live = db.policy.read().clone().unwrap();
    assert!(
        db.manager
            .claim(c, &live, Utc::now())
            .await
            .unwrap()
            .is_none()
    );
    db.post(new_input(), StatusCode::TOO_MANY_REQUESTS).await;
    assert_eq!(db.cancel(c).await["progress"]["state"], "cancelled");
    assert_eq!(
        db.cancel(c).await["progress"]["needs_effect_verification"],
        false
    );
    let follow =
        json!({"intent":"follow_up","client_event_id":KEY,"content":"more","target":{"work_id":a}});
    let added = db.post(follow.clone(), StatusCode::ACCEPTED).await;
    assert_eq!(db.post(follow, StatusCode::ACCEPTED).await, added);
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
    let mut answer = json!({"intent":"answer","client_event_id":Uuid::new_v4(),"content":"reply","target":{"work_id":b,"question_id":AttemptId::new()}});
    db.post(answer.clone(), StatusCode::CONFLICT).await;
    answer["target"]["question_id"] = json!(second.attempt.attempt_id);
    let ack = db.post(answer.clone(), StatusCode::ACCEPTED).await;
    assert_eq!(db.post(answer, StatusCode::ACCEPTED).await, ack);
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
        let work = id(&receipt);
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
        let expected = if change == "missing" {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::FORBIDDEN
        };
        db.post(new_input(), expected).await;
    }
    let mut limited = valid;
    limited.agent.access = WorkAccess::ReadOnly;
    *db.policy.write() = Some(limited);
    let mut request = new_input();
    request["restrictions"] = json!({"access":"inherit"});
    db.post(request, StatusCode::FORBIDDEN).await;
    assert_eq!(db.intake.material_usage().await.unwrap().count, 0);
    let work = id(&db.post(new_input(), StatusCode::ACCEPTED).await);
    assert_eq!(
        db.get(&format!("/work/{work}")).await["access"],
        "read_only"
    );
}

#[tokio::test(start_paused = true)]
async fn stop_timeout_and_lost_ack_report_only_committed_outcomes() {
    let mut db = Fixture::new().await;
    let id = id(&db.post(new_input(), StatusCode::ACCEPTED).await);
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
    use baybo_store::work::intake::{InputCommit, content_digest};

    let db = Fixture::new().await;
    let text = "one message, two tasks";
    let input = SuperAgentInputAccepted {
        receipt_id: baybo_model::EventId::new(),
        client_event_id: Uuid::new_v4().to_string(),
        owner: OWNER_USER_ID.into(),
        super_agent_session_id: db.intake.super_agent_session_id().clone(),
        intent: InputIntent::New { access: None },
        material_id: Uuid::new_v4(),
        content_digest: content_digest(text),
    };
    let store = &db.gateway.deps.stores.work;
    let scope = db.intake.scope();
    assert!(matches!(
        store
            .stage_input(scope, &input, text.into(), 0, DEFAULT_LIMITS)
            .await
            .unwrap(),
        InputCommit::Saved
    ));
    assert!(matches!(
        store
            .accept(scope, &input, vec![], DEFAULT_LIMITS, Utc::now())
            .await
            .unwrap(),
        InputCommit::Saved
    ));
    let path = format!("/inputs/{}", input.receipt_id);
    let pending = db.get(&path).await;
    assert_eq!(
        pending,
        json!({
            "receipt_id": input.receipt_id,
            "super_agent_session_id": input.super_agent_session_id,
            "state": "pending",
            "work_ids": [],
            "work": []
        })
    );
    let mut ids = [
        id(&db.post(new_input(), StatusCode::ACCEPTED).await),
        id(&db.post(new_input(), StatusCode::ACCEPTED).await),
    ];
    ids.sort_by(|a, b| b.cmp(a));
    for work in ids {
        assert_eq!(
            db.manager
                .assign(work, input.receipt_id, Utc::now())
                .await
                .unwrap(),
            2
        );
    }
    let assigned = db.get(&path).await;
    assert_eq!(assigned["state"], "assigned");
    assert_eq!(assigned["work_ids"], json!(ids));
    assert_eq!(assigned["work"][0]["work_id"], json!(ids[0]));
    assert_eq!(assigned["work"][1]["work_id"], json!(ids[1]));
    let retry = db
        .post(
            json!({"client_event_id": input.client_event_id, "intent": "new", "content": text}),
            StatusCode::ACCEPTED,
        )
        .await;
    assert_eq!(retry["receipt_id"], pending["receipt_id"]);
    assert_eq!(retry["work_ids"], assigned["work_ids"]);
    assert_eq!(*db.wakes.lock(), 2);
    assert_eq!(db.get(&path).await, assigned);
}
