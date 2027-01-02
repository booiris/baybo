//! Decisions come exclusively from the loopback provider, through the production CLI.
use super::*;
use axum::{Json, routing::post};
use gateway::WAIT;
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{sleep, timeout};

pub(super) fn completion(value: Value) -> Json<Value> {
    Json(json!({
        "id":"fixture", "object":"chat.completion","created":1,"model":"gpt-4o-mini",
        "choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant",
            "content":value.to_string()}}]
    }))
}

pub(super) fn route(request: &Value) -> Option<Value> {
    let messages = request["messages"].as_array().unwrap();
    let last = messages.last().unwrap()["content"].as_str()?;
    let context: Value = serde_json::from_str(last).ok()?;
    context.get("input")?;
    assert!(request["tools"].as_array().is_none_or(Vec::is_empty));
    Some(context)
}

fn target(context: &Value, name: &str) -> Value {
    context["work"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["goal"].as_str().is_some_and(|s| s.contains(name)))
        .unwrap_or_else(|| panic!("missing {name} in {context}"))["target"]
        .clone()
}

type Requests = Arc<Mutex<Vec<Value>>>;

async fn script(root: &Path, decide: impl Fn(&Value) -> Value + Send + Sync + 'static) -> Requests {
    let requests = Requests::default();
    let log = requests.clone();
    let decide = Arc::new(decide);
    configure(
        root,
        Router::new().route(
            "/v1/chat/completions",
            post(move |Json(req): Json<Value>| {
                log.lock().push(req.clone());
                let proposal = match route(&req) {
                    Some(ctx) => decide(&ctx),
                    None => json!({"outcome":"Ready","body":"任务已完成"}),
                };
                async move { completion(proposal) }
            }),
        ),
    )
    .await;
    requests
}

impl Gateway {
    async fn send(&self, text: &str) -> Value {
        self.request(
            INPUTS,
            Some(&json!({"client_event_id":Uuid::new_v4(),"content":text})),
        )
        .await
    }

    async fn routed(&self, receipt: &Value, state: &str) -> Value {
        let path = format!("{INPUTS}/{}", receipt["receipt_id"].as_str().unwrap());
        timeout(WAIT, async {
            loop {
                let row = self.request(&path, None).await;
                if row["state"] != "pending" {
                    assert_eq!(row["state"], state, "{row}");
                    return row;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap()
    }

    async fn transcript(&self, receipt: &Value) -> Value {
        let id = receipt["super_agent_session_id"].as_str().unwrap();
        self.request(&format!("/v1/chat/sessions/{id}/sync"), None)
            .await["rows"]
            .clone()
    }
}

fn database(root: &Path) -> Connection {
    Connection::open(root.join("workspace/state/storage.db")).unwrap()
}

fn replies(db: &Connection) -> u32 {
    count(
        db,
        "SELECT count(*) FROM session_messages WHERE source='super_agent_reply'",
    )
}

const BLOCK_REPLY: &str = r#"CREATE TRIGGER hold_reply BEFORE INSERT ON session_messages
    WHEN NEW.source='super_agent_reply' BEGIN SELECT RAISE(ABORT,'hold reply'); END;"#;

#[tokio::test]
async fn failed_echo_does_not_hide_later_input_or_guess_a_missing_antecedent() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let log = script(root, |ctx| match ctx["input"].as_str().unwrap() {
        "你好" => json!({"kind":"reply","text":"你好呀"}),
        "接着上一条" => {
            json!({"kind":"assign","actions":[{"kind":"create","text":"接着上一条"}]})
        }
        "写周报" => {
            assert!(!ctx.to_string().contains("接着上一条"));
            json!({"kind":"assign","actions":[{"kind":"create","text":"写周报"}]})
        }
        _ => panic!(),
    })
    .await;
    let gateway = Gateway::start(root).await;
    gateway.pause_dispatch(true).await;
    let db = database(root);
    let key = Uuid::new_v4();
    db.execute_batch(&format!("CREATE TRIGGER hold_one BEFORE INSERT ON session_messages WHEN NEW.platform_msg_id='{key}' BEGIN SELECT RAISE(ABORT,'hold one'); END;")).unwrap();
    let first = gateway
        .request(
            INPUTS,
            Some(&json!({"client_event_id":key,"content":"写周报"})),
        )
        .await;
    let follow = gateway.send("接着上一条").await;
    let hello = gateway.send("你好").await;
    gateway.routed(&hello, "handled").await;
    wait_for(|| replies(&db) >= 1).await;
    gateway.pending(&first).await;
    assert_eq!(count(&db, "SELECT count(*) FROM work_items"), 0);
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM session_messages WHERE source='super_agent_input'"
        ),
        2
    );
    db.execute_batch("DROP TRIGGER hold_one").unwrap();
    gateway.routed(&first, "assigned").await;
    gateway.routed(&follow, "handled").await;
    assert_eq!(count(&db, "SELECT count(*) FROM work_items"), 1);
    assert_eq!(log.lock().len(), 3);
    gateway.shutdown().await;
}

#[tokio::test]
async fn committed_reply_survives_both_delivery_windows_and_replay() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let calls = script(root, |ctx| {
        assert_eq!(ctx["input"], "你好，能做什么");
        json!({"kind":"reply","text":"可以帮你整理资料"})
    })
    .await;
    let gateway = Gateway::start(root).await;
    let db = database(root);
    db.execute_batch(BLOCK_REPLY).unwrap();
    let receipt = gateway.send("你好，能做什么").await;
    gateway.routed(&receipt, "handled").await;
    gateway.shutdown().await;
    assert_eq!(replies(&db), 0);
    db.execute_batch(
        r#"DROP TRIGGER hold_reply;
        CREATE TRIGGER hold_ack BEFORE INSERT ON event_checkpoints
        WHEN (SELECT kind FROM event_log WHERE seq=NEW.position)='SuperAgentInputDecided'
        BEGIN SELECT RAISE(ABORT,'lost ack'); END;"#,
    )
    .unwrap();
    let gateway = Gateway::start(root).await;
    wait_for(|| replies(&db) == 1).await;
    let rows = gateway.transcript(&receipt).await;
    snapshot(&db, &rows, 1);
    assert_eq!(rows[1]["text"], "可以帮你整理资料");
    assert_eq!(
        rows[1]["super_agent_session"]["receipt_id"],
        receipt["receipt_id"]
    );
    assert_ne!(
        rows[1]["super_agent_session"]["source_event_id"],
        receipt["receipt_id"]
    );
    gateway.shutdown().await;
    db.execute_batch("DROP TRIGGER hold_ack").unwrap();
    let gateway = Gateway::start(root).await;
    wait_for(|| count(&db,"SELECT count(*) FROM event_checkpoints WHERE consumer='super-agent-session' AND position=(SELECT max(seq) FROM event_log)")==1).await;
    gateway.routed(&receipt, "handled").await;
    assert_eq!(gateway.transcript(&receipt).await, rows);
    gateway.shutdown().await;
    assert_eq!(calls.lock().len(), 1);
    assert_eq!(count(&db, "SELECT count(*) FROM turns"), 1);
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM turns WHERE kind='super_agent_route' AND status_kind='completed'"
        ),
        1
    );
    assert_eq!(count(&db, "SELECT count(*) FROM work_items"), 0);
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM event_log WHERE payload LIKE '%帮你整理%' OR payload LIKE '%你好%'"
        ),
        0
    );
}

