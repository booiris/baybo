//! End-to-end coverage for the channel WS protocol over a real
//! TCP socket.
//!
//! Covers paths the unit tests can't: HTTP upgrade → channel auth
//! middleware → handshake validator → channel attach → Subscribe →
//! agent-side dispatch fan-out.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use baybo_channels::wire::{self, Frame, Message as WireMessage, SessionPatch};
use baybo_channels::{
    AgentEvent, AgentOutput, ChannelKind, MessageRole, OutgoingMessage, RouterInbound,
};
use baybo_config::ChannelsConfig;
use baybo_gateway::auth::{
    CHANNEL_TOKEN_HEADER, ClientIdentity, DEVICE_ID_HEADER, OWNER_USER_ID, TUI_CLIENT_LABEL,
    WEB_OPERATOR_USER_ID,
};
use baybo_gateway::channel::boot;
use baybo_gateway::server::{GatewayDeps, build_admin_router_for_tests};
use baybo_gateway::test_support::build_test_deps;
use baybo_model::{ChannelType, ChatMessage, ContentBlock, MessageMetadata, User};
use futures::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::client_async;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

async fn start_admin_ws_server(
    deps: &GatewayDeps,
    shutdown: baybo_agent::service::ShutdownSignal,
) -> Result<(u16, tokio::task::JoinHandle<()>), Box<dyn std::error::Error + Send + Sync>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let router = build_admin_router_for_tests(deps);
    let handle = tokio::spawn(async move {
        let shutdown_fut = async move {
            shutdown.wait().await;
        };
        let _ = axum::serve(listener, router.into_make_service())
            .with_graceful_shutdown(shutdown_fut)
            .await;
    });
    Ok((port, handle))
}

async fn connect_register(
    port: u16,
    token: &str,
    channel_type: ChannelType,
) -> Result<tokio_tungstenite::WebSocketStream<TcpStream>, Box<dyn std::error::Error + Send + Sync>>
{
    connect_register_with_device_header(port, token, channel_type, None).await
}

async fn connect_register_with_device_header(
    port: u16,
    token: &str,
    channel_type: ChannelType,
    device_id: Option<&str>,
) -> Result<tokio_tungstenite::WebSocketStream<TcpStream>, Box<dyn std::error::Error + Send + Sync>>
{
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let stream = TcpStream::connect(addr).await?;
    let url = format!("ws://127.0.0.1:{port}/v1/channel-ws?token={token}");
    let mut request = url.into_client_request()?;
    if let Some(device_id) = device_id {
        request
            .headers_mut()
            .insert(DEVICE_ID_HEADER, HeaderValue::from_str(device_id)?);
    }
    let (mut ws, _) = client_async(request, stream).await?;

    let frame = Frame::Register {
        token: String::new(),
        channel_type,
    };
    ws.send(WsMessage::Binary(wire::encode(&frame)?)).await?;

    // Drain RegisterAck.
    let next = match tokio::time::timeout(Duration::from_secs(2), ws.next()).await {
        Ok(Some(Ok(msg))) => msg,
        Ok(Some(Err(e))) => return Err(format!("ws read error: {e}").into()),
        Ok(None) => return Err("peer closed before RegisterAck".into()),
        Err(_) => return Err("RegisterAck timeout".into()),
    };
    let ack = match next {
        WsMessage::Binary(bytes) => wire::decode(&bytes)?,
        other => return Err(format!("expected Binary RegisterAck, got {other:?}").into()),
    };
    match ack {
        Frame::RegisterAck { ok: true, .. } => Ok(ws),
        Frame::RegisterAck { ok: false, reason } => {
            Err(format!("RegisterAck rejected: {}", reason.unwrap_or_default()).into())
        }
        other => Err(format!("expected RegisterAck, got {other:?}").into()),
    }
}

async fn recv_frame(
    ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>,
    timeout: Duration,
) -> Result<Frame, Box<dyn std::error::Error + Send + Sync>> {
    let next = match tokio::time::timeout(timeout, ws.next()).await {
        Ok(Some(Ok(msg))) => msg,
        Ok(Some(Err(e))) => return Err(format!("ws read error: {e}").into()),
        Ok(None) => return Err("peer closed".into()),
        Err(_) => return Err("recv timeout".into()),
    };
    match next {
        WsMessage::Binary(bytes) => Ok(wire::decode(&bytes)?),
        other => Err(format!("expected Binary, got {other:?}").into()),
    }
}

/// Like [`recv_frame`] but transparently skips `Frame::SessionActivity`
/// — the sidebar pulse broadcasts unconditionally to every `http`
/// connection on dispatch, which would interpose itself before every
/// expected content frame in tests that don't care about the pulse —
/// and `Frame::SubscribeState`, the per-Subscribe state bundle
/// (asserted directly via [`recv_frame`] by the tests that care).
async fn recv_frame_skip_activity(
    ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>,
    timeout: Duration,
) -> Result<Frame, Box<dyn std::error::Error + Send + Sync>> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err("recv timeout".into());
        }
        let frame = recv_frame(ws, remaining).await?;
        if !matches!(
            frame,
            Frame::SessionActivity { .. } | Frame::SubscribeState { .. }
        ) {
            return Ok(frame);
        }
    }
}

async fn send_frame(
    ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>,
    frame: Frame,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    ws.send(WsMessage::Binary(wire::encode(&frame)?)).await?;
    Ok(())
}

/// Consume the one `SubscribeState` bundle the gateway sends to a
/// connection right after a `Subscribe` is registered, asserting the
/// idle shape most tests set up: no turn in flight, no work steps, no
/// pending approvals, no tasks. Returns the bundle for tests that also
/// want to look at `as_of_ordinal`.
async fn expect_idle_subscribe_state(
    ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>,
    expected_session: &str,
) -> Frame {
    let frame = recv_frame(ws, Duration::from_secs(1))
        .await
        .expect("SubscribeState after Subscribe");
    match &frame {
        Frame::SubscribeState {
            session_id,
            turn,
            work_steps,
            pending_approvals,
            tasks,
            ..
        } => {
            assert_eq!(session_id.as_str(), expected_session);
            assert!(!turn.active, "test sessions are idle; got an active turn");
            assert_eq!(turn.started_at, None);
            assert!(work_steps.is_empty(), "idle session has no work steps");
            assert!(
                pending_approvals.is_empty(),
                "no pending approvals expected in test setup; got {pending_approvals:?}"
            );
            assert!(tasks.is_empty(), "no tasks expected in test setup");
        }
        other => panic!("expected SubscribeState, got {other:?}"),
    }
    frame
}

