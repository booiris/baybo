//! Exercise the actual CLI boot path, including the Gateway dependencies and shutdown.
use std::fs;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::{Json, Router, routing::post};
use baybo_process::{ManagedChild, ProcessManager};
use reqwest::{Client, StatusCode};
use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(20);
const DISPATCH: &str = "/v1/super-agent/dispatch";

struct Gateway {
    process: ManagedChild,
    url: String,
    token: String,
    client: Client,
}

impl Gateway {
    async fn start(root: &Path) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_baybo"));
        command
            .current_dir(root)
            .env_clear()
            .env("HOME", root)
            .env("PATH", "/usr/bin:/bin")
            .env("FIXTURE_MODEL_KEY", "local-test")
            .env("UV_OFFLINE", "1")
            .args(["--config", "baybo.json", "gateway", "start"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        let mut process = ProcessManager::transient()
            .spawn(&mut command, "owner work test")
            .unwrap();
        let mut lines = BufReader::new(process.take_stdout().unwrap()).lines();
        let (url, token) = timeout(WAIT, async {
            let mut url = None;
            while let Some(line) = lines.next_line().await.unwrap() {
                if let Some(address) = line.strip_prefix("Web dashboard: ") {
                    url = Some(address.to_owned());
                } else if let Some(token) = line.strip_prefix("Admin token:") {
                    return (url.unwrap(), token.trim().to_owned());
                }
            }
            panic!("Gateway exited before binding")
        })
        .await
        .unwrap();
        // The CLI prints the address before polling GatewayServer::run.
        let address = url.strip_prefix("http://").unwrap();
        timeout(WAIT, async {
            while TcpStream::connect(address).await.is_err() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        Self {
            process,
            url,
            token,
            client: Client::builder().no_proxy().timeout(WAIT).build().unwrap(),
        }
    }

    async fn request(&self, path: &str, input: Option<&Value>) -> Value {
        let url = format!("{}{path}", self.url);
        let (request, status) = match input {
            Some(body) => (self.client.post(url).json(body), StatusCode::ACCEPTED),
            None => (self.client.get(url), StatusCode::OK),
        };
        let response = request.bearer_auth(&self.token).send().await.unwrap();
        assert_eq!(response.status(), status, "{path}");
        response.json().await.unwrap()
    }

    async fn shutdown(mut self) {
        assert!(self.process.shutdown(WAIT).await.unwrap().success());
    }

    async fn pause_dispatch(&self, paused: bool) {
        let response = self
            .client
            .put(format!("{}{DISPATCH}", self.url))
            .bearer_auth(&self.token)
            .json(&json!({"paused": paused}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let status: Value = response.json().await.unwrap();
        assert_eq!(status["paused"], paused);
        assert_eq!(status["enabled"], !paused);
    }
}

async fn wait_for(mut condition: impl FnMut() -> bool) {
    timeout(WAIT, async {
        while !condition() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

async fn configure(root: &Path, app: Router) -> tokio::task::JoinHandle<()> {
    let workspace = root.join("workspace");
    fs::create_dir(&workspace).unwrap();
    let key = root.join("key");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&key)
        .unwrap();
    fs::write(
        &key,
        format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()),
    )
    .unwrap();
    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", model.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(model, app).await.unwrap() });
    let port = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let config = json!({
        "llm":[{"name":"local","provider":"openai","model":"gpt-4o-mini",
                "api_key_env":"FIXTURE_MODEL_KEY","base_url":base}],
        "default-llm":"local", "workspace":{"path":workspace}, "gateway":{"port":port},
        "security":{"encryption_key_file":key}, "proxy":{"url":"http://127.0.0.1:1"}
    });
    fs::write(root.join("baybo.json"), config.to_string()).unwrap();

    server
}

#[tokio::test]
async fn gateway_recovers_a_committed_turn_and_an_unacknowledged_reply_exactly_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let workspace = root.join("workspace");
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(request): Json<Value>| async move {
            count.fetch_add(1, Ordering::SeqCst);
            assert!(request["messages"].to_string().contains("review the plan"));
            Json(json!({
                "id":"fixture", "object":"chat.completion","created":1,"model":"gpt-4o-mini",
                "choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant",
                    "content":r#"{"outcome":"Ready","body":"review complete"}"#}}]
            }))
        }),
    );
    let server = configure(root, app).await;
    let gateway = Gateway::start(root).await;
    let session = gateway.request("/v1/super-agent/session", None).await;
    let id = session["super_agent_session_id"].as_str().unwrap();
    let sync = format!("/v1/chat/sessions/{id}/sync");
    let db = Connection::open(workspace.join("state/storage.db")).unwrap();
    db.execute_batch(
        r#"
        CREATE TRIGGER hold_settlement BEFORE UPDATE ON work_items
        WHEN OLD.state='Running' AND NEW.state='Done'
        BEGIN SELECT RAISE(ABORT,'settlement paused'); END;
        CREATE TRIGGER hold_ack BEFORE INSERT ON event_checkpoints
        WHEN NEW.consumer='super-agent-session' AND
            (SELECT kind FROM event_log WHERE seq=NEW.position)='NotificationRequested'
        BEGIN SELECT RAISE(ABORT,'ack paused'); END;
    "#,
    )
    .unwrap();
    let input = json!({
        "intent":"new","client_event_id":Uuid::new_v4(),"content":"review the plan"
    });
    let submit = "/v1/super-agent/inputs";
    gateway.pause_dispatch(true).await;
    let receipt = gateway.request(submit, Some(&input)).await;
    assert_eq!(receipt["super_agent_session_id"], id);
    let work = receipt["work_ids"][0].as_str().unwrap();
    let detail = gateway
        .request(&format!("/v1/super-agent/work/{work}"), None)
        .await;
    assert_eq!(detail["progress"]["state"], "queued");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    gateway.pause_dispatch(false).await;
    let pending = || {
        db.query_row(
            r#"SELECT EXISTS(SELECT 1 FROM work_items w JOIN turns t ON w.turn_id=t.id
               WHERE w.work_id=?1 AND w.state='Running' AND t.status_kind='completed')"#,
            [work],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
    };
    wait_for(pending).await;
    gateway.pause_dispatch(true).await;
    gateway.shutdown().await;
    assert!(pending());
    db.execute_batch("DROP TRIGGER hold_settlement").unwrap();

    let gateway = Gateway::start(root).await;
    assert_eq!(gateway.request(DISPATCH, None).await["paused"], false);
    assert_eq!(gateway.request(submit, Some(&input)).await, receipt);
    wait_for(|| {
        db.query_row(
            r#"SELECT count(*) FROM session_messages
               WHERE session_id=?1 AND source_event_id IS NOT NULL"#,
            [id],
            |row| row.get::<_, u32>(0),
        )
        .unwrap()
            == 2
    })
    .await;
    let transcript = gateway.request(&sync, None).await;
    let rows = transcript["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["platform_msg_id"], input["client_event_id"]);
    assert_eq!(
        rows[0]["super_agent_session"]["source_event_id"],
        receipt["receipt_id"]
    );
    assert_eq!(rows[1]["super_agent_session"]["work_id"], work);
    assert_eq!(rows[1]["text"], "review complete");
    let acknowledged = || {
        db.query_row(
            r#"SELECT EXISTS(SELECT 1 FROM event_checkpoints c JOIN event_log e ON e.scope=c.scope
               WHERE c.consumer='super-agent-session' AND e.kind='NotificationRequested'
                 AND c.position>=e.seq)"#,
            [],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
    };
    gateway.shutdown().await;
    assert!(!acknowledged());
    db.execute_batch("DROP TRIGGER hold_ack").unwrap();

    let gateway = Gateway::start(root).await;
    wait_for(acknowledged).await;
    assert_eq!(
        gateway.request("/v1/super-agent/session", None).await,
        session
    );
    assert_eq!(gateway.request(submit, Some(&input)).await, receipt);
    assert_eq!(
        gateway.request(&sync, None).await["rows"],
        transcript["rows"]
    );
    let status = gateway
        .request(&format!("/v1/super-agent/work/{work}"), None)
        .await;
    assert_eq!(status["access"], "inherit");
    assert_eq!(status["progress"]["state"], "done");
    gateway.shutdown().await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn disconnected_mcp_holds_only_the_call_that_needs_it() {
    use axum::response::IntoResponse;
    use baybo_tools::mcp::McpFile;
    use std::sync::atomic::AtomicBool;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let workspace = root.join("workspace");
    let online = Arc::new(AtomicBool::new(false));
    let disconnected = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let mcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", mcp.local_addr().unwrap());
    let connected = online.clone();
    let invoked = calls.clone();
    let unavailable = disconnected.clone();
    let endpoint = Router::new().route(
        "/mcp",
        post(move |Json(rpc): Json<Value>| async move {
            if !connected.load(Ordering::SeqCst) {
                if rpc["method"] == "tools/list" {
                    unavailable.store(true, Ordering::SeqCst);
                }
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            let result = match rpc["method"].as_str().unwrap() {
                "initialize" => json!({
                    "protocolVersion": rpc["params"]["protocolVersion"],
                    "capabilities":{"tools":{}}, "serverInfo":{"name":"fixture","version":"1"}
                }),
                "tools/list" => {
                    json!({"tools":[{"name":"lookup","description":"Look up the record",
                "inputSchema":{"type":"object","properties":{}}}]})
                }
                "tools/call" => {
                    assert_eq!(rpc["params"]["name"], "lookup");
                    invoked.fetch_add(1, Ordering::SeqCst);
                    json!({"content":[{"type":"text","text":"lookup succeeded"}]})
                }
                _ => return StatusCode::ACCEPTED.into_response(),
            };
            Json(json!({"jsonrpc":"2.0","id":rpc["id"],"result":result})).into_response()
        }),
    );
    let service = tokio::spawn(async move { axum::serve(mcp, endpoint).await.unwrap() });
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(request): Json<Value>| async move {
            let messages = request["messages"].to_string();
            let mut message =
                json!({"role":"assistant","content":r#"{"outcome":"Ready","body":"finished"}"#});
            let mut finish = "stop";
            if messages.contains("lookup the record") {
                if count.fetch_add(1, Ordering::SeqCst).is_multiple_of(2) {
                    message = json!({"role":"assistant","content":null,"tool_calls":[{"id":"call1",
                    "type":"function","function":{"name":"ToolInvoke",
                    "arguments":r#"{"name":"optional/lookup","params":{}}"#}}]});
                    finish = "tool_calls";
                } else {
                    assert!(messages.contains("lookup succeeded"), "{messages}");
                }
            }
            Json(json!({
                "id":"fixture", "object":"chat.completion","created":1,"model":"gpt-4o-mini",
                "choices":[{"index":0,"finish_reason":finish,"message":message}]
            }))
        }),
    );
    let model = configure(root, app).await;
    McpFile::parse(
        &json!({"servers":[{"name":"optional","transport":{"type":"http","url":url},
        "trust_level":"trusted","capabilities":[]}]})
        .to_string(),
    )
    .unwrap()
    .write(&workspace)
    .await
    .unwrap();
    let gateway = Gateway::start(root).await;
    let db = Connection::open(workspace.join("state/storage.db")).unwrap();
    let submit =
        |text: &str| json!({"intent":"new","client_event_id":Uuid::new_v4(),"content":text});
    let receipt = gateway
        .request("/v1/super-agent/inputs", Some(&submit("lookup the record")))
        .await;
    let work = receipt["work_ids"][0].as_str().unwrap();
    wait_for(|| requests.load(Ordering::SeqCst) > 0).await;
    let done = |id: &str| {
        db.query_row(
            "SELECT state='Done' FROM work_items WHERE work_id=?1",
            [id],
            |r| r.get::<_, bool>(0),
        )
        .unwrap()
    };
    for restricted in [true, false] {
        let mut input = submit("summarize these materials");
        if restricted {
            input["restrictions"] = json!({"access":"materials_only"});
        }
        let receipt = gateway
            .request("/v1/super-agent/inputs", Some(&input))
            .await;
        let id = receipt["work_ids"][0].as_str().unwrap();
        wait_for(|| done(id)).await;
        let status = gateway
            .request(&format!("/v1/super-agent/work/{id}"), None)
            .await;
        assert_eq!(status["progress"]["state"], "done");
    }
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let original: String = db.query_row(
        "SELECT turn_id FROM work_items WHERE work_id=?1 AND state='Running' AND effect_turn IS NULL",
        [work], |r| r.get(0)
    ).unwrap();
    online.store(true, Ordering::SeqCst);
    wait_for(|| done(work)).await;
    let result: String = db
        .query_row(
            "SELECT result_turn_id FROM work_items WHERE work_id=?1",
            [work],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(result, original);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    online.store(false, Ordering::SeqCst);
    let retry = gateway
        .request(
            "/v1/super-agent/inputs",
            Some(&submit("lookup the record again")),
        )
        .await;
    let second = retry["work_ids"][0].as_str().unwrap();
    wait_for(|| disconnected.load(Ordering::SeqCst)).await;
    assert_eq!(requests.load(Ordering::SeqCst), 3);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    online.store(true, Ordering::SeqCst);
    wait_for(|| done(second)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(requests.load(Ordering::SeqCst), 4);
    gateway.shutdown().await;
    service.abort();
    model.abort();
}