fn snapshot(db: &Connection, rows: &Value, expected: usize) {
    let mut query = db
        .prepare(
            r#"SELECT a.event_id, u.ordinal, t.id, d.event_id,
        (SELECT group_concat(e.subject_id, ',') FROM event_log e
            WHERE e.cause_id=a.event_id AND e.kind='WorkInputAssigned'),
        r.ordinal
        FROM event_log a
        JOIN session_messages u ON u.source_event_id=a.event_id
        JOIN event_log d ON d.cause_id=a.event_id AND d.kind='SuperAgentInputDecided'
        JOIN turns t ON t.id=json_extract(d.payload,'$.origin.Route.turn_id')
                    AND t.kind='super_agent_route' AND t.session_id=u.session_id
        LEFT JOIN session_messages r ON r.source_event_id=d.event_id AND r.session_id=u.session_id
        WHERE a.kind='SuperAgentInputAccepted' ORDER BY a.seq"#,
        )
        .unwrap();
    let records = query
        .query_map([], |r| {
            Ok(json!({
                "receipt": r.get::<_, String>(0)?,
                "user": r.get::<_, i64>(1)?,
                "turn": r.get::<_, String>(2)?,
                "decision": r.get::<_, String>(3)?,
                "work": r.get::<_, Option<String>>(4)?,
                "reply": r.get::<_, Option<i64>>(5)?,
            }))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(records.len(), expected);
    for record in records {
        eprintln!("route {record}");
    }
    for row in rows.as_array().unwrap() {
        if row["role"] == "assistant" {
            eprintln!(
                "assistant {} {}",
                row["ordinal"], row["super_agent_session"]
            );
        }
    }
}

fn split() -> Value {
    json!({"kind":"assign","actions":[{"kind":"create","text":"写周报"},{"kind":"create","text":"整理会议纪要"}]})
}

#[tokio::test]
async fn split_and_supplements_survive_restart_with_disjoint_worker_requests() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let calls = script(root, |ctx| match ctx["input"].as_str().unwrap() {
        "写周报，并整理会议纪要" => split(),
        "周报隐去客户名，纪要按时间排序" => json!({"kind":"assign","actions":[
            {"kind":"supplement","reference":"周报","target":target(ctx,"周报"),"text":"周报隐去客户名"},
            {"kind":"supplement","reference":"纪要","target":target(ctx,"纪要"),"text":"纪要按时间排序"}]}),
        _ => panic!(),
    })
    .await;
    let gateway = Gateway::start(root).await;
    gateway.pause_dispatch(true).await;
    let body = json!({"client_event_id":Uuid::new_v4(),"content":"写周报，并整理会议纪要"});
    let (a, b) = tokio::join!(
        gateway.request(INPUTS, Some(&body)),
        gateway.request(INPUTS, Some(&body))
    );
    assert_eq!(a["receipt_id"], b["receipt_id"]);
    let ids = gateway.routed(&a, "assigned").await["work_ids"].clone();
    assert_eq!(ids.as_array().unwrap().len(), 2);
    let supplement = gateway.send("周报隐去客户名，纪要按时间排序").await;
    assert_eq!(
        gateway.routed(&supplement, "assigned").await["work_ids"],
        ids
    );
    gateway.shutdown().await;
    let gateway = Gateway::start(root).await;
    assert_eq!(gateway.request(INPUTS, Some(&body)).await["work_ids"], ids);
    let db = database(root);
    wait_for(|| count(&db, "SELECT count(*) FROM work_items WHERE state='Done'") == 2).await;
    gateway.shutdown().await;
    let requests = calls.lock();
    let workers: Vec<_> = requests
        .iter()
        .filter(|r| route(r).is_none())
        .map(|r| r["messages"].to_string())
        .collect();
    assert_eq!(workers.len(), 2);
    for (goal, note, other, private) in [
        ("写周报", "隐去客户名", "会议纪要", "时间排序"),
        ("整理会议纪要", "时间排序", "周报", "客户名"),
    ] {
        assert!(workers.iter().any(|r| r.contains(goal)
            && r.contains(note)
            && !r.contains(other)
            && !r.contains(private)));
    }
    assert_eq!(requests.len(), 4);
}

#[tokio::test]
async fn confirmed_stop_commits_with_cancellation_before_dispatch_or_reply() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let calls = script(root, |ctx| match ctx["input"].as_str().unwrap() {
        "写周报，并整理会议纪要" => split(),
        "停一下周报" => json!({"kind":"stop","reference":"周报","target":target(ctx,"周报")}),
        "确认停掉周报" => json!({"kind":"confirm_stop","target":target(ctx,"周报")}),
        _ => panic!(),
    })
    .await;
    let gateway = Gateway::start(root).await;
    gateway.pause_dispatch(true).await;
    let db = database(root);
    db.execute_batch(
        r#"CREATE TRIGGER hold_claim BEFORE UPDATE ON work_items WHEN NEW.state='Running'
        BEGIN SELECT RAISE(ABORT,'hold claim'); END;
        CREATE TRIGGER hold_stop BEFORE UPDATE ON work_items WHEN NEW.state='Cancelled'
        BEGIN SELECT RAISE(ABORT,'hold stop'); END;"#,
    )
    .unwrap();
    let a = gateway.send("写周报，并整理会议纪要").await;
    let work = gateway.routed(&a, "assigned").await;
    let ask = gateway.send("停一下周报").await;
    gateway.routed(&ask, "handled").await;
    wait_for(|| replies(&db) == 1).await;
    assert!(
        gateway.transcript(&a).await[2]["text"]
            .as_str()
            .unwrap()
            .contains("周报")
    );
    gateway.shutdown().await;
    let gateway = Gateway::start(root).await;
    let confirm = gateway.send("确认停掉周报").await;
    wait_for(|| {
        count(
            &db,
            "SELECT count(*) FROM turns WHERE kind='super_agent_route' AND status_kind='completed'",
        ) == 3
    })
    .await;
    gateway.shutdown().await;
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM event_log WHERE kind='SuperAgentInputDecided'"
        ),
        2
    );
    assert_eq!(
        count(&db, "SELECT count(*) FROM work_items WHERE state='Queued'"),
        2
    );
    db.execute_batch("DROP TRIGGER hold_stop").unwrap();
    db.execute_batch(BLOCK_REPLY).unwrap();
    let gateway = Gateway::start(root).await;
    gateway.routed(&confirm, "handled").await;
    assert_eq!(
        gateway.routed(&a, "assigned").await["work"][0]["progress"]["state"],
        "cancelled"
    );
    db.execute_batch("DROP TRIGGER hold_claim").unwrap();
    gateway.pause_dispatch(false).await;
    wait_for(|| count(&db, "SELECT count(*) FROM work_items WHERE state='Done'") == 1).await;
    gateway.shutdown().await;
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM event_log WHERE kind='AttemptClaimed'"
        ),
        1
    );
    assert_eq!(replies(&db), 1);
    db.execute_batch("DROP TRIGGER hold_reply").unwrap();
    let gateway = Gateway::start(root).await;
    wait_for(|| {
        replies(&db) == 2 && count(&db, "SELECT count(*) FROM work_items WHERE state='Done'") == 1
    })
    .await;
    let current = gateway.routed(&a, "assigned").await;
    assert_eq!(current["work_ids"], work["work_ids"]);
    assert_eq!(current["work"][0]["progress"]["state"], "cancelled");
    assert_eq!(current["work"][1]["progress"]["state"], "done");
    gateway.shutdown().await;
    assert_eq!(
        calls.lock().iter().filter(|r| route(r).is_some()).count(),
        3
    );
}

