//! Per-WebSocket gateway state.
//!
//! After the Channel / Connection / Subscription refactor each WS
//! upgrade produces one [`Sidecar`] that:
//!
//! * Looks up the per-type [`Channel`] in the workspace
//!   [`ChannelRegistry`] (the registry is populated at gateway boot
//!   from `ChannelsConfig`; lazy install runs here as a fallback for
//!   test fixtures that skipped the boot path).
//! * Builds a [`Connection`] backed by per-WS outbound mpscs and
//!   attaches it to the channel.
//! * Spawns two tasks owned by this connection: a translator
//!   ([`SessionEvent`] → [`Frame`]) and an outbound pump
//!   ([`Frame`] → WebSocket bytes).
//!
//! All wire-format knowledge stays here; `baybo-channels` never sees
//! `Frame`.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message as AxumWsMessage, WebSocket};
use baybo_channels::wire::{
    self, AttachmentKind, Frame, Message as WireMessage, TaskView, WireAttachment,
};
use baybo_channels::{
    AgentEvent, AgentOutput, Channel, ChannelError, ChannelRegistry, Connection, ConnectionId,
    ConnectionSink, MessageRole, NoticeLevel, SendOutcome, SessionEvent, StatusPhase, ToolStatus,
};
use baybo_model::{ChannelType, ContentBlock};
use baybo_store::BlobStore;
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

pub(crate) type WsSink = SplitSink<WebSocket, AxumWsMessage>;

/// Outbound transport for a channel connection: MessagePack-encode a [`Frame`]
/// and write it to the wire. The raw `/v1/channel-ws` path sends the bytes
/// directly ([`WsFrameSink`]); the relay device-content path Noise-wraps them
/// (`device_content::NoiseFrameSink`). Keeping the encode + write behind this
/// seam lets the shared [`pump_loop`] stay transport-agnostic.
#[async_trait::async_trait]
pub(crate) trait FrameSink: Send + 'static {
    /// Encode and send one frame. A recoverable per-frame error (e.g. an
    /// un-encodable frame) returns `Ok(())` so the pump keeps running; `Err(())`
    /// signals the wire is gone and the pump should stop.
    async fn send_frame(&mut self, frame: &Frame) -> Result<(), ()>;
    /// Best-effort close on pump shutdown.
    async fn close(&mut self);
}

/// Raw WebSocket sink: encode the frame and send it as a binary message. Used by
/// `/v1/channel-ws` (TUI, web chat, sidecars), where the transport is plain TLS.
pub(crate) struct WsFrameSink(pub(crate) WsSink);

#[async_trait::async_trait]
impl FrameSink for WsFrameSink {
    async fn send_frame(&mut self, frame: &Frame) -> Result<(), ()> {
        let bytes = match wire::encode(frame) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(error = %e, "encode outbound frame");
                return Ok(());
            }
        };
        self.0
            .send(AxumWsMessage::Binary(bytes.into()))
            .await
            .map_err(|e| tracing::debug!(error = %e, "ws sink error; pump exiting"))
    }

    async fn close(&mut self) {
        let _ = self.0.close().await;
    }
}

/// Inbound transport for a channel connection: yield the next decoded [`Frame`],
/// or `None` when the connection is finished (clean close, read error, or
/// unrecoverable transport error). Per-message decode errors are logged and
/// skipped internally so the read loop keeps running. The raw `/v1/channel-ws`
/// path decodes binary frames directly ([`WsFrameSource`]); the device-content
/// path Noise-decrypts first (`device_content::NoiseFrameSource`). Symmetric to
/// [`FrameSink`] so [`super::route::run_inbound_loop`] is transport-agnostic.
#[async_trait::async_trait]
pub(crate) trait FrameSource: Send {
    async fn next_frame(&mut self) -> Option<Frame>;
}

/// Raw WebSocket source: a binary message is a MessagePack-encoded frame. Used
/// by `/v1/channel-ws` (TUI, web chat, sidecars).
pub(crate) struct WsFrameSource(pub(crate) SplitStream<WebSocket>);

#[async_trait::async_trait]
impl FrameSource for WsFrameSource {
    async fn next_frame(&mut self) -> Option<Frame> {
        loop {
            let msg = match self.0.next().await {
                Some(Ok(m)) => m,
                Some(Err(e)) => {
                    tracing::debug!(error = %e, "ws read error; tearing down");
                    return None;
                }
                None => return None,
            };
            match msg {
                AxumWsMessage::Binary(bytes) => match wire::decode(&bytes) {
                    Ok(frame) => return Some(frame),
                    Err(e) => {
                        tracing::warn!(error = %e, "decode frame failed");
                        continue;
                    }
                },
                AxumWsMessage::Close(_) => return None,
                AxumWsMessage::Ping(_) | AxumWsMessage::Pong(_) => continue,
                AxumWsMessage::Text(_) => {
                    tracing::warn!("unexpected text frame; closing");
                    return None;
                }
            }
        }
    }
}

