use std::fs;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use axum::Router;
use baybo_process::{ManagedChild, ProcessManager};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

// A cold CLI may have to page in the embedded assets while workspace tests link.
const BOOT_TIMEOUT: Duration = Duration::from_secs(60);
pub(super) const WAIT: Duration = Duration::from_secs(20);
pub(super) const DISPATCH: &str = "/v1/super-agent/dispatch";

pub(super) struct Gateway {
    process: ManagedChild,
    url: String,
    token: String,
    client: Client,
}

impl Gateway {
    pub(super) async fn spawn(root: &Path, mut command: Command) -> Self {
        command
            .current_dir(root)
            .env_clear()
            .env("HOME", root)
            .env("PATH", "/usr/bin:/bin")
            .env("FIXTURE_MODEL_KEY", "local-test")
            .env("UV_OFFLINE", "1")
            .env("BAYBO_CONFIG_PATH", root.join("baybo.json"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        let mut process = ProcessManager::transient()
            .spawn(&mut command, "owner work test")
            .unwrap();
        let mut lines = BufReader::new(process.take_stdout().unwrap()).lines();
        let (url, token) = timeout(BOOT_TIMEOUT, async {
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
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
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

    pub(super) async fn request(&self, path: &str, input: Option<&Value>) -> Value {
        self.request_with_status(
            path,
            input,
            if input.is_some() {
                StatusCode::ACCEPTED
            } else {
                StatusCode::OK
            },
        )
        .await
    }

    pub(super) async fn request_with_status(
        &self,
        path: &str,
        input: Option<&Value>,
        status: StatusCode,
    ) -> Value {
        let url = format!("{}{path}", self.url);
        let request = match input {
            Some(body) => self.client.post(url).json(body),
            None => self.client.get(url),
        };
        let response = request.bearer_auth(&self.token).send().await.unwrap();
        assert_eq!(response.status(), status, "{path}");
        response.json().await.unwrap()
    }

    pub(super) async fn shutdown(mut self) {
        assert!(self.process.shutdown(WAIT).await.unwrap().success());
    }

    pub(super) async fn cancel_work(&self, id: &str) -> Value {
        self.client
            .post(format!("{}/v1/super-agent/work/{id}/cancel", self.url))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    pub(super) async fn pause_dispatch(&self, paused: bool) {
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

pub(super) async fn wait_for(mut condition: impl FnMut() -> bool) {
    timeout(WAIT, async {
        while !condition() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

pub(super) async fn configure(root: &Path, app: Router) -> tokio::task::JoinHandle<()> {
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