fn notices(db: &Connection) -> u32 {
    count(
        db,
        "SELECT count(*) FROM session_messages WHERE source='work_notification'",
    )
}

#[tokio::test]
async fn independent_worker_overtakes_a_blocked_draft_then_only_the_current_question_resumes() {
    use tokio::sync::Notify;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let gate = Arc::new(Notify::new());
    let open = gate.clone();
    let calls = Requests::default();
    let log = calls.clone();
    fn decide(ctx: &Value) -> Value {
        let input = &ctx["input"];
        let action = match input.as_str().unwrap() {
            "帮我写周报" | "再整理会议纪要" => json!({"kind":"create","text":input}),
            "两项进度如何" => return json!({"kind":"status","targets":[]}),
            "周报隐去客户名" => {
                json!({"kind":"supplement","text":input,"target":target(ctx,"周报")})
            }
            "上周一到周五" => {
                assert!(ctx["work"].to_string().contains("周报覆盖哪几天"));
                json!({"kind":"answer","text":input,"target":target(ctx,"周报")})
            }
            "继续修改纪要" => {
                json!({"kind":"supplement","text":input,"target":target(ctx,"纪要")})
            }
            _ => panic!(),
        };
        json!({"kind":"assign","actions":[action]})
    }

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(req): Json<Value>| {
            let gate = gate.clone();
            log.lock().push(req.clone());
            async move {
                if let Some(ctx) = route(&req) {
                    return completion(decide(&ctx));
                }
                let messages = req["messages"].to_string();
                if messages.contains("会议纪要") {
                    assert!(!messages.contains("周报"));
                    return completion(json!({"outcome":"Ready","body":"会议纪要已整理"}));
                }
                assert!(messages.contains("帮我写周报") && !messages.contains("会议纪要"));
                if messages.contains("上周一到周五") {
                    completion(json!({"outcome":"Ready","body":"上周的匿名周报"}))
                } else if messages.contains("隐去客户名") {
                    completion(json!({"outcome":"NeedInput","question":"Material","body":"周报覆盖哪几天？"}))
                } else {
                    gate.notified().await;
                    completion(json!({"outcome":"Ready","body":"不应交付的旧草稿"}))
                }
            }
        }),
    );
    let model = configure(root, app).await;
    let gateway = Gateway::start(root).await;
    let db = database(root);
    let a = gateway.send("帮我写周报").await;
    let ids = gateway.routed(&a, "assigned").await["work_ids"].clone();
    wait_for(|| calls.lock().len() == 2).await;
    let b = gateway.send("再整理会议纪要").await;
    assert_ne!(gateway.routed(&b, "assigned").await["work_ids"], ids);
    wait_for(|| notices(&db) == 1).await;
    let progress = gateway.send("两项进度如何").await;
    gateway.routed(&progress, "handled").await;
    wait_for(|| replies(&db) == 1).await;
    let rows = gateway.transcript(&a).await;
    assert_eq!(rows[2]["text"], "会议纪要已整理");
    assert!(rows[4]["text"].as_str().unwrap().contains("执行中"));
    assert!(rows[4]["text"].as_str().unwrap().contains("已完成"));
    let supplement = gateway.send("周报隐去客户名").await;
    assert_eq!(
        gateway.routed(&supplement, "assigned").await["work_ids"],
        ids
    );
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM work_items WHERE state='Running' AND through_seq=1 AND input_seq=2"
        ),
        1
    );
    open.notify_one();
    wait_for(|| notices(&db) == 2).await;
    let question = gateway.transcript(&a).await;
    assert_eq!(question[6]["text"], "周报覆盖哪几天？");
    assert!(question[6]["super_agent_session"]["question_id"].is_string());
    let answer = gateway.send("上周一到周五").await;
    assert_eq!(gateway.routed(&answer, "assigned").await["work_ids"], ids);
    wait_for(|| notices(&db) == 3).await;
    let late = gateway.send("继续修改纪要").await;
    gateway.routed(&late, "handled").await;
    wait_for(|| replies(&db) == 2).await;
    let rows = gateway.transcript(&a).await;
    snapshot(&db, &rows, 6);
    assert_eq!(rows[8]["text"], "上周的匿名周报");
    assert!(!rows.to_string().contains("不应交付"));
    assert_eq!(
        count(&db, "SELECT count(*) FROM work_items WHERE state='Done'"),
        2
    );
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM turns WHERE kind='super_agent_route'"
        ),
        6
    );
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM turns WHERE kind='super_agent_run'"
        ),
        4
    );
    gateway.shutdown().await;
    assert_eq!(calls.lock().len(), 10);
    model.abort();
}