/// Outbound mpsc buffer. Large enough to absorb a short burst of
/// deltas without back-pressuring the agent loop; small enough that a
/// dead WS sink drops frames rather than piling up unbounded.
const OUTBOUND_BUFFER: usize = 64;

/// Per-WebSocket connection state. One per accepted `/v1/channel-ws`
/// client. Holds the channel-side handle, the outbound frame sender
/// for control pushes, and the leg's teardown.
pub(crate) struct Sidecar {
    pub channel: Arc<Channel>,
    pub connection: Arc<Connection>,
    frame_tx: mpsc::Sender<Frame>,
    teardown: LegTeardown,
}

/// Ties a leg's cleanup to the [`Sidecar`]'s lifetime, so it happens on BOTH
/// ways out: the graceful [`Sidecar::shutdown`], and a plain drop.
///
/// The plain drop is not hypothetical — it is how a relay chat leg normally
/// ends. The device dedup aborts the stale leg's task
/// (`LegDedup::install` → `stale.abort()`), and so does `legs.shutdown()` on a
/// control-connection redial; an aborted task drops its `Sidecar` and never
/// reaches any teardown method. Before this guard existed that left two things
/// behind, both of them per-cold-start and both monotonic: the [`Connection`]
/// stayed ATTACHED to its channel, a ghost subscriber the router keeps fanning
/// frames at, and the outbound pump task merely DETACHED (tokio's behaviour for
/// a dropped `JoinHandle`) — still owning the socket's write half, still
/// writing keepalives at a peer that is gone.
struct LegTeardown {
    channel: Arc<Channel>,
    connection_id: ConnectionId,
    /// `None` once [`Self::wind_down`] has handed it over.
    pump: Option<JoinHandle<()>>,
}

impl LegTeardown {
    /// Detach now and give up the pump so the caller can await its own exit —
    /// the graceful path. Leaves [`Drop`] nothing to do.
    fn wind_down(&mut self) -> Option<JoinHandle<()>> {
        self.channel.detach(self.connection_id);
        self.pump.take()
    }
}

impl Drop for LegTeardown {
    fn drop(&mut self) {
        // Detach is best-effort and idempotent, so the graceful path running it
        // first is fine.
        self.channel.detach(self.connection_id);
        if let Some(pump) = self.pump.take() {
            pump.abort();
        }
    }
}

/// Resolve the channel for `channel_type` from the registry, falling
/// back to a lazy install for out-of-tree sidecar channels that the
/// boot-time installer didn't know about (custom platforms declared
/// via `baybo.json`).
///
/// Split out from [`Sidecar::build`] so the route handler can run
/// this *before* committing the sink to the build path. On `Err`,
/// the route handler still owns the sink and can write a
/// `Frame::RegisterAck { ok: false, reason }` to surface the failure
/// to the peer — a silent close (which is what `build` did on the
/// `?` early-return) leaves the client without a recoverable signal.
pub(crate) fn resolve_or_install_channel(
    registry: &Arc<ChannelRegistry>,
    channel_type: &ChannelType,
    asks: &baybo_human_ask::AskChannels,
) -> Result<Arc<Channel>, ChannelError> {
    if let Some(ch) = registry.get(channel_type) {
        return Ok(ch);
    }
    // Miss: lazily install an out-of-tree sidecar channel (the `owner`/`tui`/
    // bot channels are all installed at boot, so this only fires for a custom
    // `baybo.json` channel on its first connection).
    super::boot::install_channel(registry, channel_type.clone(), asks)?;
    registry.get(channel_type).ok_or_else(|| {
        ChannelError::Config(format!("channel '{channel_type}' missing after install"))
    })
}

impl Sidecar {
    /// Build the per-WS state from an already-resolved channel handle.
    /// Infallible — all the failure modes the previous `build`
    /// surfaced lived in the channel resolve, which now runs in
    /// [`resolve_or_install_channel`] so the route can ack failures
    /// on the wire instead of dropping the socket silently.
    pub(crate) fn build<S: FrameSink>(
        channel_type: ChannelType,
        channel: Arc<Channel>,
        sink: S,
        blob_store: Arc<dyn BlobStore>,
    ) -> Self {
        let (event_tx, event_rx) = mpsc::channel::<SessionEvent>(OUTBOUND_BUFFER);
        let (frame_tx, frame_rx) = mpsc::channel::<Frame>(OUTBOUND_BUFFER);

        // Translator: SessionEvent → Frame. Exits when every clone of
        // `event_tx` drops (channel detach + sidecar drop).
        let translator_tx = frame_tx.clone();
        let translator_blobs = Arc::clone(&blob_store);
        tokio::spawn(translator_loop(
            event_rx,
            translator_tx,
            channel_type,
            translator_blobs,
        ));

        let sink_impl: Arc<dyn ConnectionSink> = Arc::new(GatewaySink {
            event_tx: event_tx.clone(),
            frame_tx: frame_tx.clone(),
        });
        let connection = Arc::new(Connection::new(sink_impl));
        channel.attach(Arc::clone(&connection));

        // Drop our local reference to `event_tx` so the translator
        // task can exit cleanly once the channel detaches the
        // connection (which drops the sink's `event_tx`).
        drop(event_tx);

        let pump = tokio::spawn(pump_loop(sink, frame_rx));

        Self {
            teardown: LegTeardown {
                channel: Arc::clone(&channel),
                connection_id: connection.id(),
                pump: Some(pump),
            },
            channel,
            connection,
            frame_tx,
        }
    }