/// Dial exactly the way the bundled TUI does: the `x-baybo-channel-token`
/// header, no `?token=` query, against the ADMIN listener. Every other test
/// here presents the admin bearer via the query string, which is why nothing
/// caught the admin listener swallowing `/v1/channel-ws` under bearer-only
/// auth and 401-ing the TUI.
async fn connect_register_with_channel_token(
    port: u16,
    channel_token: &str,
    channel_type: ChannelType,
) -> Result<tokio_tungstenite::WebSocketStream<TcpStream>, Box<dyn std::error::Error + Send + Sync>>
{
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let stream = TcpStream::connect(addr).await?;
    let url = format!("ws://127.0.0.1:{port}/v1/channel-ws");
    let mut request = url.into_client_request()?;
    request
        .headers_mut()
        .insert(CHANNEL_TOKEN_HEADER, HeaderValue::from_str(channel_token)?);
    let (mut ws, _) = client_async(request, stream).await?;

    let frame = Frame::Register {
        token: String::new(),
        channel_type,
    };
    ws.send(WsMessage::Binary(wire::encode(&frame)?)).await?;

    let next = match tokio::time::timeout(Duration::from_secs(2), ws.next()).await {
        Ok(Some(Ok(msg))) => msg,
        Ok(Some(Err(e))) => return Err(format!("ws read error: {e}").into()),
        Ok(None) => return Err("peer closed before RegisterAck".into()),
        Err(_) => return Err("RegisterAck timeout".into()),
    };
    match next {
        WsMessage::Binary(bytes) => match wire::decode(&bytes)? {
            Frame::RegisterAck { ok: true, .. } => Ok(ws),
            Frame::RegisterAck { ok: false, reason } => {
                Err(format!("RegisterAck rejected: {}", reason.unwrap_or_default()).into())
            }
            other => Err(format!("expected RegisterAck, got {other:?}").into()),
        },
        other => Err(format!("expected Binary RegisterAck, got {other:?}").into()),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tui_channel_token_attaches_over_the_admin_listener() {
    let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
    let cfg = ChannelsConfig::default();
    boot::install_channels(&tg.deps.channel_registry, &cfg, &tg.deps.ask_channels)
        .expect("install");

    let shutdown = tg.shutdown.clone();
    let (port, server_handle) = start_admin_ws_server(&tg.deps, shutdown.clone())
        .await
        .expect("bind admin server");

    // Mirrors what `baybo gateway start` registers before it publishes the
    // token to the vault.
    let handle = tg.deps.channel_tokens.mint(ClientIdentity {
        pid: std::process::id(),
        label: TUI_CLIENT_LABEL.to_string(),
        bound_channel_type: None,
    });

    let mut client = connect_register_with_channel_token(port, handle.token(), ChannelType::tui())
        .await
        .expect("TUI channel-token handshake over the admin listener");

    let tui_channel = tg
        .deps
        .channel_registry
        .get(&ChannelType::tui())
        .expect("tui channel installed");
    assert_eq!(tui_channel.connection_count(), 1);

    client.close(None).await.expect("close client");
    shutdown.trigger();
    let _ = server_handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_listener_rejects_unknown_and_non_tui_channel_tokens() {
    let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
    let cfg = ChannelsConfig::default();
    boot::install_channels(&tg.deps.channel_registry, &cfg, &tg.deps.ask_channels)
        .expect("install");

    let shutdown = tg.shutdown.clone();
    let (port, server_handle) = start_admin_ws_server(&tg.deps, shutdown.clone())
        .await
        .expect("bind admin server");

    let unknown = connect_register_with_channel_token(port, "deadbeef", ChannelType::tui())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        unknown.contains("401"),
        "a token absent from the table must 401: {unknown}",
    );

    // Sidecar tokens are loopback-only: they live in the same table but must
    // not authenticate over the admin bind, which may be a public interface.
    let sidecar = tg.deps.channel_tokens.mint(ClientIdentity {
        pid: std::process::id(),
        label: "sidecar-telegram".to_string(),
        bound_channel_type: Some(ChannelType::telegram().to_string()),
    });
    let refused =
        connect_register_with_channel_token(port, sidecar.token(), ChannelType::telegram())
            .await
            .unwrap_err()
            .to_string();
    assert!(
        refused.contains("401"),
        "a sidecar token must not authenticate on the admin listener: {refused}",
    );

    shutdown.trigger();
    let _ = server_handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_token_attaches_web_chat_and_receives_dispatch() {
    let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;

    // Eagerly install the http channel — production wires this from
    // ChannelsConfig at boot via `baybo_gateway::channel::boot`.
    let cfg = ChannelsConfig::default();
    boot::install_channels(&tg.deps.channel_registry, &cfg, &tg.deps.ask_channels)
        .expect("install");

    let channel_registry = Arc::clone(&tg.deps.channel_registry);
    let shutdown = tg.shutdown.clone();
    let (port, server_handle) = start_admin_ws_server(&tg.deps, shutdown.clone())
        .await
        .expect("bind admin server");

    let mut client = connect_register(port, &tg.deps.admin_token, ChannelType::owner())
        .await
        .expect("WS handshake");

    let http_channel = channel_registry
        .get(&ChannelType::owner())
        .expect("owner pool channel installed");
    assert_eq!(http_channel.kind(), ChannelKind::Subscribed);
    // One connection attached after the handshake.
    assert_eq!(http_channel.connection_count(), 1);

    // Subscribe to a session.
    send_frame(
        &mut client,
        Frame::Subscribe {
            session_id: "sess-1".into(),
        },
    )
    .await
    .expect("send Subscribe");

    // Drain the snapshot frame the gateway sends right after Subscribe
    // and use it as the "subscribe processed" signal — `has_subscribers`
    // is true as soon as the snapshot lands on the wire.
    expect_idle_subscribe_state(&mut client, "sess-1").await;
    assert!(http_channel.has_subscribers(&baybo_model::SessionId::from("sess-1")));

    // Server-side dispatch reaches the subscribed client.
    let outgoing = OutgoingMessage {
        session_id: "sess-1".into(),
        user_id: WEB_OPERATOR_USER_ID.into(),
        channel: ChannelType::owner(),
        content: vec![ContentBlock::Text("hello".into())],
        reply_to: None,
        metadata: MessageMetadata::default(),
        ordinal: Some(7),
    };
    http_channel.dispatch_agent(outgoing.into());

    let frame = recv_frame_skip_activity(&mut client, Duration::from_secs(2))
        .await
        .expect("client received dispatched message");
    match frame {
        Frame::Message(WireMessage {
            content,
            session_id,
            role,
            ..
        }) => {
            assert_eq!(content, "hello");
            assert_eq!(session_id, "sess-1");
            assert!(matches!(role, MessageRole::Assistant));
        }
        other => panic!("expected Message frame, got {other:?}"),
    }

    drop(client);
    shutdown.trigger();
    let _ = server_handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn device_auth_registers_on_the_owner_channel() {
    let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
    let cfg = ChannelsConfig::default();
    boot::install_channels(&tg.deps.channel_registry, &cfg, &tg.deps.ask_channels)
        .expect("install");

    let shutdown = tg.shutdown.clone();
    let (port, server_handle) = start_admin_ws_server(&tg.deps, shutdown.clone())
        .await
        .expect("bind admin server");

    let device_key = device_proto::delegation::generate_signing_key();
    let device_id = device_proto::delegation::device_id_for(&device_key.verifying_key());
    let mut client = connect_register_with_device_header(
        port,
        &tg.deps.admin_token,
        ChannelType::owner(),
        Some(&device_id),
    )
    .await
    .expect("device WS handshake");

    // A device-authed connection attaches to the shared `owner` chat channel.
    let device_channel = tg
        .deps
        .channel_registry
        .get(&ChannelType::owner())
        .expect("owner channel installed");
    assert_eq!(device_channel.kind(), ChannelKind::Subscribed);
    assert_eq!(device_channel.connection_count(), 1);

    // Containment: a device token can only claim `owner`, never another
    // channel's stream.
    let rejected = connect_register_with_device_header(
        port,
        &tg.deps.admin_token,
        ChannelType::telegram(),
        Some(&device_id),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        rejected.contains("device token must register as channel_type 'owner'"),
        "device identity must not be allowed to claim another channel: {rejected}",
    );

    client.close(None).await.expect("close client");
    shutdown.trigger();
    let _ = server_handle.await;
}

/// A reconnecting / freshly-opening client recovers the durable planning
/// checklist from the `SubscribeState` bundle's `tasks` half (without
/// waiting for an agent turn), so a reload / cache eviction re-hydrates
/// the list.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_hydrates_durable_task_list_snapshot() {
    let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
    let cfg = ChannelsConfig::default();
    boot::install_channels(&tg.deps.channel_registry, &cfg, &tg.deps.ask_channels)
        .expect("install");

    // Seed a session with one durable task.
    let user = User {
        id: WEB_OPERATOR_USER_ID.into(),
        name: None,
        channel: ChannelType::owner(),
    };
    let session = tg
        .deps
        .session_manager
        .create_session(user, ChannelType::owner())
        .await
        .expect("create session");
    let now = chrono::Utc::now();
    let task = baybo_model::Task {
        id: baybo_model::TaskId::new(),
        subject: "write the table".into(),
        description: "create session_tasks".into(),
        status: baybo_model::TaskStatus::InProgress,
        depends_on: Vec::new(),
        created_at: now,
        updated_at: now,
    };
    tg.deps
        .stores
        .task
        .create(&session.id, &task)
        .await
        .expect("seed task");

    let shutdown = tg.shutdown.clone();
    let (port, server_handle) = start_admin_ws_server(&tg.deps, shutdown.clone())
        .await
        .expect("bind admin server");

    let mut client = connect_register(port, &tg.deps.admin_token, ChannelType::owner())
        .await
        .expect("WS handshake");

    send_frame(
        &mut client,
        Frame::Subscribe {
            session_id: session.id.clone(),
        },
    )
    .await
    .expect("send Subscribe");

    // The one SubscribeState bundle carries the durable checklist.
    let frame = recv_frame(&mut client, Duration::from_secs(1))
        .await
        .expect("SubscribeState after Subscribe");
    match frame {
        Frame::SubscribeState {
            session_id, tasks, ..
        } => {
            assert_eq!(session_id, session.id);
            assert_eq!(tasks.len(), 1);
            assert_eq!(tasks[0].subject, "write the table");
            assert_eq!(tasks[0].status, "in_progress");
        }
        other => panic!("expected SubscribeState, got {other:?}"),
    }

    drop(client);
    shutdown.trigger();
    let _ = server_handle.await;
}

/// A late joiner (new tab, reconnect) learns whether a turn is in flight
/// from the `SubscribeState` bundle's `turn` half, derived from the turn
/// store on every `Subscribe` — `active: false` on an idle session,
/// `active: true` with the start instant while a turn-kind turn is
/// non-terminal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_hydrates_turn_state_snapshot() {
    let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
    let cfg = ChannelsConfig::default();
    boot::install_channels(&tg.deps.channel_registry, &cfg, &tg.deps.ask_channels)
        .expect("install");

    let user = User {
        id: WEB_OPERATOR_USER_ID.into(),
        name: None,
        channel: ChannelType::owner(),
    };
    let session = tg
        .deps
        .session_manager
        .create_session(user, ChannelType::owner())
        .await
        .expect("create session");

    let shutdown = tg.shutdown.clone();
    let (port, server_handle) = start_admin_ws_server(&tg.deps, shutdown.clone())
        .await
        .expect("bind admin server");

    let expect_bundle_turn = |frame: Frame, want_active: bool| match frame {
        Frame::SubscribeState {
            session_id, turn, ..
        } => {
            assert_eq!(session_id, session.id);
            assert_eq!(turn.active, want_active);
            assert_eq!(
                turn.started_at.is_some(),
                want_active,
                "started_at iff active"
            );
        }
        other => panic!("expected SubscribeState, got {other:?}"),
    };

    // Idle session: the bundle's turn half is a definitive `active: false`.
    let mut tab_a = connect_register(port, &tg.deps.admin_token, ChannelType::owner())
        .await
        .expect("WS handshake");
    send_frame(
        &mut tab_a,
        Frame::Subscribe {
            session_id: session.id.clone(),
        },
    )
    .await
    .expect("send Subscribe");
    let frame = recv_frame(&mut tab_a, Duration::from_secs(1))
        .await
        .expect("SubscribeState after Subscribe");
    expect_bundle_turn(frame, false);

    // Turn in flight (a non-terminal UserChat turn): a fresh tab's
    // bundle reports it active, with the start instant.
    let turn = tg
        .deps
        .turn_lifecycle
        .start_turn(
            session.id.clone(),
            baybo_model::TriggerKind::User,
            baybo_turn::TurnInput::UserChat(baybo_turn::ContentInput { content: vec![] }),
            None,
        )
        .await
        .expect("start turn");
    tg.deps
        .turn_lifecycle
        .start(&turn.id)
        .await
        .expect("turn → InProgress");

    let mut tab_b = connect_register(port, &tg.deps.admin_token, ChannelType::owner())
        .await
        .expect("WS handshake (tab b)");
    send_frame(
        &mut tab_b,
        Frame::Subscribe {
            session_id: session.id.clone(),
        },
    )
    .await
    .expect("send Subscribe (tab b)");
    let frame = recv_frame(&mut tab_b, Duration::from_secs(1))
        .await
        .expect("SubscribeState after Subscribe (tab b)");
    expect_bundle_turn(frame, true);

    drop(tab_a);
    drop(tab_b);
    shutdown.trigger();
    let _ = server_handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_subscribers_to_same_session_both_receive_dispatch() {
    let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
    let cfg = ChannelsConfig::default();
    boot::install_channels(&tg.deps.channel_registry, &cfg, &tg.deps.ask_channels)
        .expect("install");

    let channel_registry = Arc::clone(&tg.deps.channel_registry);
    let shutdown = tg.shutdown.clone();
    let (port, server_handle) = start_admin_ws_server(&tg.deps, shutdown.clone())
        .await
        .expect("bind admin server");

    let mut tab_a = connect_register(port, &tg.deps.admin_token, ChannelType::owner())
        .await
        .expect("tab A handshake");
    let mut tab_b = connect_register(port, &tg.deps.admin_token, ChannelType::owner())
        .await
        .expect("tab B handshake");

    let http_channel = channel_registry
        .get(&ChannelType::owner())
        .expect("owner pool channel");
    assert_eq!(http_channel.connection_count(), 2);

    send_frame(
        &mut tab_a,
        Frame::Subscribe {
            session_id: "shared".into(),
        },
    )
    .await
    .expect("tab A subscribe");
    send_frame(
        &mut tab_b,
        Frame::Subscribe {
            session_id: "shared".into(),
        },
    )
    .await
    .expect("tab B subscribe");
    expect_idle_subscribe_state(&mut tab_a, "shared").await;
    expect_idle_subscribe_state(&mut tab_b, "shared").await;

    http_channel.dispatch_agent(AgentOutput {
        session_id: "shared".into(),
        user_id: WEB_OPERATOR_USER_ID.into(),
        channel: ChannelType::owner(),
        event: AgentEvent::AnswerDelta("stream chunk".into()),
    });

    let a = recv_frame_skip_activity(&mut tab_a, Duration::from_secs(2))
        .await
        .expect("tab A received");
    let b = recv_frame_skip_activity(&mut tab_b, Duration::from_secs(2))
        .await
        .expect("tab B received");
    for (label, frame) in [("A", a), ("B", b)] {
        match frame {
            Frame::AnswerDelta {
                session_id, text, ..
            } => {
                assert_eq!(session_id, "shared", "tab {label} session id");
                assert_eq!(text, "stream chunk", "tab {label} text");
            }
            other => panic!("tab {label} expected AnswerDelta, got {other:?}"),
        }
    }

    drop(tab_a);
    drop(tab_b);
    shutdown.trigger();
    let _ = server_handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsubscribed_session_does_not_receive_dispatch() {
    let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
    let cfg = ChannelsConfig::default();
    boot::install_channels(&tg.deps.channel_registry, &cfg, &tg.deps.ask_channels)
        .expect("install");

    let channel_registry = Arc::clone(&tg.deps.channel_registry);
    let shutdown = tg.shutdown.clone();
    let (port, server_handle) = start_admin_ws_server(&tg.deps, shutdown.clone())
        .await
        .expect("bind admin server");

    let mut client = connect_register(port, &tg.deps.admin_token, ChannelType::owner())
        .await
        .expect("handshake");
    send_frame(
        &mut client,
        Frame::Subscribe {
            session_id: "interesting".into(),
        },
    )
    .await
    .expect("subscribe");
    expect_idle_subscribe_state(&mut client, "interesting").await;

    let http_channel = channel_registry
        .get(&ChannelType::owner())
        .expect("owner pool channel");
    // Dispatch a content frame (Notice) to an unrelated session. The
    // session-scoped fan-out drops it for this connection because it
    // isn't subscribed. Separately, the http channel's activity
    // observer fires a `SessionActivity` broadcast to every
    // connection regardless of subscription — that's the deliberate
    // sidebar signal — so we should receive exactly the pulse and
    // *nothing else*.
    http_channel.dispatch_agent(AgentOutput {
        session_id: "unrelated".into(),
        user_id: String::new(),
        channel: ChannelType::owner(),
        event: AgentEvent::Notice {
            level: baybo_channels::NoticeLevel::Info,
            text: "for some other tab".into(),
            mid_turn: false,
            durable_id: None,
        },
    });

    let activity = recv_frame(&mut client, Duration::from_secs(1))
        .await
        .expect("sidebar activity pulse");
    match activity {
        Frame::SessionActivity {
            session_id, source, ..
        } => {
            assert_eq!(session_id.as_str(), "unrelated", "activity session id");
            assert!(
                matches!(source, baybo_channels::wire::ActivityKind::Assistant),
                "activity source: {source:?}",
            );
        }
        other => panic!("expected SessionActivity pulse, got {other:?}"),
    }
    // Now confirm the actual Notice content frame doesn't follow —
    // subscription-gated fan-out filters it for this connection.
    let result = tokio::time::timeout(Duration::from_millis(200), client.next()).await;
    assert!(
        result.is_err(),
        "subscription-gated content frame should not reach unsubscribed connection"
    );

    drop(client);
    shutdown.trigger();
    let _ = server_handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_list_broadcast_reaches_every_web_tab() {
    // Web sidebar sync model: when any tab creates / hides / unhides a
    // chat session (or its `last_active` bumps), the gateway pushes
    // `Frame::SessionUpdated` with a sparse `SessionPatch` to every
    // connection on the `http` channel — including connections
    // subscribed to a *different* session, and connections that haven't
    // subscribed to any session at all. This is the contract the
    // sidebar relies on to converge across browsers / devices without
    // polling.
    let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
    let cfg = ChannelsConfig::default();
    boot::install_channels(&tg.deps.channel_registry, &cfg, &tg.deps.ask_channels)
        .expect("install");

    let channel_registry = Arc::clone(&tg.deps.channel_registry);
    let shutdown = tg.shutdown.clone();
    let (port, server_handle) = start_admin_ws_server(&tg.deps, shutdown.clone())
        .await
        .expect("bind admin server");

    // Two tabs, two personas:
    //   * subscriber — attached and subscribed to "sess-x"
    //   * bystander  — attached but never subscribed
    let mut subscriber = connect_register(port, &tg.deps.admin_token, ChannelType::owner())
        .await
        .expect("subscriber handshake");
    let mut bystander = connect_register(port, &tg.deps.admin_token, ChannelType::owner())
        .await
        .expect("bystander handshake");

    send_frame(
        &mut subscriber,
        Frame::Subscribe {
            session_id: "sess-x".into(),
        },
    )
    .await
    .expect("send Subscribe");
    expect_idle_subscribe_state(&mut subscriber, "sess-x").await;

    let http_channel = channel_registry
        .get(&ChannelType::owner())
        .expect("owner pool channel");
    let created_at = chrono::Utc::now();
    http_channel
        .as_subscribed()
        .expect("http channel is Subscribed")
        .broadcast_session_patch(
            "new-session".into(),
            SessionPatch {
                created_at: Some(created_at),
                last_active: Some(created_at),
                hidden: Some(false),
                pinned: Some(false),
                archived: Some(false),
                folder_id: None,
                title: None,
                awaiting_human: None,
            },
        );

    for (label, ws) in [
        ("subscriber", &mut subscriber),
        ("bystander", &mut bystander),
    ] {
        let frame = recv_frame(ws, Duration::from_secs(2))
            .await
            .unwrap_or_else(|e| panic!("{label} did not receive frame: {e}"));
        match frame {
            Frame::SessionUpdated { session_id, patch } => {
                assert_eq!(session_id, "new-session", "{label}: session_id");
                assert_eq!(patch.created_at, Some(created_at), "{label}: created_at");
                assert_eq!(patch.last_active, Some(created_at), "{label}: last_active");
                assert_eq!(patch.hidden, Some(false), "{label}: hidden");
            }
            other => panic!("{label}: expected SessionUpdated, got {other:?}"),
        }
    }

    drop(subscriber);
    drop(bystander);
    shutdown.trigger();
    let _ = server_handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn renaming_a_conversation_reaches_a_tab_that_never_opened_it() {
    // The rename endpoint's whole cross-client story is one fire-and-forget
    // `broadcast_session_patch` call with an early return when no channel is
    // installed — nothing surfaces an error if it silently does nothing. This
    // drives the real `PUT` over HTTP and asserts a tab parked on its
    // conversation list (subscribed to nothing) sees the new title, which is
    // also what would catch a future swap to the all-channels title sink.
    let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
    boot::install_channels(
        &tg.deps.channel_registry,
        &ChannelsConfig::default(),
        &tg.deps.ask_channels,
    )
    .expect("install");

    let shutdown = tg.shutdown.clone();
    let (port, server_handle) = start_admin_ws_server(&tg.deps, shutdown.clone())
        .await
        .expect("bind admin server");

    let mut bystander = connect_register(port, &tg.deps.admin_token, ChannelType::owner())
        .await
        .expect("bystander handshake");

    let http = reqwest::Client::new();
    let created: serde_json::Value = http
        .post(format!("http://127.0.0.1:{port}/v1/chat/sessions"))
        .bearer_auth(&tg.deps.admin_token)
        .send()
        .await
        .expect("create session")
        .json()
        .await
        .expect("create session body");
    let session_id = created["session_id"]
        .as_str()
        .expect("session_id")
        .to_owned();

    // Creating the session broadcasts its own patch; the rename is the next
    // one on the wire.
    let frame = recv_frame(&mut bystander, Duration::from_secs(2))
        .await
        .expect("bystander receives the create patch");
    assert!(
        matches!(frame, Frame::SessionUpdated { .. }),
        "expected the create patch, got {frame:?}"
    );

    let status = http
        .put(format!(
            "http://127.0.0.1:{port}/v1/chat/sessions/{session_id}/title"
        ))
        .bearer_auth(&tg.deps.admin_token)
        .json(&serde_json::json!({ "title": "  Renamed   from\tanother tab " }))
        .send()
        .await
        .expect("rename")
        .status();
    assert_eq!(status, reqwest::StatusCode::NO_CONTENT);

    let frame = recv_frame(&mut bystander, Duration::from_secs(2))
        .await
        .expect("bystander receives the rename patch");
    match frame {
        Frame::SessionUpdated {
            session_id: id,
            patch,
        } => {
            assert_eq!(id, session_id);
            // The normalized title, not what the client submitted — otherwise
            // this tab renders a name the next list pull silently rewrites.
            assert_eq!(patch.title.as_deref(), Some("Renamed from another tab"));
        }
        other => panic!("expected SessionUpdated, got {other:?}"),
    }

    drop(bystander);
    shutdown.trigger();
    let _ = server_handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_gate_marks_the_session_for_an_unsubscribed_client() {
    // The reason the mark is a broadcast patch and not `ApprovalRequested`:
    // the prompt frame only reaches connections subscribed to the call's
    // session, but the client that needs to know which chat to open is the one
    // parked on its conversation list, subscribed to nothing at all.
    //
    // And the clear must not depend on a decision: an ask abandoned without an
    // answer carries none, so the queue's own edge is what retires the mark.
    let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
    boot::install_channels(
        &tg.deps.channel_registry,
        &ChannelsConfig::default(),
        &tg.deps.ask_channels,
    )
    .expect("install");

    let channel_registry = Arc::clone(&tg.deps.channel_registry);
    let shutdown = tg.shutdown.clone();
    let (port, server_handle) = start_admin_ws_server(&tg.deps, shutdown.clone())
        .await
        .expect("bind admin server");

    let mut bystander = connect_register(port, &tg.deps.admin_token, ChannelType::owner())
        .await
        .expect("bystander handshake");

    let channel = channel_registry
        .get(&ChannelType::owner())
        .expect("owner channel");
    let gate = channel.approval_gate().expect("owner channel has a gate");
    // The ask ledger keys on the session row.
    tg.deps
        .session_manager
        .get_or_create(
            &"sess-blocked".into(),
            baybo_model::User {
                id: "owner".into(),
                name: None,
                channel: ChannelType::owner(),
            },
            ChannelType::owner(),
        )
        .await
        .expect("persist the session");
    let req = baybo_tools::ApprovalRequest {
        ask_id: "prompt-1".parse().unwrap(),
        tool_call_id: String::new(),
        session_id: "sess-blocked".into(),
        user_id: String::new(),
        tool: "Bash".into(),
        accesses: vec![],
        params_preview: String::new(),
        description: None,
    };
    let parked = tokio::spawn(async move {
        gate.request(
            req,
            baybo_tools::AskSite::for_test(),
            baybo_tools::AskCancel::never(),
        )
        .await
    });

    let frame = recv_frame(&mut bystander, Duration::from_secs(2))
        .await
        .expect("bystander receives the raise");
    match frame {
        Frame::SessionUpdated { session_id, patch } => {
            assert_eq!(session_id, "sess-blocked");
            assert_eq!(patch.awaiting_human, Some(true));
        }
        other => panic!("expected SessionUpdated, got {other:?}"),
    }

    tg.deps
        .human_asks
        .resolve(
            &"prompt-1".parse().expect("ask id"),
            baybo_model::human_ask::AskResolution::Approval(baybo_tools::ApprovalDecision::Deny),
        )
        .await
        .expect("resolve through the ledger");
    assert_eq!(
        parked.await.expect("gate task"),
        baybo_tools::ApprovalOutcome::answered(baybo_tools::ApprovalDecision::Deny)
    );

    let frame = recv_frame(&mut bystander, Duration::from_secs(2))
        .await
        .expect("bystander receives the clear");
    match frame {
        Frame::SessionUpdated { session_id, patch } => {
            assert_eq!(session_id, "sess-blocked");
            assert_eq!(patch.awaiting_human, Some(false));
        }
        other => panic!("expected SessionUpdated, got {other:?}"),
    }

    drop(bystander);
    shutdown.trigger();
    let _ = server_handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_activity_pulse_reaches_unsubscribed_tab() {
    // The whole point of `Frame::SessionActivity`: a tab that's not
    // subscribed to session F still gets a cheap unread signal when
    // F sees activity, without paying for F's full content stream.
    // This exercises both directions through the same dispatch
    // observer: a UserEcho produces `ActivityKind::User`; a completed
    // agent `Message` produces `ActivityKind::Assistant` (mid-turn
    // streaming events like AnswerDelta deliberately don't pulse).
    let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
    let cfg = ChannelsConfig::default();
    boot::install_channels(&tg.deps.channel_registry, &cfg, &tg.deps.ask_channels)
        .expect("install");

    let channel_registry = Arc::clone(&tg.deps.channel_registry);
    let shutdown = tg.shutdown.clone();
    let (port, server_handle) = start_admin_ws_server(&tg.deps, shutdown.clone())
        .await
        .expect("bind admin server");

    let mut client = connect_register(port, &tg.deps.admin_token, ChannelType::owner())
        .await
        .expect("handshake");

    let http_channel = channel_registry
        .get(&ChannelType::owner())
        .expect("owner pool channel");

    // Assistant-side: dispatch the turn's terminal Message for a session the
    // client never subscribed to. The content frame drops on the floor for
    // this connection; the activity pulse broadcasts to every http tab. (A
    // mid-turn AnswerDelta would NOT pulse — only a completed emission does.)
    http_channel.dispatch_agent(
        OutgoingMessage {
            session_id: "sess-bg".into(),
            user_id: String::new(),
            channel: ChannelType::owner(),
            content: vec![ContentBlock::Text("agent reply".into())],
            reply_to: None,
            metadata: MessageMetadata::default(),
            ordinal: None,
        }
        .into(),
    );
    let activity = recv_frame(&mut client, Duration::from_secs(1))
        .await
        .expect("assistant activity pulse");
    match activity {
        Frame::SessionActivity {
            session_id, source, ..
        } => {
            assert_eq!(session_id.as_str(), "sess-bg", "assistant pulse session id");
            assert!(
                matches!(source, baybo_channels::wire::ActivityKind::Assistant),
                "expected Assistant source, got {source:?}",
            );
        }
        other => panic!("expected SessionActivity, got {other:?}"),
    }

    // User-side: a UserEcho also runs through the same observer. Drive
    // it via `SubscribedView::echo_inbound`, which dispatches a
    // `SessionEvent::UserEcho` — exactly the path the WS receive loop
    // takes when the agent router forwards an inbound `Frame::Message`.
    let incoming = baybo_channels::IncomingMessage {
        message: baybo_channels::Message {
            id: "msg-1".into(),
            session_id: "sess-bg".into(),
            channel: ChannelType::owner(),
            sender: baybo_model::User {
                id: WEB_OPERATOR_USER_ID.into(),
                name: None,
                channel: ChannelType::owner(),
            },
            content: vec![baybo_model::ContentBlock::Text("user typed".into())],
            timestamp: chrono::Utc::now(),
            reply_to: None,
            metadata: baybo_model::MessageMetadata::default(),
        },
        platform_msg_id: String::new(),
        bot_id: String::new(),
    };
    // No throttle wait needed: `SessionPulse` keys `last_sent` on
    // `(SessionId, ActivityKind)`, so this User pulse sits in a different
    // bucket from the Assistant one above and cannot be coalesced into it.
    http_channel
        .as_subscribed()
        .expect("http channel is Subscribed")
        .echo_inbound(incoming);
    let activity = recv_frame(&mut client, Duration::from_secs(1))
        .await
        .expect("user activity pulse");
    match activity {
        Frame::SessionActivity {
            session_id, source, ..
        } => {
            assert_eq!(session_id.as_str(), "sess-bg", "user pulse session id");
            assert!(
                matches!(source, baybo_channels::wire::ActivityKind::User),
                "expected User source, got {source:?}",
            );
        }
        other => panic!("expected SessionActivity, got {other:?}"),
    }

    drop(client);
    shutdown.trigger();
    let _ = server_handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_platform_msg_id_drops_retry_on_subscribed_channel() {
    // Idempotent Send: a web tab that double-sends — same Send button
    // hit twice in flight, or the WS dropped between send and echo and
    // the user retried — provides the same `platform_msg_id` on every
    // attempt. The gateway's `InboundDedup` rejects every attempt past
    // the first inside its recency window, so the router sees a single
    // inbound and the agent doesn't pay for two turns.
    let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
    let cfg = ChannelsConfig::default();
    boot::install_channels(&tg.deps.channel_registry, &cfg, &tg.deps.ask_channels)
        .expect("install");

    let shutdown = tg.shutdown.clone();
    let mut incoming_rx = tg.incoming_rx;
    let (port, server_handle) = start_admin_ws_server(&tg.deps, shutdown.clone())
        .await
        .expect("bind admin server");

    let mut client = connect_register(port, &tg.deps.admin_token, ChannelType::owner())
        .await
        .expect("handshake");
    send_frame(
        &mut client,
        Frame::Subscribe {
            session_id: "sess-dedup".into(),
        },
    )
    .await
    .expect("send Subscribe");
    expect_idle_subscribe_state(&mut client, "sess-dedup").await;

    let send_msg = |id: &str, content: &str| WireMessage {
        content: content.into(),
        session_id: "sess-dedup".into(),
        user_id: WEB_OPERATOR_USER_ID.into(),
        channel_type: ChannelType::owner(),
        bot_id: String::new(),
        attachments: Vec::new(),
        platform_msg_id: id.into(),
        role: MessageRole::User,
        ordinal: None,
    };

    send_frame(&mut client, Frame::Message(send_msg("m1", "first")))
        .await
        .expect("send #1");
    send_frame(
        &mut client,
        Frame::Message(send_msg("m1", "retry of first")),
    )
    .await
    .expect("send #2");
    send_frame(&mut client, Frame::Message(send_msg("m2", "third")))
        .await
        .expect("send #3");

    let mut delivered: Vec<String> = Vec::new();
    for _ in 0..2 {
        let inbound = tokio::time::timeout(Duration::from_secs(2), incoming_rx.recv())
            .await
            .expect("router intake delivery timeout")
            .expect("router intake channel closed");
        let RouterInbound::One(msg) = inbound else {
            panic!("expected a single inbound message, got a batch");
        };
        let body = msg
            .message
            .content
            .iter()
            .filter_map(|b| {
                if let ContentBlock::Text(t) = b {
                    Some(t.clone())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("");
        delivered.push(body);
    }
    assert_eq!(
        delivered,
        vec!["first".to_string(), "third".to_string()],
        "dedup must drop the retry; first + third reach the router",
    );

    // The retry frame must not produce a third intake. A short read
    // timeout after the two real deliveries proves nothing is queued
    // behind them.
    let extra = tokio::time::timeout(Duration::from_millis(200), incoming_rx.recv()).await;
    assert!(
        extra.is_err(),
        "duplicate platform_msg_id leaked through to the router: {extra:?}",
    );

    drop(client);
    shutdown.trigger();
    let _ = server_handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persisted_retries_are_skipped_before_echo_and_ordered_batch_intake() {
    // The web "send every queued message at once" path: a single
    // `Frame::Messages` carrying N user rows must reach the router as ONE
    // `RouterInbound::Batch` (so the actor coalesces them into a single turn),
    // preserving order — never as N separate intakes that could race the
    // actor's coalescing window.
    let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
    let cfg = ChannelsConfig::default();
    boot::install_channels(&tg.deps.channel_registry, &cfg, &tg.deps.ask_channels)
        .expect("install");

    // The transcript survives a restart, the in-memory dedup window doesn't.
    let session = tg
        .deps
        .session_manager
        .create_session(
            User {
                id: WEB_OPERATOR_USER_ID.into(),
                name: None,
                channel: ChannelType::owner(),
            },
            ChannelType::owner(),
        )
        .await
        .unwrap();
    for id in ["old-single", "old-batch"] {
        let row =
            ChatMessage::user(vec![ContentBlock::Text("previous".into())]).with_platform_msg_id(id);
        tg.deps
            .session_manager
            .append_session_message(&session.id, &row)
            .await
            .unwrap();
    }

    let shutdown = tg.shutdown.clone();
    let mut incoming_rx = tg.incoming_rx;
    let (port, server_handle) = start_admin_ws_server(&tg.deps, shutdown.clone())
        .await
        .expect("bind admin server");

    let mut client = connect_register(port, &tg.deps.admin_token, ChannelType::owner())
        .await
        .expect("handshake");
    send_frame(
        &mut client,
        Frame::Subscribe {
            session_id: session.id.clone(),
        },
    )
    .await
    .expect("send Subscribe");
    expect_idle_subscribe_state(&mut client, session.id.as_str()).await;

    let msg = |id: &str, content: &str| WireMessage {
        content: content.into(),
        session_id: session.id.clone(),
        user_id: WEB_OPERATOR_USER_ID.into(),
        channel_type: ChannelType::owner(),
        bot_id: String::new(),
        attachments: Vec::new(),
        platform_msg_id: id.into(),
        role: MessageRole::User,
        ordinal: None,
    };
    send_frame(&mut client, Frame::Message(msg("old-single", "previous")))
        .await
        .unwrap();
    send_frame(
        &mut client,
        Frame::Messages {
            messages: vec![
                msg("a", "alpha"),
                msg("old-batch", "previous"),
                msg("b", "beta"),
                msg("c", "gamma"),
            ],
        },
    )
    .await
    .expect("send batch");

    for id in ["a", "b", "c"] {
        let frame = recv_frame_skip_activity(&mut client, Duration::from_secs(2))
            .await
            .expect("user echo");
        let Frame::Message(echo) = frame else {
            panic!("expected a user echo");
        };
        assert_eq!(echo.platform_msg_id, id);
    }

    let inbound = tokio::time::timeout(Duration::from_secs(2), incoming_rx.recv())
        .await
        .expect("router intake delivery timeout")
        .expect("router intake channel closed");
    let RouterInbound::Batch(batch) = inbound else {
        panic!("expected ONE RouterInbound::Batch, got a single message");
    };
    let bodies: Vec<String> = batch
        .iter()
        .map(|incoming| {
            incoming
                .message
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text(t) => Some(t.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("")
        })
        .collect();
    assert_eq!(
        bodies,
        vec!["alpha".to_string(), "beta".to_string(), "gamma".to_string()],
        "the batch must reach the router as one ordered group",
    );

    // The batch is a SINGLE intake — no second item follows it.
    let extra = tokio::time::timeout(Duration::from_millis(200), incoming_rx.recv()).await;
    assert!(
        extra.is_err(),
        "a batch must produce exactly one intake, not per-message ones: {extra:?}",
    );

    drop(client);
    shutdown.trigger();
    let _ = server_handle.await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_sends_one_state_bundle_and_replays_no_history() {
    // v2 contract: Subscribe never replays transcript rows — forward
    // recovery is the REST sync call. The only frame a subscriber gets
    // is the one SubscribeState bundle, stamped with the session's
    // newest persisted ordinal.
    let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
    let cfg = ChannelsConfig::default();
    boot::install_channels(&tg.deps.channel_registry, &cfg, &tg.deps.ask_channels)
        .expect("install");

    let session_manager = Arc::clone(&tg.deps.session_manager);
    let user = User {
        id: WEB_OPERATOR_USER_ID.into(),
        name: None,
        channel: ChannelType::owner(),
    };
    let session = session_manager
        .create_session(user, ChannelType::owner())
        .await
        .expect("create session");

    let rows: &[ChatMessage] = &[
        ChatMessage::user(vec![ContentBlock::Text("hi".into())])
            .with_platform_msg_id("device-msg-0"),
        ChatMessage::assistant(vec![ContentBlock::Text("hello there".into())]),
        ChatMessage::user(vec![ContentBlock::Text("how are you".into())])
            .with_platform_msg_id("device-msg-2"),
    ];
    for msg in rows {
        session_manager
            .append_session_message(&session.id, msg)
            .await
            .expect("append");
    }

    let shutdown = tg.shutdown.clone();
    let (port, server_handle) = start_admin_ws_server(&tg.deps, shutdown.clone())
        .await
        .expect("bind admin server");

    let mut client = connect_register(port, &tg.deps.admin_token, ChannelType::owner())
        .await
        .expect("handshake");

    send_frame(
        &mut client,
        Frame::Subscribe {
            session_id: session.id.clone(),
        },
    )
    .await
    .expect("send Subscribe");

    let bundle = expect_idle_subscribe_state(&mut client, session.id.as_str()).await;
    match bundle {
        Frame::SubscribeState { as_of_ordinal, .. } => {
            assert_eq!(
                as_of_ordinal,
                Some(2),
                "bundle stamps the newest persisted ordinal"
            );
        }
        other => panic!("expected SubscribeState, got {other:?}"),
    }

    // Nothing else follows — history is never replayed on subscribe.
    let extra = recv_frame(&mut client, Duration::from_millis(300)).await;
    assert!(
        extra.is_err(),
        "subscribe must not replay history; got {extra:?}",
    );

    drop(client);
    shutdown.trigger();
    let _ = server_handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn device_auth_subscribes_to_a_web_created_session() {
    // Web and device are one owner: both register on the `owner` channel, so a
    // device-authed connection can Subscribe to a session the web operator
    // created and is accepted with a normal `SubscribeState` bundle.
    let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
    let cfg = ChannelsConfig::default();
    boot::install_channels(&tg.deps.channel_registry, &cfg, &tg.deps.ask_channels)
        .expect("install");

    let session_manager = Arc::clone(&tg.deps.session_manager);
    let user = User {
        id: OWNER_USER_ID.into(),
        name: None,
        channel: ChannelType::owner(),
    };
    let session = session_manager
        .create_session(user, ChannelType::owner())
        .await
        .expect("create owner session");

    let shutdown = tg.shutdown.clone();
    let (port, server_handle) = start_admin_ws_server(&tg.deps, shutdown.clone())
        .await
        .expect("bind admin server");

    // A device-authed connection (device header) subscribes to the session.
    let device_key = device_proto::delegation::generate_signing_key();
    let device_id = device_proto::delegation::device_id_for(&device_key.verifying_key());
    let mut device_client = connect_register_with_device_header(
        port,
        &tg.deps.admin_token,
        ChannelType::owner(),
        Some(&device_id),
    )
    .await
    .expect("device WS handshake");

    send_frame(
        &mut device_client,
        Frame::Subscribe {
            session_id: session.id.clone(),
        },
    )
    .await
    .expect("send cross-surface Subscribe");

    // Accepted: the gateway answers with the SubscribeState bundle (not a
    // rejection Notice), and the device connection registers as a subscriber
    // on the shared owner channel.
    expect_idle_subscribe_state(&mut device_client, session.id.as_str()).await;
    let owner_channel = tg
        .deps
        .channel_registry
        .get(&ChannelType::owner())
        .expect("owner channel installed");
    assert!(
        owner_channel.has_subscribers(&session.id),
        "a device-authed connection must be able to subscribe to a web-created session",
    );

    drop(device_client);
    shutdown.trigger();
    let _ = server_handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_to_a_non_pool_session_is_rejected() {
    // The owner chat channel is `owner` only. A session on another Subscribed
    // channel (`tui`) stays isolated: a device Subscribe naming it is rejected
    // with an error Notice and never registers — the channel boundary the
    // scope gates still enforce for everything outside `owner`.
    let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
    let cfg = ChannelsConfig::default();
    boot::install_channels(&tg.deps.channel_registry, &cfg, &tg.deps.ask_channels)
        .expect("install");

    let session_manager = Arc::clone(&tg.deps.session_manager);
    let user = User {
        id: "tui-user".into(),
        name: None,
        channel: ChannelType::tui(),
    };
    let session = session_manager
        .create_session(user, ChannelType::tui())
        .await
        .expect("create tui session");

    let shutdown = tg.shutdown.clone();
    let (port, server_handle) = start_admin_ws_server(&tg.deps, shutdown.clone())
        .await
        .expect("bind admin server");

    let device_key = device_proto::delegation::generate_signing_key();
    let device_id = device_proto::delegation::device_id_for(&device_key.verifying_key());
    let mut device_client = connect_register_with_device_header(
        port,
        &tg.deps.admin_token,
        ChannelType::owner(),
        Some(&device_id),
    )
    .await
    .expect("device WS handshake");

    send_frame(
        &mut device_client,
        Frame::Subscribe {
            session_id: session.id.clone(),
        },
    )
    .await
    .expect("send out-of-pool Subscribe");

    let frame = recv_frame(&mut device_client, Duration::from_secs(1))
        .await
        .expect("rejection notice");
    match frame {
        Frame::Notice {
            session_id, level, ..
        } => {
            assert_eq!(session_id, session.id);
            assert_eq!(level, "error");
        }
        other => panic!("expected error Notice, got {other:?}"),
    }

    let owner_channel = tg
        .deps
        .channel_registry
        .get(&ChannelType::owner())
        .expect("owner pool channel installed");
    assert!(
        !owner_channel.has_subscribers(&session.id),
        "out-of-pool subscribe must not register",
    );

    drop(device_client);
    shutdown.trigger();
    let _ = server_handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_for_an_unsubscribed_session_is_nacked_with_a_notice() {
    // The drop itself is long-standing policy (a Subscribed-kind connection
    // must not inject into sessions it never subscribed); what this pins is
    // that the drop is no longer SILENT. A client wedged on a stale leg sends
    // into this gate believing `connected` — before the Notice, the only
    // symptom was a spinner that never resolved (the 2026-08-16 iOS
    // cold-start black hole, visible server-side as bursts of the
    // "not subscribed; dropping" warn at the outbox's 10s retry cadence).
    let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
    let cfg = ChannelsConfig::default();
    boot::install_channels(&tg.deps.channel_registry, &cfg, &tg.deps.ask_channels)
        .expect("install");

    let shutdown = tg.shutdown.clone();
    let mut incoming_rx = tg.incoming_rx;
    let (port, server_handle) = start_admin_ws_server(&tg.deps, shutdown.clone())
        .await
        .expect("bind admin server");

    let mut client = connect_register(port, &tg.deps.admin_token, ChannelType::owner())
        .await
        .expect("handshake");

    // No Subscribe for this session on this connection. Sent twice, as the
    // client outbox's retry cadence would.
    let void_message = |platform_msg_id: &str| {
        Frame::Message(WireMessage {
            content: "hello into the void".into(),
            session_id: "sess-never-subscribed".into(),
            user_id: WEB_OPERATOR_USER_ID.into(),
            channel_type: ChannelType::owner(),
            bot_id: String::new(),
            attachments: Vec::new(),
            platform_msg_id: platform_msg_id.into(),
            role: MessageRole::User,
            ordinal: None,
        })
    };
    send_frame(&mut client, void_message("m-void"))
        .await
        .expect("send unsubscribed message");
    send_frame(&mut client, void_message("m-void"))
        .await
        .expect("retry the unsubscribed message");

    let frame = recv_frame_skip_activity(&mut client, Duration::from_secs(2))
        .await
        .expect("NACK notice for the unsubscribed send");
    match frame {
        Frame::Notice {
            session_id, level, ..
        } => {
            assert_eq!(session_id, "sess-never-subscribed");
            assert_eq!(level, "error");
        }
        other => panic!("expected error Notice, got {other:?}"),
    }

    // The retry is NACKed only once per session per connection — a fresh
    // error card per outbox attempt would be noise — and dropped before
    // dedup / echo / router: nothing reaches the intake and no second
    // Notice follows.
    assert!(
        recv_frame_skip_activity(&mut client, Duration::from_millis(300))
            .await
            .is_err(),
        "the retry must not mint a second Notice",
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(300), incoming_rx.recv())
            .await
            .is_err(),
        "the dropped message must never reach the router",
    );

    drop(client);
    shutdown.trigger();
    let _ = server_handle.await;
}

/// A client answering a card goes through the ask manager: the decision is
/// claimed in the ledger, the parked call gets it, and every subscriber —
/// including the one that answered — receives one `AskResolved` carrying the
/// decision.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resolve_approval_frame_answers_through_the_ledger() {
    let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
    boot::install_channels(
        &tg.deps.channel_registry,
        &ChannelsConfig::default(),
        &tg.deps.ask_channels,
    )
    .expect("install");
    let session = tg
        .deps
        .session_manager
        .create_session(
            User {
                id: WEB_OPERATOR_USER_ID.into(),
                name: None,
                channel: ChannelType::owner(),
            },
            ChannelType::owner(),
        )
        .await
        .expect("create session");

    let shutdown = tg.shutdown.clone();
    let (port, server_handle) = start_admin_ws_server(&tg.deps, shutdown.clone())
        .await
        .expect("bind admin server");
    let mut client = connect_register(port, &tg.deps.admin_token, ChannelType::owner())
        .await
        .expect("WS handshake");
    send_frame(
        &mut client,
        Frame::Subscribe {
            session_id: session.id.clone(),
        },
    )
    .await
    .expect("send Subscribe");
    expect_idle_subscribe_state(&mut client, session.id.as_str()).await;

    let gate = tg
        .deps
        .channel_registry
        .get(&ChannelType::owner())
        .expect("owner channel")
        .approval_gate()
        .expect("gate");
    let req = baybo_tools::ApprovalRequest {
        ask_id: "prompt-ws".parse().unwrap(),
        tool_call_id: "use-ws".into(),
        session_id: session.id.clone(),
        user_id: WEB_OPERATOR_USER_ID.into(),
        tool: "Bash".into(),
        accesses: vec![],
        params_preview: "{}".into(),
        description: None,
    };
    let parked = tokio::spawn(async move {
        gate.request(
            req,
            baybo_tools::AskSite::for_test(),
            baybo_tools::AskCancel::never(),
        )
        .await
    });

    let mut saw_request = false;
    while !saw_request {
        match recv_frame_skip_activity(&mut client, Duration::from_secs(2))
            .await
            .expect("the raise")
        {
            Frame::ApprovalRequested { ask_id, .. } => {
                assert_eq!(ask_id, "prompt-ws");
                saw_request = true;
            }
            Frame::SessionUpdated { .. } => {}
            other => panic!("expected ApprovalRequested, got {other:?}"),
        }
    }

    send_frame(
        &mut client,
        Frame::ResolveApproval {
            ask_id: "prompt-ws".parse().unwrap(),
            decision: baybo_tools::ApprovalDecision::Approve,
        },
    )
    .await
    .expect("send ResolveApproval");
    assert_eq!(
        parked.await.expect("gate task"),
        baybo_tools::ApprovalOutcome::answered(baybo_tools::ApprovalDecision::Approve)
    );

    let mut closes = Vec::new();
    while closes.is_empty() {
        match recv_frame_skip_activity(&mut client, Duration::from_secs(2))
            .await
            .expect("the close")
        {
            Frame::SessionUpdated { .. } => {}
            other => closes.push(other),
        }
    }
    assert_eq!(
        closes,
        vec![Frame::AskResolved {
            ask_id: "prompt-ws".parse().unwrap(),
            outcome: wire::AskOutcomeKind::Answered,
            decision: Some(baybo_tools::ApprovalDecision::Approve),
        }]
    );
    let row = tg
        .deps
        .human_asks
        .get(&"prompt-ws".parse().expect("ask id"))
        .await
        .expect("get")
        .expect("row");
    assert!(row.resolved_at.is_some(), "the decision is in the ledger");

    drop(client);
    shutdown.trigger();
    let _ = server_handle.await;
}

/// Live question flow over WS: `QuestionAsked` reaches subscribed clients,
/// a late subscriber receives the card in `SubscribeState.pending_questions`,
/// `AnswerQuestion` (both `Answered` with blank-`other` normalization and
/// `Declined`) resolves through the ledger and broadcasts `AskResolved` with
/// `decision: None`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answer_question_frame_and_subscribe_state_pending_questions() {
    exercise_question_clients(ChannelType::owner()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tui_clients_restore_answer_and_close_a_shared_question() {
    exercise_question_clients(ChannelType::tui()).await;
}

async fn exercise_question_clients(channel: ChannelType) {
    use baybo_model::human_ask::{Question, QuestionAnswer, QuestionOption, QuestionRequest};

    let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
    boot::install_channels(
        &tg.deps.channel_registry,
        &ChannelsConfig::default(),
        &tg.deps.ask_channels,
    )
    .expect("install");
    let session = tg
        .deps
        .session_manager
        .create_session(
            User {
                id: WEB_OPERATOR_USER_ID.into(),
                name: None,
                channel: channel.clone(),
            },
            channel.clone(),
        )
        .await
        .expect("create session");

    let shutdown = tg.shutdown.clone();
    let (port, server_handle) = start_admin_ws_server(&tg.deps, shutdown.clone())
        .await
        .expect("bind admin server");
    let tui_token = (channel == ChannelType::tui()).then(|| {
        tg.deps.channel_tokens.mint(ClientIdentity {
            pid: std::process::id(),
            label: TUI_CLIENT_LABEL.to_string(),
            bound_channel_type: None,
        })
    });
    let subscribe = async || {
        let mut ws = if let Some(handle) = &tui_token {
            connect_register_with_channel_token(port, handle.token(), channel.clone())
                .await
                .expect("TUI handshake")
        } else {
            connect_register(port, &tg.deps.admin_token, channel.clone())
                .await
                .expect("owner handshake")
        };
        send_frame(
            &mut ws,
            Frame::Subscribe {
                session_id: session.id.clone(),
            },
        )
        .await
        .expect("subscribe");
        if channel == ChannelType::tui() {
            assert!(matches!(
                recv_frame(&mut ws, Duration::from_secs(2)).await.unwrap(),
                Frame::HistorySnapshot { .. }
            ));
        }
        ws
    };
    let mut tab_a = subscribe().await;
    expect_idle_subscribe_state(&mut tab_a, session.id.as_str()).await;

    let gate = tg
        .deps
        .channel_registry
        .get(&channel)
        .expect("installed channel")
        .question_gate()
        .expect("question gate");
    let questions = vec![Question {
        header: "Auth".into(),
        question: "Which auth strategy?".into(),
        options: vec![
            QuestionOption {
                label: "JWT".into(),
                description: "Stateless".into(),
            },
            QuestionOption {
                label: "Cookie".into(),
                description: "Stateful".into(),
            },
        ],
        multi_select: false,
    }];

    // 1. Answered flow + late subscriber `SubscribeState.pending_questions`.
    let gate_clone = Arc::clone(&gate);
    let q1 = baybo_tools::QuestionAsk {
        ask_id: "q-ws-1".parse().unwrap(),
        tool_call_id: "use-q-ws-1".into(),
        session_id: session.id.clone(),
        request: QuestionRequest {
            questions: questions.clone(),
        },
    };
    let site = baybo_tools::AskSite {
        channel: channel.clone(),
        ..baybo_tools::AskSite::for_test()
    };
    let first_site = site.clone();
    let parked1 = tokio::spawn(async move {
        gate_clone
            .ask(q1, first_site, baybo_tools::AskCancel::never())
            .await
    });

    loop {
        match recv_frame_skip_activity(&mut tab_a, Duration::from_secs(2))
            .await
            .expect("QuestionAsked on tab_a")
        {
            Frame::QuestionAsked {
                ask_id,
                tool_call_id,
                questions: qs,
                ..
            } => {
                assert_eq!(ask_id, "q-ws-1");
                assert_eq!(tool_call_id, "use-q-ws-1");
                assert_eq!(qs, questions);
                break;
            }
            Frame::SessionUpdated { .. } => {}
            other => panic!("expected QuestionAsked, got {other:?}"),
        }
    }

    // Late subscriber sees the pending question in `SubscribeState`.
    let mut tab_b = subscribe().await;
    match recv_frame(&mut tab_b, Duration::from_secs(2))
        .await
        .expect("SubscribeState on tab_b")
    {
        Frame::SubscribeState {
            pending_questions, ..
        } => {
            assert_eq!(pending_questions.len(), 1);
            assert_eq!(pending_questions[0].queue_index, 0);
            assert_eq!(pending_questions[0].ask_id, "q-ws-1");
            assert_eq!(pending_questions[0].tool_call_id, "use-q-ws-1");
            assert_eq!(pending_questions[0].questions, questions);
        }
        other => panic!("expected SubscribeState, got {other:?}"),
    }

    // A malformed reply must leave the gate parked for the subsequent valid one.
    send_frame(
        &mut tab_a,
        Frame::AnswerQuestion {
            ask_id: "q-ws-1".parse().unwrap(),
            reply: wire::QuestionReply::Answered {
                answers: vec![QuestionAnswer {
                    header: "Auth".into(),
                    selected: vec!["Missing option".into()],
                    other: None,
                }],
            },
        },
    )
    .await
    .expect("send malformed answer");

    // Answer with whitespace-only `other` — server normalizes it to `None`.
    send_frame(
        &mut tab_a,
        Frame::AnswerQuestion {
            ask_id: "q-ws-1".parse().unwrap(),
            reply: wire::QuestionReply::Answered {
                answers: vec![QuestionAnswer {
                    header: "Auth".into(),
                    selected: vec!["JWT".into()],
                    other: Some("   ".into()),
                }],
            },
        },
    )
    .await
    .expect("send AnswerQuestion");

    assert_eq!(
        parked1.await.expect("gate task 1"),
        baybo_tools::QuestionOutcome::Answered(vec![QuestionAnswer {
            header: "Auth".into(),
            selected: vec!["JWT".into()],
            other: None,
        }])
    );

    for (label, ws) in [("tab_a", &mut tab_a), ("tab_b", &mut tab_b)] {
        loop {
            match recv_frame_skip_activity(ws, Duration::from_secs(2))
                .await
                .unwrap_or_else(|e| panic!("{label} expected AskResolved: {e}"))
            {
                Frame::SessionUpdated { .. } => {}
                Frame::AskResolved {
                    ask_id,
                    outcome,
                    decision,
                } => {
                    assert_eq!(ask_id, "q-ws-1", "{label}");
                    assert_eq!(outcome, wire::AskOutcomeKind::Answered, "{label}");
                    assert_eq!(decision, None, "{label}");
                    break;
                }
                other => panic!("{label}: expected AskResolved, got {other:?}"),
            }
        }
    }

    // 2. Cancel the entire question card.
    let q2 = baybo_tools::QuestionAsk {
        ask_id: "q-ws-2".parse().unwrap(),
        tool_call_id: "use-q-ws-2".into(),
        session_id: session.id.clone(),
        request: QuestionRequest {
            questions: questions.clone(),
        },
    };
    let parked2 =
        tokio::spawn(async move { gate.ask(q2, site, baybo_tools::AskCancel::never()).await });
    loop {
        match recv_frame_skip_activity(&mut tab_a, Duration::from_secs(2))
            .await
            .expect("QuestionAsked 2")
        {
            Frame::QuestionAsked { ask_id, .. } if ask_id == "q-ws-2" => break,
            Frame::SessionUpdated { .. } => {}
            other => panic!("expected QuestionAsked 2, got {other:?}"),
        }
    }
    send_frame(
        &mut tab_a,
        Frame::AnswerQuestion {
            ask_id: "q-ws-2".parse().unwrap(),
            reply: wire::QuestionReply::Cancelled,
        },
    )
    .await
    .expect("send Cancelled");
    assert_eq!(
        parked2.await.expect("gate task 2"),
        baybo_tools::QuestionOutcome::Cancelled
    );
    loop {
        match recv_frame_skip_activity(&mut tab_a, Duration::from_secs(2))
            .await
            .expect("AskResolved 2")
        {
            Frame::SessionUpdated { .. } => {}
            Frame::AskResolved {
                ask_id,
                outcome,
                decision,
            } => {
                assert_eq!(ask_id, "q-ws-2");
                assert_eq!(outcome, wire::AskOutcomeKind::Cancelled);
                assert_eq!(decision, None);
                break;
            }
            other => panic!("expected AskResolved 2, got {other:?}"),
        }
    }

    drop(tab_a);
    drop(tab_b);
    shutdown.trigger();
    let _ = server_handle.await;
}

#[tokio::test]
async fn super_agent_session_subscribe_allows_sync_but_rejects_single_slash_and_batch_input_before_echo()
 {
    let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
    boot::install_channels(
        &tg.deps.channel_registry,
        &ChannelsConfig::default(),
        &tg.deps.ask_channels,
    )
    .unwrap();
    let id = baybo_model::SessionId::from("owner-conversation");
    let sessions = &tg.deps.session_manager;
    sessions
        .get_or_create_super_agent_session(&id, OWNER_USER_ID)
        .await
        .unwrap();
    let other = baybo_model::SessionId::from("other-owner");
    sessions
        .get_or_create_super_agent_session(&other, "other")
        .await
        .unwrap();
    let shutdown = tg.shutdown.clone();
    let mut incoming = tg.incoming_rx;
    let (port, server) = start_admin_ws_server(&tg.deps, shutdown.clone())
        .await
        .unwrap();
    let mut client = connect_register(port, &tg.deps.admin_token, ChannelType::owner())
        .await
        .unwrap();
    send_frame(
        &mut client,
        Frame::Subscribe {
            session_id: id.clone(),
        },
    )
    .await
    .unwrap();
    expect_idle_subscribe_state(&mut client, id.as_str()).await;

    let message = |key: &str, text: &str| WireMessage {
        content: text.into(),
        session_id: id.clone(),
        user_id: WEB_OPERATOR_USER_ID.into(),
        channel_type: ChannelType::owner(),
        bot_id: String::new(),
        attachments: Vec::new(),
        platform_msg_id: key.into(),
        role: MessageRole::User,
        ordinal: None,
    };
    for frame in [
        Frame::Message(message("1", "direct")),
        Frame::Message(message("2", "/stop")),
        Frame::Messages {
            messages: vec![message("3", "batch")],
        },
        Frame::Subscribe { session_id: other },
    ] {
        send_frame(&mut client, frame).await.unwrap();
        let reply = recv_frame(&mut client, Duration::from_secs(2))
            .await
            .unwrap();
        assert!(
            matches!(reply, Frame::Notice { ref level, .. } if level == "error"),
            "{reply:?}"
        );
    }
    assert!(incoming.try_recv().is_err());
    assert_eq!(sessions.latest_session_ordinal(&id).await.unwrap(), None);
    drop(client);
    shutdown.trigger();
    server.await.unwrap();
}