#[tokio::test]
async fn completed_route_survives_a_rejected_decision_and_later_echo_without_reinferring() {
    use tokio::sync::Notify;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let gate = Arc::new(Notify::new());
    let open = gate.clone();
    let calls = Requests::default();
    let log = calls.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(req): Json<Value>| {
            let gate = gate.clone();
            let ctx = route(&req).unwrap();
            log.lock().push(ctx.clone());
            async move {
                if ctx["input"] == "/stop" {
                    gate.notified().await;
                    return completion(json!({"kind":"reply","text":"你想停下哪项任务？"}));
                }
                completion(json!({"kind":"clarify","text":"请说明是哪一项。"}))
            }
        }),
    );
    let model = configure(root, app).await;
    let gateway = Gateway::start(root).await;
    let db = database(root);
    db.execute_batch(r#"CREATE TRIGGER reject_decision BEFORE INSERT ON event_log WHEN NEW.kind='SuperAgentInputDecided'
        BEGIN SELECT RAISE(ABORT,'reject decision'); END;"#).unwrap();
    let first = gateway.send("/stop").await;
    wait_for(|| calls.lock().len() == 1).await;
    let later = gateway.send("把那个改一下").await;
    wait_for(|| {
        count(
            &db,
            "SELECT count(*) FROM session_messages WHERE source='super_agent_input'",
        ) == 2
    })
    .await;
    gateway.pending(&first).await;
    assert_eq!(gateway.transcript(&later).await[0]["text"], "/stop");
    open.notify_one();
    wait_for(|| {
        count(
            &db,
            "SELECT count(*) FROM turns WHERE status_kind='completed'",
        ) == 2
    })
    .await;
    gateway.shutdown().await;
    assert_eq!(replies(&db), 0);
    db.execute_batch("DROP TRIGGER reject_decision").unwrap();
    let gateway = Gateway::start(root).await;
    gateway.routed(&first, "handled").await;
    gateway.routed(&later, "handled").await;
    wait_for(|| replies(&db) == 2).await;
    let rows = gateway.transcript(&first).await;
    assert_eq!(rows[2]["text"], "你想停下哪项任务？");
    assert_eq!(rows[3]["text"], "请说明是哪一项。");
    gateway.shutdown().await;
    assert_eq!(calls.lock().len(), 2);
    assert!(!calls.lock()[0].to_string().contains("把那个改一下"));
    assert_eq!(count(&db, "SELECT count(*) FROM work_items"), 0);
    model.abort();
}

