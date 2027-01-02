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

#[tokio::test]
async fn gateway_recovers_a_committed_turn_and_an_unacknowledged_reply_exactly_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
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
    let receipt = gateway.request(submit, Some(&input)).await;
    assert_eq!(receipt["super_agent_session_id"], id);
    let work = receipt["work_ids"][0].as_str().unwrap();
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
    gateway.shutdown().await;
    assert!(pending());
    db.execute_batch("DROP TRIGGER hold_settlement").unwrap();

    let gateway = Gateway::start(root).await;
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
