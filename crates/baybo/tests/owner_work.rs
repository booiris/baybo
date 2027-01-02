//! The production CLI with isolated offline and scripted providers.
#[path = "owner_work/dispatch_tests.rs"]
mod dispatch_tests;
#[path = "owner_work/gateway.rs"]
mod gateway;
#[path = "owner_work/routes.rs"]
mod routes;

use std::path::Path;

use axum::Router;
use gateway::{Gateway, configure, wait_for};
use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::process::Command;
use uuid::Uuid;

const INPUTS: &str = "/v1/super-agent/inputs";

impl Gateway {
    async fn start(root: &Path) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_baybo"));
        command.args(["--config", "baybo.json", "gateway", "start"]);
        Self::spawn(root, command).await
    }

    async fn pending(&self, receipt: &Value) {
        let path = format!("{INPUTS}/{}", receipt["receipt_id"].as_str().unwrap());
        let progress = self.request(&path, None).await;
        assert_eq!(
            progress,
            json!({
                "receipt_id": receipt["receipt_id"],
                "super_agent_session_id": receipt["super_agent_session_id"],
                "state":"pending", "work_ids":[], "work":[]
            })
        );
    }
}

fn count(conn: &Connection, sql: &str) -> u32 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

#[tokio::test]
async fn offline_gateway_recovers_inputs_before_echo_after_append_and_after_ack() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let model = configure(root, Router::new()).await;
    model.abort();
    let _ = model.await;
    let gateway = Gateway::start(root).await;
    let db = Connection::open(root.join("workspace/state/storage.db")).unwrap();
    let echoes = || {
        count(
            &db,
            "SELECT count(*) FROM session_messages WHERE source_event_id IS NOT NULL",
        )
    };
    let acknowledged = || {
        count(
            &db,
            "SELECT count(*) FROM event_checkpoints WHERE consumer='super-agent-session'",
        )
    };
    let assert_no_decision = || {
        assert_eq!(count(&db, "SELECT count(*) FROM work_items"), 0);
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM turns WHERE kind != 'super_agent_route'"
            ),
            0
        );
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM event_log WHERE kind <> 'SuperAgentInputAccepted'"
            ),
            0
        );
    };
    db.execute_batch(
        r#"CREATE TRIGGER hold_echo BEFORE INSERT ON session_messages
           WHEN NEW.source_event_id IS NOT NULL BEGIN SELECT RAISE(ABORT,'hold echo'); END;"#,
    )
    .unwrap();
    gateway.pause_dispatch(true).await;
    let key = Uuid::new_v4().to_string();
    let first = json!({"client_event_id":key.to_uppercase(), "content":"帮我写周报"});
    let second = json!({"client_event_id":Uuid::new_v4(), "content":"只保留重要变化"});
    db.execute_batch(
        r#"CREATE TRIGGER hold_receipt BEFORE INSERT ON event_log
           WHEN NEW.kind='SuperAgentInputAccepted' BEGIN SELECT RAISE(ABORT,'hold receipt'); END;"#,
    )
    .unwrap();
    let failed = gateway
        .request_with_status(
            INPUTS,
            Some(&first),
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
        )
        .await;
    assert_eq!(failed, json!({"error":"super agent unavailable"}));
    assert_eq!(count(&db, "SELECT count(*) FROM event_log"), 0);
    assert_eq!(echoes(), 0);
    db.execute_batch("DROP TRIGGER hold_receipt").unwrap();
    let (one, duplicate) = tokio::join!(
        gateway.request(INPUTS, Some(&first)),
        gateway.request(INPUTS, Some(&first))
    );
    assert_eq!(one, duplicate);
    assert_eq!(one["state"], "accepted");
    assert_eq!(one["work_ids"], json!([]));
    let two = gateway.request(INPUTS, Some(&second)).await;
    assert_ne!(one["receipt_id"], two["receipt_id"]);
    let session = gateway.request("/v1/super-agent/session", None).await;
    let id = session["super_agent_session_id"].as_str().unwrap();
    let sync = format!("/v1/chat/sessions/{id}/sync");
    for receipt in [&one, &two] {
        assert_eq!(receipt["super_agent_session_id"], id);
        gateway.pending(receipt).await;
    }
    gateway.shutdown().await;
    assert_no_decision();
    assert_eq!(echoes(), 0);
    assert_eq!(count(&db, "SELECT count(*) FROM turns"), 0);
    assert_eq!(count(&db, "SELECT count(*) FROM event_log"), 2);
    // Isolate echo recovery from the offline model exhausting its retry budget across boots.
    db.execute_batch(
        r#"DROP TRIGGER hold_echo;
           CREATE TRIGGER hold_decision BEFORE INSERT ON event_log
           WHEN NEW.kind='SuperAgentInputDecided' BEGIN SELECT RAISE(ABORT,'hold decision'); END;
           CREATE TRIGGER hold_ack BEFORE INSERT ON event_checkpoints
           WHEN NEW.consumer='super-agent-session' BEGIN SELECT RAISE(ABORT,'lost ack'); END;"#,
    )
    .unwrap();
    let gateway = Gateway::start(root).await;
    wait_for(|| echoes() == 2).await;
    let retry = json!({"client_event_id":key, "content":first["content"]});
    assert_eq!(gateway.request(INPUTS, Some(&retry)).await, one);
    let first_row = gateway.request(&sync, None).await["rows"][0].clone();
    assert_eq!(first_row["platform_msg_id"], first["client_event_id"]);
    assert_eq!(
        first_row["super_agent_session"]["source_event_id"],
        one["receipt_id"]
    );
    gateway.pending(&one).await;
    gateway.shutdown().await;
    assert_no_decision();
    assert_eq!(acknowledged(), 0);
    db.execute_batch("DROP TRIGGER hold_ack").unwrap();

    let gateway = Gateway::start(root).await;
    wait_for(|| count(&db, "SELECT count(*) FROM event_checkpoints WHERE consumer='super-agent-session' AND position=(SELECT max(seq) FROM event_log)") == 1).await;
    let transcript = gateway.request(&sync, None).await;
    let rows = transcript["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0], first_row);
    assert_eq!(
        rows[1]["super_agent_session"]["source_event_id"],
        two["receipt_id"]
    );
    assert_eq!(rows[1]["text"], second["content"]);
    gateway.shutdown().await;

    let gateway = Gateway::start(root).await;
    assert_eq!(
        gateway.request("/v1/super-agent/session", None).await,
        session
    );
    assert_eq!(gateway.request(INPUTS, Some(&first)).await, one);
    assert_eq!(gateway.request(INPUTS, Some(&second)).await, two);
    gateway.pending(&one).await;
    gateway.pending(&two).await;
    assert_eq!(
        gateway.request(&sync, None).await["rows"],
        transcript["rows"]
    );
    gateway.shutdown().await;
    assert_eq!(echoes(), 2);
    assert_no_decision();
}