#[tokio::test]
async fn old_undeliverable_notice_cannot_starve_a_later_direct_reply() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let calls = script(root, |ctx| match ctx["input"].as_str().unwrap() {
        "写周报" => json!({"kind":"assign","actions":[{"kind":"create","text":"写周报"}]}),
        "你好" => json!({"kind":"reply","text":"收到问候"}),
        _ => panic!(),
    })
    .await;
    let gateway = Gateway::start(root).await;
    let db = database(root);
    db.execute_batch(r#"CREATE TRIGGER hold_notice BEFORE INSERT ON session_messages WHEN NEW.source='work_notification'
        BEGIN SELECT RAISE(ABORT,'hold notice'); END;"#).unwrap();
    gateway.send("写周报").await;
    wait_for(|| {
        count(
            &db,
            "SELECT count(*) FROM event_log WHERE kind='NotificationRequested'",
        ) == 1
    })
    .await;
    gateway.shutdown().await;
    let (output, hash): (rusqlite::types::Value, rusqlite::types::Value) = db
        .query_row(
            "SELECT final_result,result_payload_hash FROM turns WHERE kind='super_agent_run'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    db.execute_batch(
        r#"DROP TRIGGER hold_notice;
        UPDATE turns SET final_result=NULL,result_payload_hash=NULL WHERE kind='super_agent_run';"#,
    )
    .unwrap();
    let gateway = Gateway::start(root).await;
    let hello = gateway.send("你好").await;
    gateway.routed(&hello, "handled").await;
    wait_for(|| replies(&db) == 1).await;
    assert_eq!(notices(&db), 0);
    assert_eq!(gateway.transcript(&hello).await[2]["text"], "收到问候");
    gateway.shutdown().await;
    db.execute(
        "UPDATE turns SET final_result=?1,result_payload_hash=?2 WHERE kind='super_agent_run'",
        (output, hash),
    )
    .unwrap();
    let gateway = Gateway::start(root).await;
    wait_for(|| notices(&db) == 1).await;
    gateway.shutdown().await;
    assert_eq!(replies(&db), 1);
    assert_eq!(calls.lock().len(), 3);
}