    /// Push a frame directly to the outbound pump. Used for
    /// `RegisterAck` echoes during the handshake and other control
    /// frames the route layer authors itself.
    pub(crate) async fn send_frame(&self, frame: Frame) -> Result<(), ChannelError> {
        self.frame_tx
            .send(frame)
            .await
            .map_err(|_| ChannelError::Config("outbound pump closed".into()))
    }

    /// Clone the outbound frame sender. Used by the channel-control
    /// registry so the admin surface can push control frames
    /// (`StartBot` / `StopBot` / etc.) from outside the route task.
    pub(crate) fn frame_tx_clone(&self) -> mpsc::Sender<Frame> {
        self.frame_tx.clone()
    }

    /// Connection id assigned by the channel at attach time. Useful for
    /// logs and for the route layer's per-connection bookkeeping.
    pub(crate) fn connection_id(&self) -> ConnectionId {
        self.connection.id()
    }

    /// Wind the leg down gracefully: detach from the channel, release the
    /// outbound sender so [`pump_loop`] runs out of frames and exits on its own,
    /// and await that exit (so its `close` reaches the wire). The abrupt
    /// alternative — dropping the `Sidecar` — is [`LegTeardown`]'s job.
    pub(crate) async fn shutdown(mut self) {
        let pump = self.teardown.wind_down();
        drop(self.connection);
        drop(self.frame_tx);
        drop(self.teardown);
        if let Some(pump) = pump {
            let _ = pump.await;
        }
    }
}

struct GatewaySink {
    event_tx: mpsc::Sender<SessionEvent>,
    frame_tx: mpsc::Sender<Frame>,
}

impl ConnectionSink for GatewaySink {
    fn try_send_event(&self, event: SessionEvent) -> SendOutcome {
        match self.event_tx.try_send(event) {
            Ok(()) => SendOutcome::Sent,
            Err(mpsc::error::TrySendError::Full(_)) => SendOutcome::Full,
            Err(mpsc::error::TrySendError::Closed(_)) => SendOutcome::Closed,
        }
    }

    fn try_send_frame(&self, frame: Frame) -> SendOutcome {
        match self.frame_tx.try_send(frame) {
            Ok(()) => SendOutcome::Sent,
            Err(mpsc::error::TrySendError::Full(_)) => SendOutcome::Full,
            Err(mpsc::error::TrySendError::Closed(_)) => SendOutcome::Closed,
        }
    }
}

async fn translator_loop(
    mut event_rx: mpsc::Receiver<SessionEvent>,
    frame_tx: mpsc::Sender<Frame>,
    channel_type: ChannelType,
    blob_store: Arc<dyn BlobStore>,
) {
    while let Some(event) = event_rx.recv().await {
        let frame = session_event_to_frame(event, &channel_type, blob_store.as_ref()).await;
        if frame_tx.send(frame).await.is_err() {
            break;
        }
    }
}

/// Server-initiated keepalive cadence. The web client force-closes a WS
/// it hasn't heard from in ~45s (its half-open watchdog), and a
/// backgrounded tab's own ping timer gets throttled by the browser — so
/// the *server* must emit periodic traffic to keep that watchdog fed.
/// Each `Ping` also draws a client `Pong`; either frame resets the
/// client's `lastFrameAt`. Comfortably under the client's liveness budget
/// so a single dropped frame doesn't trip it.
pub(super) const KEEPALIVE_PING_INTERVAL: Duration = Duration::from_secs(20);

async fn pump_loop<S: FrameSink>(mut sink: S, mut frame_rx: mpsc::Receiver<Frame>) {
    // First tick fires one interval out, not immediately, so a chatty
    // connection never carries a redundant startup Ping.
    let mut keepalive = tokio::time::interval_at(
        tokio::time::Instant::now() + KEEPALIVE_PING_INTERVAL,
        KEEPALIVE_PING_INTERVAL,
    );
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let frame = tokio::select! {
            recv = frame_rx.recv() => match recv {
                Some(frame) => frame,
                None => break,
            },
            _ = keepalive.tick() => Frame::Ping,
        };
        if sink.send_frame(&frame).await.is_err() {
            break;
        }
    }
    sink.close().await;
}