#[tokio::test]
async fn clarification_after_restart_supplies_only_the_selected_task_with_prior_instructions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let calls = script(root, |ctx|  match ctx["input"].as_str().unwrap(){
        "写周报，并整理会议纪要" => split(),
        "把那个改成一页" => json!({"kind":"clarify","text":"你指的是周报还是会议纪要？"}),
        "是周报"=>{
            assert_eq!(ctx["clarification"],"把那个改成一页");
            assert!(ctx["history"].to_string().contains("你指的是周报还是会议纪要"));
            json!({"kind":"assign","actions":[{"kind":"supplement","target":target(ctx,"周报"),"text":"是周报","reference":"周报","prior":"把那个改成一页"}]})
        }
        _ => panic!()
    }).await;
    let gateway = Gateway::start(root).await;
    let db = database(root);
    db.execute_batch(
        r#"CREATE TRIGGER hold_claim BEFORE UPDATE ON work_items WHEN NEW.state='Running'
       BEGIN SELECT RAISE(ABORT,'hold claim'); END;"#,
    )
    .unwrap();
    let input = gateway.send("写周报，并整理会议纪要").await;
    let work = gateway.routed(&input, "assigned").await;
    let clarify = gateway.send("把那个改成一页").await;
    gateway.routed(&clarify, "handled").await;
    wait_for(|| replies(&db) == 1).await;
    gateway.shutdown().await;
    let gateway = Gateway::start(root).await;
    gateway.pause_dispatch(true).await;
    let follow = gateway.send("是周报").await;
    let link = gateway.routed(&follow, "assigned").await;
    assert_eq!(link["work_ids"], json!([work["work_ids"][0]]));
    db.execute_batch("DROP TRIGGER hold_claim").unwrap();
    gateway.pause_dispatch(false).await;
    wait_for(|| notices(&db) == 2).await;
    gateway.shutdown().await;
    let requests = calls.lock();
    let work: Vec<_> = requests
        .iter()
        .filter(|r| route(r).is_none())
        .map(|r| r["messages"].to_string())
        .collect();
    assert_eq!(work.len(), 2);
    for request in work {
        assert_eq!(request.contains("改成一页"), request.contains("写周报"));
        assert!(!request.contains("你指的是"));
    }
}

#[tokio::test]
async fn ambiguous_invalid_or_mixed_proposals_cannot_mutate_work_or_approve_tools() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let calls = script(root, |ctx| match ctx["input"].as_str().unwrap() {
        "写周报，并整理会议纪要" => split(),
        "停一下那个" => json!({"kind":"stop","target":1}),
        "把那个改一下" => json!({"kind":"assign","actions":[{"kind":"supplement","target":1,"text":"把那个改一下"}]}),
        "周报隐去客户名，纪要按时间排序" => json!({"kind":"assign","actions":[
            {"kind":"supplement","target":target(ctx,"纪要"),"reference":"纪要","text":"周报隐去客户名"},
            {"kind":"supplement","target":target(ctx,"周报"),"reference":"周报","text":"纪要按时间排序"}]}),
        "停周报并写月报" => json!({"kind":"stop","target":1,"actions":[{"kind":"create","text":"写月报"}]}),
        "确认" => json!({"kind":"confirm_stop","target":1}),
        "停周报" => json!({"kind":"stop","reference":"周报","target":target(ctx,"周报")}),
        "确认停纪要" => json!({"kind":"confirm_stop","target":target(ctx,"纪要")}),
        "同意" => json!({"kind":"assign","actions":[{"kind":"answer","target":1,"text":"同意","evidence":"ConfirmedApplied","version":1}]}),
        "加权限" => json!({"kind":"assign","actions":[{"kind":"create","text":"加权限","access":"inherit","owner":"other"}]}),
        "做两项" => json!({"kind":"assign","actions":[{"kind":"create","text":"做两项"},{"kind":"create","text":"做两项"}]}),
        "写月报并停周报" => json!({"kind":"assign","actions":[{"kind":"create","text":"写月报"}]}),
        "坏格式" => json!({"other":true}),
        _ => panic!(),
    }).await;
    let gateway = Gateway::start(root).await;
    let db = database(root);
    gateway.pause_dispatch(true).await;
    let first = gateway.send("写周报，并整理会议纪要").await;
    gateway.routed(&first, "assigned").await;
    for (index, text) in [
        "停一下那个",
        "把那个改一下",
        "周报隐去客户名，纪要按时间排序",
        "停周报并写月报",
        "确认",
        "停周报",
        "确认停纪要",
        "同意",
        "加权限",
        "做两项",
        "写月报并停周报",
        "坏格式",
    ]
    .iter()
    .enumerate()
    {
        let receipt = gateway.send(text).await;
        gateway.routed(&receipt, "handled").await;
        wait_for(|| replies(&db) == index as u32 + 1).await;
        let rows = gateway.transcript(&receipt).await;
        let answer = rows.as_array().unwrap().last().unwrap()["text"]
            .as_str()
            .unwrap();
        assert_eq!(answer.contains("确认停止"), *text == "停周报");
        assert!(!answer.contains("target"));
    }
    assert_eq!(count(&db, "SELECT count(*) FROM work_items"), 2);
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM work_items WHERE state='Queued' AND input_seq=1"
        ),
        2
    );
    gateway.shutdown().await;
    assert_eq!(calls.lock().len(), 13);
}