async fn session_event_to_frame(
    event: SessionEvent,
    channel_type: &ChannelType,
    blob_store: &dyn BlobStore,
) -> Frame {
    match event {
        SessionEvent::Agent(output) => {
            agent_output_to_frame(output, channel_type, blob_store).await
        }
        SessionEvent::UserEcho(incoming) => {
            let (content, attachments) = split_content(&incoming.message.content, blob_store).await;
            Frame::Message(WireMessage {
                content,
                session_id: incoming.message.session_id,
                user_id: incoming.message.sender.id,
                channel_type: channel_type.clone(),
                bot_id: String::new(),
                attachments,
                // Carry the client's idempotency key back so the sender's
                // tab can reconcile its optimistic placeholder against the
                // echoed row by id instead of producing a duplicate.
                platform_msg_id: incoming.platform_msg_id,
                role: MessageRole::User,
                ordinal: None,
            })
        }
        SessionEvent::ApprovalRequested {
            ask_id,
            tool_call_id,
            session_id,
            user_id,
            tool,
            accesses,
            params_preview,
            description,
        } => Frame::ApprovalRequested {
            ask_id,
            tool_call_id: Some(tool_call_id),
            session_id,
            user_id,
            tool,
            accesses,
            params_preview,
            description,
        },
        SessionEvent::QuestionAsked {
            ask_id,
            tool_call_id,
            session_id,
            user_id,
            questions,
        } => Frame::QuestionAsked {
            ask_id,
            tool_call_id,
            session_id,
            user_id,
            questions,
        },
        SessionEvent::AskResolved {
            ask_id,
            outcome,
            decision,
            ..
        } => Frame::AskResolved {
            ask_id,
            outcome,
            decision,
        },
    }
}

async fn agent_output_to_frame(
    output: AgentOutput,
    channel_type: &ChannelType,
    blob_store: &dyn BlobStore,
) -> Frame {
    let AgentOutput {
        session_id,
        user_id,
        event,
        ..
    } = output;
    match event {
        AgentEvent::AnswerDelta(text) => Frame::AnswerDelta {
            session_id,
            user_id,
            text,
        },
        AgentEvent::Reasoning(text) => Frame::Reasoning {
            session_id,
            user_id,
            text,
        },
        AgentEvent::ToolStarted {
            message_ordinal,
            tool_input,
            call_id,
            tool,
            label,
        } => Frame::ToolStarted {
            message_ordinal,
            tool_input,
            session_id,
            user_id,
            call_id,
            tool,
            label,
        },
        AgentEvent::ToolCompleted {
            result_ordinal,
            call_id,
            status,
            summary,
            approval,
            ask,
        } => {
            let status = match status {
                ToolStatus::Ok => "ok",
                ToolStatus::Error => "error",
                ToolStatus::Denied => "denied",
            };
            Frame::ToolCompleted {
                result_ordinal: Some(result_ordinal),
                session_id,
                user_id,
                call_id,
                status: status.to_owned(),
                summary,
                approval,
                ask,
            }
        }
        AgentEvent::Status(status) => {
            let phase = match status {
                StatusPhase::Compacting => "compacting",
                StatusPhase::Compacted => "compacted",
            };
            Frame::Status {
                session_id,
                user_id,
                phase: phase.to_owned(),
            }
        }
        AgentEvent::Message(response) => {
            let (content, attachments) = split_content(&response.content, blob_store).await;
            Frame::Message(WireMessage {
                content,
                session_id: response.session_id,
                // Populate with the addressee so sidecars can route by
                // user (Telegram: `user_id → chat_id`) without having to
                // maintain a `session_id → user_id` reverse map.
                user_id: response.user_id,
                channel_type: channel_type.clone(),
                bot_id: String::new(),
                attachments,
                platform_msg_id: String::new(),
                role: MessageRole::Assistant,
                // Carry the persisted assistant ordinal so the client's
                // reconnect cursor can advance past this row. See
                // `OutgoingMessage::ordinal` for why it can be `None`.
                ordinal: response.ordinal,
            })
        }
        AgentEvent::Notice {
            level,
            text,
            mid_turn,
            durable_id,
        } => {
            let level = match level {
                NoticeLevel::Info => "info",
                NoticeLevel::Warn => "warn",
                NoticeLevel::Error => "error",
            };
            Frame::Notice {
                session_id,
                user_id,
                level: level.to_owned(),
                text,
                transient: false,
                mid_turn: Some(mid_turn),
                durable_id,
            }
        }
        // Transient progress narration (the observer) rides the same
        // notice frame so banner-only surfaces (TUI, sidecars) render it
        // exactly like an info notice; the `transient` flag tells a
        // work-block client (web) to fold it into the open turn instead
        // of collapsing it.
        AgentEvent::Progress(text) => Frame::Notice {
            session_id,
            user_id,
            level: "info".to_owned(),
            text,
            transient: true,
            mid_turn: Some(false),
            durable_id: None,
        },
        AgentEvent::TaskList(tasks) => Frame::TaskList {
            session_id,
            user_id,
            tasks: tasks.into_iter().map(TaskView::from).collect(),
        },
        AgentEvent::TurnState { active, started_at } => Frame::TurnState {
            session_id,
            user_id,
            active,
            started_at,
        },
    }
}

/// Walk the agent's content blocks and split them into the wire's
/// `(text, attachments)` shape. Text blocks fold into a single newline-
/// joined string; media blocks become `WireAttachment` entries with
/// metadata pulled from the blob store. A blob whose `stat` fails is
/// dropped from the outbound — the agent's intent of "send this media"
/// can't be honored without a known mime/size, and surfacing a partial
/// payload would mislead the sidecar (and ultimately the user).
pub(crate) async fn split_content(
    blocks: &[ContentBlock],
    blob_store: &dyn BlobStore,
) -> (String, Vec<WireAttachment>) {
    let mut text = String::new();
    let mut attachments = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text(t) => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(t);
            }
            ContentBlock::Image {
                blob,
                mime_type,
                filename,
                ..
            } => {
                if let Some(att) = stat_attachment(
                    blob_store,
                    AttachmentKind::Image,
                    &blob.blob_id,
                    Some(mime_type.clone()),
                    filename.clone(),
                    None,
                )
                .await
                {
                    attachments.push(att);
                }
            }
            ContentBlock::Audio {
                blob,
                mime_type,
                filename,
                duration_ms,
            } => {
                if let Some(att) = stat_attachment(
                    blob_store,
                    AttachmentKind::Audio,
                    &blob.blob_id,
                    Some(mime_type.clone()),
                    filename.clone(),
                    *duration_ms,
                )
                .await
                {
                    attachments.push(att);
                }
            }
            ContentBlock::File {
                blob,
                filename,
                mime_type,
                duration_ms,
                // Server-derived pricing inputs; the wire's own `size` is
                // the sender's word for it and neither is echoed back.
                page_count: _,
                size_bytes: _,
            } => {
                if let Some(att) = stat_attachment(
                    blob_store,
                    AttachmentKind::File,
                    &blob.blob_id,
                    Some(mime_type.clone()),
                    Some(filename.clone()),
                    *duration_ms,
                )
                .await
                {
                    attachments.push(att);
                }
            }
            // ToolUse / ToolResult / Thinking are agent-internal and
            // never propagate to channel-facing frames.
            ContentBlock::ToolUse { .. }
            | ContentBlock::ToolResult { .. }
            | ContentBlock::Thinking { .. } => {}
        }
    }
    (text, attachments)
}

async fn stat_attachment(
    blob_store: &dyn BlobStore,
    kind: AttachmentKind,
    blob_id: &str,
    mime_override: Option<String>,
    filename: Option<String>,
    duration_ms: Option<u32>,
) -> Option<WireAttachment> {
    match blob_store.stat(blob_id).await {
        Ok(meta) => {
            let size = match u32::try_from(meta.size) {
                Ok(v) => v,
                Err(_) => {
                    tracing::warn!(
                        blob_id = %meta.blob_id,
                        size = meta.size,
                        "attachment exceeds u32 size cap; dropping",
                    );
                    return None;
                }
            };
            Some(WireAttachment {
                kind,
                blob_id: meta.blob_id,
                mime_type: mime_override.unwrap_or(meta.mime_type),
                size,
                filename: normalized_filename(filename),
                duration_ms,
            })
        }
        Err(e) => {
            tracing::warn!(blob_id, error = %e, "attachment blob stat failed; dropping");
            None
        }
    }
}

/// Clients fall back on an *absent* filename, never on an empty one, so a
/// blank name renders a titleless card. `File` blocks persisted before the
/// gateway synthesised a name carry `""`, and an image/audio block can
/// carry `Some("")` from any sidecar that filled the field in — both heal
/// here, on the one path every kind shares.
fn normalized_filename(filename: Option<String>) -> Option<String> {
    filename
        .map(|n| n.trim().to_owned())
        .filter(|n| !n.is_empty())
}

#[cfg(test)]
mod tests {
    use super::resolve_or_install_channel;
    use baybo_channels::wire::Frame;
    use baybo_channels::{AgentEvent, AgentOutput, ChannelRegistry, NoticeLevel};
    use baybo_model::{ChannelType, ContentBlock};
    use baybo_storage::test_support::MemoryBlobStore;
    use baybo_store::blob::BlobStore;
    use std::sync::Arc;

    /// A pooled type (`http`/`device`) resolves to the pre-installed shared
    /// `owner` channel without invoking the lazy install path. Guards the
    /// order: we pool-resolve *first*, fall back to install only on miss —
    /// flipping the order would double-install on every reconnect and return
    /// DuplicateChannel.
    #[test]
    fn resolve_returns_pre_installed_channel() {
        let registry = Arc::new(ChannelRegistry::new());
        super::super::boot::install_channel(
            &registry,
            ChannelType::owner(),
            &super::super::boot::test_ask_channels(),
        )
        .expect("install");
        let before = registry.get(&ChannelType::owner()).expect("pre-installed");

        let resolved = resolve_or_install_channel(
            &registry,
            &ChannelType::owner(),
            &super::super::boot::test_ask_channels(),
        )
        .expect("resolve");
        assert!(
            Arc::ptr_eq(&before, &resolved),
            "resolve must return the shared owner Arc for a pooled type, not a freshly-installed sibling",
        );
    }