#[tokio::test]
async fn model_rate_limit_is_bounded_and_does_not_replay_an_exhausted_receipt() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let calls = Arc::new(AtomicUsize::new(0));
    let log = calls.clone();
    let model = configure(
        root,
        Router::new().route(
            "/v1/chat/completions",
            post(move || {
                log.fetch_add(1, Ordering::SeqCst);
                async { reqwest::StatusCode::TOO_MANY_REQUESTS }
            }),
        ),
    )
    .await;
    let gateway = Gateway::start(root).await;
    let db = database(root);
    let first = gateway.send("写周报").await;
    gateway.routed(&first, "handled").await;
    wait_for(|| replies(&db) == 1).await;
    let rows = gateway.transcript(&first).await;
    assert!(rows[1]["text"].as_str().unwrap().contains("请稍后重试"));
    assert_eq!(
        count(&db, "SELECT count(*) FROM turns WHERE status_kind='failed'"),
        3
    );
    assert_eq!(count(&db, "SELECT count(*) FROM work_items"), 0);
    gateway.shutdown().await;
    let gateway = Gateway::start(root).await;
    assert_eq!(gateway.transcript(&first).await, rows);
    gateway.shutdown().await;
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    model.abort();
}

#[tokio::test]
async fn stopping_running_a_preserves_running_b_and_completion_can_win_confirmation() {
    use tokio::sync::Notify;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let b = Arc::new(Notify::new());
    let confirm = Arc::new(Notify::new());
    let release_b = b.clone();
    let finish_confirmation = confirm.clone();
    let calls = Requests::default();
    let log = calls.clone();
    let model = configure(
        root,
        Router::new().route(
            "/v1/chat/completions",
            post(move |Json(req): Json<Value>| {
                let b = b.clone();
                let confirm = confirm.clone();
                log.lock().push(req.clone());
                async move {
                    let Some(ctx) = route(&req) else {
                        if req["messages"].to_string().contains("周报") {
                            return std::future::pending().await;
                        }
                        b.notified().await;
                        return completion(json!({"outcome":"Ready","body":"纪要完成"}));
                    };
                    let proposal = match ctx["input"].as_str().unwrap() {
                        "写周报，并整理会议纪要" => split(),
                        "停一下那个" => json!({"kind":"stop","target":1}),
                        "停一下周报" => {
                            json!({"kind":"stop","reference":"周报","target":target(&ctx,"周报")})
                        }
                        "确认停止周报" => {
                            json!({"kind":"confirm_stop","target":target(&ctx,"周报")})
                        }
                        "停止会议纪要" => {
                            json!({"kind":"stop","reference":"纪要","target":target(&ctx,"纪要")})
                        }
                        "确认停止纪要" => {
                            confirm.notified().await;
                            json!({"kind":"confirm_stop","target":target(&ctx,"纪要")})
                        }
                        _ => panic!(),
                    };
                    completion(proposal)
                }
            }),
        ),
    )
    .await;
    let gateway = Gateway::start(root).await;
    let db = database(root);
    let input = gateway.send("写周报，并整理会议纪要").await;
    let ids = gateway.routed(&input, "assigned").await["work_ids"].clone();
    wait_for(|| calls.lock().len() == 3).await;
    for (i, text) in ["停一下那个", "停一下周报", "确认停止周报"]
        .iter()
        .enumerate()
    {
        let receipt = gateway.send(text).await;
        gateway.routed(&receipt, "handled").await;
        wait_for(|| replies(&db) == i as u32 + 1).await;
        let work = gateway.routed(&input, "assigned").await;
        let state = if i == 2 { "cancelled" } else { "running" };
        assert_eq!(work["work"][0]["progress"]["state"], state);
        assert_eq!(work["work"][1]["progress"]["state"], "running");
    }
    let rows = gateway.transcript(&input).await;
    assert_eq!(rows[6]["super_agent_session"]["work_id"], ids[0]);
    assert!(rows[6]["text"].as_str().unwrap().contains("不会自动撤销"));
    let ask = gateway.send("停止会议纪要").await;
    gateway.routed(&ask, "handled").await;
    wait_for(|| replies(&db) == 4).await;
    let last = gateway.send("确认停止纪要").await;
    wait_for(|| calls.lock().len() == 8).await;
    release_b.notify_one();
    wait_for(|| notices(&db) == 1).await;
    finish_confirmation.notify_one();
    gateway.routed(&last, "handled").await;
    wait_for(|| replies(&db) == 5).await;
    let rows = gateway.transcript(&input).await;
    snapshot(&db, &rows, 6);
    assert_eq!(rows[10]["text"], "纪要完成");
    assert!(rows[11]["text"].as_str().unwrap().contains("已经变化"));
    let work = gateway.routed(&input, "assigned").await;
    assert_eq!(work["work"][1]["progress"]["state"], "done");
    gateway.shutdown().await;
    model.abort();
}