    /// An unknown channel type triggers the lazy install fallback so
    /// out-of-tree sidecars declared via `baybo.json` (not in the
    /// built-in `install_channels` map) still get a registry slot
    /// when their first connection lands.
    #[test]
    fn resolve_lazy_installs_unknown_channel() {
        let registry = Arc::new(ChannelRegistry::new());
        let ct = ChannelType::from("custom-out-of-tree");
        assert!(registry.get(&ct).is_none(), "fixture must start empty");

        let resolved =
            resolve_or_install_channel(&registry, &ct, &super::super::boot::test_ask_channels())
                .expect("lazy install");
        assert_eq!(resolved.channel_type().as_str(), "custom-out-of-tree");
        assert!(
            registry.get(&ct).is_some(),
            "lazy install must publish to the registry so a second connect hits the hot path",
        );
    }

    /// A sink that reports its own destruction, so a test can tell an aborted
    /// pump (the future is dropped, taking the sink with it) from a detached one
    /// still parked on `recv`.
    struct DropReportingSink(Arc<std::sync::atomic::AtomicBool>);

    #[async_trait::async_trait]
    impl super::FrameSink for DropReportingSink {
        async fn send_frame(&mut self, _frame: &Frame) -> Result<(), ()> {
            Ok(())
        }
        async fn close(&mut self) {}
    }

    impl Drop for DropReportingSink {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// An ABORTED leg never reaches [`Sidecar::shutdown`] — it just drops. That
    /// is the normal end of a relay chat leg (the device dedup's
    /// `stale.abort()` on the leg a dead process left behind, and
    /// `legs.shutdown()` on a control redial), so the drop has to do the
    /// cleanup.
    ///
    /// The detach is the load-bearing half. Leave the connection attached and
    /// the channel keeps an `Arc<Connection>` whose `GatewaySink` holds clones
    /// of BOTH outbound senders — so the pump and the translator never see
    /// their channels close, and the pump goes on owning the socket's write
    /// half and keepaliving at a peer that is gone. Once per cold start,
    /// forever.
    #[tokio::test]
    async fn dropping_a_sidecar_detaches_it_and_kills_its_pump() {
        let registry = Arc::new(ChannelRegistry::new());
        super::super::boot::install_channel(
            &registry,
            ChannelType::owner(),
            &super::super::boot::test_ask_channels(),
        )
        .expect("install");
        let channel = registry.get(&ChannelType::owner()).expect("channel");
        let sink_dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let sidecar = super::Sidecar::build(
            ChannelType::owner(),
            Arc::clone(&channel),
            DropReportingSink(Arc::clone(&sink_dropped)),
            Arc::new(MemoryBlobStore::new()) as Arc<dyn BlobStore>,
        );
        assert_eq!(channel.connection_count(), 1, "fixture attaches");

        drop(sidecar);

        assert_eq!(
            channel.connection_count(),
            0,
            "an aborted leg must not leave a ghost subscriber attached"
        );
        let mut waited = std::time::Duration::ZERO;
        while !sink_dropped.load(std::sync::atomic::Ordering::SeqCst)
            && waited < std::time::Duration::from_secs(2)
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            waited += std::time::Duration::from_millis(10);
        }
        assert!(
            sink_dropped.load(std::sync::atomic::Ordering::SeqCst),
            "the outbound pump must die with the leg, releasing the socket"
        );
    }

    /// `AskResolved` is session-less on the wire: the session only keyed
    /// delivery.
    #[tokio::test]
    async fn ask_resolved_drops_its_session_on_the_wire() {
        let event = baybo_channels::SessionEvent::AskResolved {
            session_id: "s1".into(),
            ask_id: "c1".parse().expect("ask id"),
            outcome: baybo_channels::wire::AskOutcomeKind::Abandoned,
            decision: None,
        };
        let blobs = MemoryBlobStore::new();
        let frame = super::session_event_to_frame(event, &ChannelType::owner(), &blobs).await;
        assert_eq!(
            frame,
            Frame::AskResolved {
                ask_id: "c1".parse().unwrap(),
                outcome: baybo_channels::wire::AskOutcomeKind::Abandoned,
                decision: None,
            }
        );
    }

    /// The progress observer's `Progress` rides the notice frame so
    /// banner-only surfaces render it like any info notice, but carries
    /// `transient: true` so a work-block client folds it into the open
    /// turn instead of collapsing it (the "two `Worked Xs`" bug).
    #[tokio::test]
    async fn progress_event_maps_to_transient_info_notice() {
        let out = AgentOutput {
            session_id: "s1".into(),
            user_id: "u1".to_owned(),
            channel: ChannelType::owner(),
            event: AgentEvent::Progress("still working on it".to_owned()),
        };
        let blobs = MemoryBlobStore::new();
        let frame = super::agent_output_to_frame(out, &ChannelType::owner(), &blobs).await;
        match frame {
            Frame::Notice {
                level,
                text,
                transient,
                ..
            } => {
                assert_eq!(level, "info");
                assert_eq!(text, "still working on it");
                assert!(transient, "progress must be transient");
            }
            other => panic!("expected a notice frame, got {other:?}"),
        }
    }