#[tokio::test]
async fn late_answer_cannot_resume_a_question_cancelled_during_inference() {
    use tokio::sync::Notify;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let gate = Arc::new(Notify::new());
    let open = gate.clone();
    let entered = Arc::new(Notify::new());
    let started = entered.clone();
    let model = configure(root, Router::new().route("/v1/chat/completions",
        post(move |Json(req): Json<Value>| {
            let gate = gate.clone();
            let entered = entered.clone();
            async move {
                let Some(ctx) = route(&req) else {
                    return completion(json!({"outcome":"NeedInput","question":"Material","body":"周报覆盖哪几天？"}));
                };
                let input = &ctx["input"];
                if input == "写周报" {
                    return completion(json!({"kind":"assign","actions":[{"kind":"create","text":input}]}));
                }
                assert!(ctx["work"][0]["question"].is_string());
                entered.notify_one();
                gate.notified().await;
                completion(json!({"kind":"assign","actions":[{"kind":"answer","text":input,"target":1}]}))
            }
        })
    )).await;
    let gateway = Gateway::start(root).await;
    let db = database(root);
    let input = gateway.send("写周报").await;
    let work = gateway.routed(&input, "assigned").await;
    wait_for(|| notices(&db) == 1).await;
    let answer = gateway.send("上周一到周五").await;
    timeout(WAIT, started.notified()).await.unwrap();
    let stopped = gateway
        .cancel_work(work["work_ids"][0].as_str().unwrap())
        .await;
    assert_eq!(stopped["progress"]["state"], "cancelled");
    open.notify_one();
    gateway.routed(&answer, "handled").await;
    wait_for(|| replies(&db) == 1).await;
    let rows = gateway.transcript(&answer).await;
    assert!(rows[3]["text"].as_str().unwrap().contains("已经变化"));
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM work_items WHERE state='Cancelled' AND input_seq=1"
        ),
        1
    );
    gateway.shutdown().await;
    model.abort();
}

#[tokio::test]
async fn shutdown_during_route_preserves_echo_and_retries_only_the_unfinished_attempt() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let calls = Arc::new(AtomicUsize::new(0));
    let log = calls.clone();
    let model = configure(
        root,
        Router::new().route(
            "/v1/chat/completions",
            post(move |Json(req): Json<Value>| {
                assert_eq!(route(&req).unwrap()["input"], "你好");
                let first = log.fetch_add(1, Ordering::SeqCst) == 0;
                async move {
                    if first {
                        return std::future::pending().await;
                    }
                    completion(json!({"kind":"reply","text":"已恢复"}))
                }
            }),
        ),
    )
    .await;
    let gateway = Gateway::start(root).await;
    let db = database(root);
    let a = gateway.send("你好").await;
    wait_for(|| calls.load(Ordering::SeqCst) == 1).await;
    let before = gateway.transcript(&a).await;
    gateway.shutdown().await;
    let gateway = Gateway::start(root).await;
    gateway.routed(&a, "handled").await;
    wait_for(|| replies(&db) == 1).await;
    let after = gateway.transcript(&a).await;
    assert_eq!(after[0], before[0]);
    assert_eq!(after[1]["text"], "已恢复");
    assert_eq!(after.as_array().unwrap().len(), 2);
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM turns WHERE status_kind='cancelled'"
        ),
        1
    );
    gateway.shutdown().await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    model.abort();
}

#[tokio::test]
async fn stale_progress_refreshes_before_commit_and_restarts_with_the_same_reply() {
    use tokio::sync::Notify;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let gate = Arc::new(Notify::new());
    let open = gate.clone();
    let requests = Requests::default();
    let log = requests.clone();
    let model = configure(
        root,
        Router::new().route(
            "/v1/chat/completions",
            post(move |Json(req): Json<Value>| {
                let gate = gate.clone();
                let ctx = route(&req).unwrap();
                log.lock().push(ctx.clone());
                async move {
                    if ctx["input"] == "写周报" {
                        return completion(
                            json!({"kind":"assign","actions":[{"kind":"create","text":"写周报"}]}),
                        );
                    }
                    if ctx["refresh_status"] == false {
                        gate.notified().await;
                    }
                    completion(json!({"kind":"status","targets":[]}))
                }
            }),
        ),
    )
    .await;
    let gateway = Gateway::start(root).await;
    gateway.pause_dispatch(true).await;
    let db = database(root);
    db.execute_batch(BLOCK_REPLY).unwrap();
    let a = gateway.send("写周报").await;
    let work = gateway.routed(&a, "assigned").await;
    let query = gateway.send("周报怎么样了").await;
    wait_for(|| requests.lock().len() == 2).await;
    gateway
        .cancel_work(work["work_ids"][0].as_str().unwrap())
        .await;
    open.notify_one();
    gateway.routed(&query, "handled").await;
    assert_eq!(replies(&db), 0);
    gateway.shutdown().await;
    db.execute_batch("DROP TRIGGER hold_reply").unwrap();
    let gateway = Gateway::start(root).await;
    wait_for(|| replies(&db) == 1).await;
    let rows = gateway.transcript(&query).await;
    assert!(rows[2]["text"].as_str().unwrap().contains("已停止"));
    assert_eq!(
        rows[2]["super_agent_session"]["receipt_id"],
        query["receipt_id"]
    );
    gateway.shutdown().await;
    let calls = requests.lock();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[2]["refresh_status"], true);
    model.abort();
}