    /// A genuine (terminal) notice maps to `transient: false` so it stays
    /// the turn's reply and downstream clients see byte-identical frames.
    #[tokio::test]
    async fn notice_event_is_not_transient() {
        let out = AgentOutput {
            session_id: "s1".into(),
            user_id: "u1".to_owned(),
            channel: ChannelType::owner(),
            event: AgentEvent::Notice {
                level: NoticeLevel::Warn,
                text: "heads up".to_owned(),
                mid_turn: false,
                durable_id: None,
            },
        };
        let blobs = MemoryBlobStore::new();
        let frame = super::agent_output_to_frame(out, &ChannelType::owner(), &blobs).await;
        match frame {
            Frame::Notice {
                level,
                transient,
                mid_turn,
                ..
            } => {
                assert_eq!(level, "warn");
                assert!(!transient, "a terminal notice must not be transient");
                assert_eq!(
                    mid_turn,
                    Some(false),
                    "a terminal notice must not read mid_turn"
                );
            }
            other => panic!("expected a notice frame, got {other:?}"),
        }
    }

    /// A tool-authored aside (`SessionNotifier`) carries `mid_turn: true`
    /// through to the wire — the flag work-block clients key the fold on.
    #[tokio::test]
    async fn mid_turn_notice_flag_passes_through() {
        let out = AgentOutput {
            session_id: "s1".into(),
            user_id: "u1".to_owned(),
            channel: ChannelType::owner(),
            event: AgentEvent::Notice {
                level: NoticeLevel::Warn,
                text: "sandbox downgraded".to_owned(),
                mid_turn: true,
                durable_id: None,
            },
        };
        let blobs = MemoryBlobStore::new();
        let frame = super::agent_output_to_frame(out, &ChannelType::owner(), &blobs).await;
        match frame {
            Frame::Notice {
                transient,
                mid_turn,
                ..
            } => {
                assert_eq!(
                    mid_turn,
                    Some(true),
                    "the tool-aside flag must reach the wire"
                );
                assert!(!transient, "mid_turn is orthogonal to transient");
            }
            other => panic!("expected a notice frame, got {other:?}"),
        }
    }

    /// A durably-persisted notice's row id (`n<seq>`) rides the frame so
    /// clients can key their live-minted row by it and dedup against the
    /// twin the next sync redelivers.
    #[tokio::test]
    async fn durable_notice_row_id_passes_through() {
        let out = AgentOutput {
            session_id: "s1".into(),
            user_id: "u1".to_owned(),
            channel: ChannelType::owner(),
            event: AgentEvent::Notice {
                level: NoticeLevel::Info,
                text: "Context compacted.".to_owned(),
                mid_turn: false,
                durable_id: Some("n7".to_owned()),
            },
        };
        let blobs = MemoryBlobStore::new();
        let frame = super::agent_output_to_frame(out, &ChannelType::owner(), &blobs).await;
        match frame {
            Frame::Notice { durable_id, .. } => {
                assert_eq!(durable_id.as_deref(), Some("n7"));
            }
            other => panic!("expected a notice frame, got {other:?}"),
        }
    }

    /// A blank stored name is not a name: clients fall back on an absent
    /// filename, never on `""`, so an empty one renders a titleless card.
    /// The heal covers every kind, not just `File`.
    #[tokio::test]
    async fn blank_attachment_name_normalises_for_every_kind() {
        let blobs = MemoryBlobStore::new();
        let image = blobs.put(b"png", "image/png", None).await.expect("put");
        let audio = blobs.put(b"ogg", "audio/ogg", None).await.expect("put");
        let file = blobs
            .put(b"pdf", "application/pdf", None)
            .await
            .expect("put");
        let blocks = vec![
            ContentBlock::Image {
                blob: image,
                mime_type: "image/png".to_owned(),
                filename: Some("   ".to_owned()),
                width: None,
                height: None,
            },
            ContentBlock::Audio {
                blob: audio,
                mime_type: "audio/ogg".to_owned(),
                filename: Some(String::new()),
                duration_ms: None,
            },
            ContentBlock::File {
                blob: file,
                filename: String::new(),
                mime_type: "application/pdf".to_owned(),
                duration_ms: None,
                page_count: None,
                size_bytes: None,
            },
        ];

        let (_text, attachments) = super::split_content(&blocks, &blobs).await;
        assert_eq!(attachments.len(), 3);
        for att in &attachments {
            assert_eq!(att.filename, None, "{:?} kept a blank name", att.kind);
        }
    }

    /// Normalisation must not eat a genuine name on the way out.
    #[tokio::test]
    async fn real_attachment_name_passes_through() {
        let blobs = MemoryBlobStore::new();
        let image = blobs.put(b"png", "image/png", None).await.expect("put");
        let blocks = vec![ContentBlock::Image {
            blob: image,
            mime_type: "image/png".to_owned(),
            filename: Some("holiday.png".to_owned()),
            width: None,
            height: None,
        }];

        let (_text, attachments) = super::split_content(&blocks, &blobs).await;
        assert_eq!(attachments[0].filename.as_deref(), Some("holiday.png"));
    }

    fn lazy_channel() -> ChannelType {
        ChannelType::from("custom-out-of-tree")
    }

    fn approval_on_lazy_channel(ask_id: &str) -> baybo_tools::ApprovalRequest {
        baybo_tools::ApprovalRequest {
            ask_id: ask_id.parse().unwrap(),
            tool_call_id: format!("use-{ask_id}"),
            session_id: baybo_model::SessionId::from("sess-lazy"),
            user_id: "u".to_string(),
            tool: "Bash".to_string(),
            accesses: Vec::new(),
            params_preview: "{}".to_string(),
            description: None,
        }
    }

    struct Asks {
        store: Arc<baybo_human_ask::test_support::MemoryHumanAskStore>,
        core: Arc<baybo_human_ask::AskCore>,
        queues: baybo_human_ask::AskQueues,
        manager: baybo_human_ask::HumanAskManager,
    }

    fn asks() -> Asks {
        let store = baybo_human_ask::test_support::MemoryHumanAskStore::new();
        let core = Arc::new(baybo_human_ask::AskCore::new(store.clone()));
        let queues = baybo_human_ask::AskQueues::new();
        let manager =
            baybo_human_ask::HumanAskManager::from_config(baybo_human_ask::HumanAskManagerConfig {
                core: Arc::clone(&core),
                queues: queues.clone(),
                resume_sink: Arc::new(baybo_human_ask::test_support::NoResume),
            });
        Asks {
            store,
            core,
            queues,
            manager,
        }
    }

    /// An approval raised on a lazily installed sidecar channel is answered
    /// through the manager's verb, like any built-in channel's.
    #[tokio::test]
    async fn a_lazy_channels_approval_resolves_through_the_manager() {
        let asks = asks();
        let registry = Arc::new(ChannelRegistry::new());
        let channel = resolve_or_install_channel(
            &registry,
            &lazy_channel(),
            &baybo_human_ask::AskChannels::new(Arc::clone(&asks.core), asks.queues.clone()),
        )
        .expect("lazy install");
        let gate = channel.approval_gate().expect("gate");
        let req = approval_on_lazy_channel("lazy-live");
        let session = req.session_id.clone();
        let parked = tokio::spawn(async move {
            gate.request(
                req,
                baybo_tools::AskSite {
                    channel: lazy_channel(),
                    turn_id: baybo_model::TurnId::default(),
                    phase: baybo_model::human_ask::AskPhase::BeforeExecute,
                },
                baybo_tools::AskCancel::never(),
            )
            .await
        });
        while channel.pending_approvals(&session).is_empty() {
            tokio::task::yield_now().await;
        }

        let ask_id: baybo_model::human_ask::AskId = "lazy-live".parse().expect("ask id");
        asks.manager
            .resolve(
                &ask_id,
                baybo_model::human_ask::AskResolution::Approval(
                    baybo_tools::ApprovalDecision::Approve,
                ),
            )
            .await
            .expect("resolve");
        assert_eq!(
            parked.await.expect("gate task"),
            baybo_tools::ApprovalOutcome::answered(baybo_tools::ApprovalDecision::Approve)
        );
        assert!(channel.pending_approvals(&session).is_empty());
    }

    /// After a restart the sidecar has not reconnected yet: the reload puts
    /// its pending ask on a queue no channel holds, and the first connection's
    /// lazy install attaches to that very queue.
    #[tokio::test]
    async fn a_reloaded_ask_waits_for_the_lazy_install() {
        let asks = asks();
        let req = approval_on_lazy_channel("lazy-dead");
        let session = req.session_id.clone();
        let ask_id: baybo_model::human_ask::AskId = "lazy-dead".parse().expect("ask id");
        asks.store.insert(baybo_store::HumanAskRow {
            ask_id: ask_id.clone(),
            session_id: session.clone(),
            channel: lazy_channel(),
            tool_call_id: req.tool_call_id.clone(),
            turn_id: baybo_model::TurnId::default(),
            kind: baybo_model::human_ask::AskKind::Approval,
            phase: baybo_model::human_ask::AskPhase::BeforeExecute,
            request: baybo_model::human_ask::AskRequest::Approval(req),
            created_at: chrono::Utc::now(),
            resolved_at: None,
            resolution: None,
            applied_at: None,
        });
        let report = asks.manager.reload_pending().await.expect("reload");
        assert_eq!(report.requeued, 1);

        let registry = Arc::new(ChannelRegistry::new());
        let channel = resolve_or_install_channel(
            &registry,
            &lazy_channel(),
            &baybo_human_ask::AskChannels::new(Arc::clone(&asks.core), asks.queues.clone()),
        )
        .expect("lazy install");
        let cards = channel.pending_approvals(&session);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].ask_id, "lazy-dead");

        asks.manager
            .resolve(
                &ask_id,
                baybo_model::human_ask::AskResolution::Approval(
                    baybo_tools::ApprovalDecision::Deny,
                ),
            )
            .await
            .expect("resolve");
        assert!(channel.pending_approvals(&session).is_empty());
        let row = asks.store.row(&ask_id).expect("row kept");
        assert_eq!(
            row.resolution,
            Some(baybo_model::human_ask::AskResolution::Approval(
                baybo_tools::ApprovalDecision::Deny
            ))
        );
    }
}
