//! Wire protocol shared by the gateway channel server and every
//! channel client.
//!
//! These are the **pure wire types** — `Frame`, `Message`, `MessageRole`,
//! the attachment / folder / task projections — plus the MessagePack codec.
//! They were extracted from `baybo-channels` into their own crate so the device
//! companion core can speak the exact same protocol without
//! pulling `baybo-channels → baybo-tools → { sqlite, axum, reqwest, … }`, a
//! chain that cannot cross-compile to iOS. `baybo-channels` re-exports this
//! crate as its `wire` module, so server-side consumers are unchanged.
//!
//! After the Channel / Connection / Subscription refactor a Register
//! frame only names the channel a connection serves; per-session
//! routing is expressed by explicit `Subscribe` / `Unsubscribe` frames
//! on `ChannelKind::Subscribed` channels. `ChannelKind::Multiplexed`
//! channels' connections (telegram, weixin, …) skip subscriptions
//! entirely and see every session of their channel type.
//!
//! Consumers: the TypeScript SDK at `sidecars/sdk/channel-ts/`, the built-in
//! TUI's WS client, the web chat page, and device companion clients. All speak the
//! types below verbatim, both encode/decode via MessagePack with named
//! fields.

use baybo_model::human_ask::{AskId, AskResolution, AskStepSummary, Question, QuestionAnswer};
#[cfg(test)]
use baybo_model::human_ask::{AskStepQuestion, QuestionOption};
use baybo_model::{ApprovalDecision, ChannelType, ResourceAccess, SessionId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Role discriminator on a [`Message`].
///
/// In-tree producers always set this explicitly: the agent emits
/// `Assistant`, sidecars and inbound echo emit `User`. Default is
/// `Assistant` so a wire frame that omits the field decodes as an
/// agent reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-export",
    ts(export, export_to = "../../../sidecars/sdk/channel-ts/src/generated/")
)]
pub enum MessageRole {
    User,
    #[default]
    Assistant,
}

/// How an ask left the pending set, on [`Frame::AskResolved`]. Kind-agnostic:
/// an approval a human decided and a question they answered are both
/// `Answered`; an approval's decision rides beside it in
/// [`Frame::AskResolved::decision`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-export",
    ts(export, export_to = "../../../sidecars/sdk/channel-ts/src/generated/")
)]
pub enum AskOutcomeKind {
    Answered,
    Declined,
    Cancelled,
    /// Nobody decided: `/stop`, a card close, the user moved on, or a
    /// during-execute approval's deadline passed.
    Abandoned,
}

/// What clients learn when `resolution` closes an ask: how it closed, and a
/// human's decision when one decided an approval. The one projection of an
/// [`AskResolution`] onto [`Frame::AskResolved`] — answer payloads and
/// server-side distinctions stay behind it.
pub fn ask_close(resolution: &AskResolution) -> (AskOutcomeKind, Option<ApprovalDecision>) {
    match resolution {
        AskResolution::Approval(decision) => (AskOutcomeKind::Answered, Some(*decision)),
        AskResolution::Answered(_) => (AskOutcomeKind::Answered, None),
        AskResolution::Declined | AskResolution::PolicyDenied => (AskOutcomeKind::Declined, None),
        AskResolution::Cancelled => (AskOutcomeKind::Cancelled, None),
        AskResolution::Abandoned | AskResolution::TimedOut => (AskOutcomeKind::Abandoned, None),
    }
}

/// Error surface for frame encode/decode.
#[derive(Debug, Error)]
pub enum WireError {
    #[error("encode: {0}")]
    Encode(#[from] rmp_serde::encode::Error),

    #[error("decode: {0}")]
    Decode(#[from] rmp_serde::decode::Error),
}

/// Discriminator on a [`WireAttachment`]. Maps 1:1 to the matching
/// [`baybo_model::ContentBlock`] variant on either side of the bridge.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-export",
    ts(export, export_to = "../../../sidecars/sdk/channel-ts/src/generated/")
)]
pub enum AttachmentKind {
    Image,
    Audio,
    File,
}

/// Source side of a [`Frame::SessionActivity`] event. Lets clients
/// render kind-specific UI hints (e.g. "you typed in another tab" vs
/// "agent replied") without inspecting any other frame.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-export",
    ts(export, export_to = "../../../sidecars/sdk/channel-ts/src/generated/")
)]
pub enum ActivityKind {
    /// A user message landed on the session — either typed in another
    /// tab of the same operator, or arrived via a non-http channel
    /// (telegram/weixin) that the operator also watches.
    User,
    /// The agent emitted toward the session: streaming `AnswerDelta`, a
    /// final `Message`, or a `Notice`. First AnswerDelta of a stream is the
    /// "agent started responding" signal; throttling collapses the
    /// rest.
    Assistant,
}

/// Which plane of a project changed, so a client refetches one thing
/// instead of reloading the board, the detail page and the run log at
/// once. A discriminant, not a payload — the same role [`ActivityKind`]
/// plays on [`Frame::SessionActivity`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-export",
    ts(export, export_to = "../../../sidecars/sdk/channel-ts/src/generated/")
)]
pub enum ProjectChangeScope {
    /// The project row itself — renamed, re-described, archived.
    Project,
    /// The board: an issue was created, edited, moved, blocked, cancelled.
    Board,
    /// One issue's execution state — a run was queued, started, settled.
    Run,
    /// One issue's timeline gained an entry — a comment, or a system note.
    /// Distinct from [`Self::Board`] because no card moved: a board that
    /// refetched every column to learn somebody said something would be
    /// doing the most expensive thing for the least reason.
    Timeline,
    /// Forward-compatible fallback: an older client still receives the frame
    /// and can conservatively refetch instead of failing the whole decode.
    #[serde(other)]
    Unknown,
}

/// Reference to a media payload that travels alongside a [`Message`].
/// The bytes themselves never ride the WS — they live in the gateway's
/// `BlobStore` and are uploaded / fetched out-of-band via
/// `POST/GET /v1/blobs/*` (HTTP, same channel-token auth as the WS).
/// The wire only carries the content-addressed `blob_id` so the frame
/// stays small even for 100 MiB attachments and head-of-line blocking
/// can't take out unrelated traffic on the same connection.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-export",
    ts(export, export_to = "../../../sidecars/sdk/channel-ts/src/generated/")
)]
pub struct WireAttachment {
    pub kind: AttachmentKind,
    /// Capability id from the `BlobStore` (`"sha256:<64hex>.<read_token>"`).
    pub blob_id: String,
    pub mime_type: String,
    /// Byte length of the underlying blob. Sidecars consume this to
    /// short-circuit a download when the platform's send limit is
    /// smaller than the blob. `u32` (4 GiB) is plenty given the
    /// gateway's 100 MiB upload cap, and avoids the TS-side
    /// `BigInt` round-trip that the default `@msgpack/msgpack`
    /// encoder rejects.
    pub size: u32,
    /// Original filename for `File` kind. Servers ignore for image /
    /// audio (where the platform usually picks its own name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub filename: Option<String>,
    /// Playback length in milliseconds for `Audio` (probed at attach
    /// time). `None` when unknown — inbound channel audio, unparseable
    /// containers, rows persisted before the field existed. Lets a client
    /// render a track's length before downloading a byte.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub duration_ms: Option<u32>,
}

/// The canonical user-visible message in either direction. A single
/// connection may carry messages for many `user_id`s — broadcast
/// channels (telegram / weixin) multiplex platform users onto one
/// WebSocket.
///
/// `role` disambiguates direction inside the wire: `User` for inbound
/// or the server's echo of inbound, `Assistant` for agent output.
/// Defaults to `Assistant` so a hypothetical decoder that misses the
/// field still renders an agent reply (the historical assumption).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-export",
    ts(export, export_to = "../../../sidecars/sdk/channel-ts/src/generated/")
)]
pub struct Message {
    pub content: String,
    #[cfg_attr(feature = "ts-export", ts(type = "string"))]
    pub session_id: SessionId,
    pub user_id: String,
    #[cfg_attr(feature = "ts-export", ts(type = "string"))]
    pub channel_type: ChannelType,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub bot_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<WireAttachment>,
    /// Platform-native message id (Telegram `update_id`, Weixin
    /// `msg_id`, …). When non-empty the gateway dedups inbound traffic
    /// per `(channel_type, bot_id, platform_msg_id)` so a sidecar that
    /// replays its long-poll buffer after a restart doesn't double-fire
    /// the agent. Sidecars without a stable platform id (or that don't
    /// care to dedup) leave it empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub platform_msg_id: String,
    /// Who said it. Server-echo of inbound carries `User`; agent output
    /// carries `Assistant`.
    #[serde(default)]
    pub role: MessageRole,
    /// Persisted `session_messages.ordinal` of this row, when known.
    /// The final assistant reply carries its persisted ordinal so
    /// clients can advance their sync cursor past live emissions; the
    /// server's pre-persist echo of inbound (role=User) leaves it
    /// `None` by design — durability for a send is confirmed by an
    /// ordinal-stamped row from the REST sync/backfill surface, keyed
    /// by `platform_msg_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub ordinal: Option<i64>,
}

/// Maximum number of user messages allowed in one inbound [`Frame::Messages`]
/// batch. Gateway validation and agent-side defense-in-depth share this so the
/// WS boundary and router contract cannot drift.
pub const MAX_MESSAGE_BATCH_MESSAGES: usize = 64;

/// Maximum aggregate UTF-8 text bytes allowed across one inbound
/// [`Frame::Messages`] batch.
pub const MAX_MESSAGE_BATCH_TEXT_BYTES: usize = 64 * 1024;

/// Maximum attachments allowed on one inbound message — aggregate across a
/// [`Frame::Messages`] batch, and per-message on a singular [`Frame::Message`].
/// Attachments carry blob IDs, not bytes; this caps fan-out and downstream
/// per-message conversion work.
pub const MAX_MESSAGE_BATCH_ATTACHMENTS: usize = 64;

/// One slash command published to a sidecar's native command surface
/// (Telegram `setMyCommands`, Discord application commands, …). The
/// gateway is the single source of truth for the command list and
/// pushes it via [`Frame::SlashManifest`] after RegisterAck so the
/// sidecar doesn't have to keep its own copy in sync.
///
/// `command` is the bare command name (no leading `/`). Telegram's
/// rule (`[a-z0-9_]{1,32}`) is the most restrictive — keep entries
/// inside it for portability across platforms.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-export",
    ts(export, export_to = "../../../sidecars/sdk/channel-ts/src/generated/")
)]
pub struct SlashCommandSpec {
    pub command: String,
    pub description: String,
}

/// One chat-list folder on the wire — a presentation projection of a
/// session folder for the web sidebar. Carried in the full-snapshot
/// [`Frame::FoldersChanged`]. `parent_id` is `null`/absent for a
/// top-level folder.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-export",
    ts(export, export_to = "../../../sidecars/sdk/channel-ts/src/generated/")
)]
pub struct FolderView {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub parent_id: Option<String>,
    pub name: String,
    pub position: i64,
    #[cfg_attr(feature = "ts-export", ts(type = "string"))]
    pub created_at: DateTime<Utc>,
}

/// A folder reassignment carried on [`SessionPatch::folder_id`]. Modelled
/// as an explicit two-state enum (NOT `Option<Option<String>>`) so the
/// MessagePack + ts-rs round-trip cleanly distinguishes the two meanings
/// from "field absent" (= no change): `Set` moves the session into a
/// folder, `Uncategorized` clears the assignment.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-export",
    ts(export, export_to = "../../../sidecars/sdk/channel-ts/src/generated/")
)]
pub enum FolderChange {
    Set { id: String },
    Uncategorized,
}

/// One task on the wire — a flattened, presentation-only projection of a
/// `session_tasks` row for the web checklist. `subject` is the title shown in
/// the list (the `description` body stays server-side). `status` is a
/// lower-case string (`"pending"` / `"in_progress"` / `"completed"`) so
/// third-party clients don't need a typed enum.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-export",
    ts(export, export_to = "../../../sidecars/sdk/channel-ts/src/generated/")
)]
pub struct TaskView {
    pub id: String,
    pub subject: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
}

impl From<baybo_model::Task> for TaskView {
    fn from(task: baybo_model::Task) -> Self {
        Self {
            id: task.id.to_string(),
            subject: task.subject,
            status: task.status.as_str().to_string(),
            depends_on: task.depends_on.iter().map(|d| d.to_string()).collect(),
        }
    }
}

/// Kind discriminant for a [`WireWorkStep`] — serialized as `"reasoning"` /
/// `"prose"` / `"tool"` / `"status"`. A typed enum (mirrors [`AttachmentKind`])
/// so the discriminant round-trips cleanly through ts-rs.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-export",
    ts(export, export_to = "../../../sidecars/sdk/channel-ts/src/generated/")
)]
pub enum WireWorkStepKind {
    /// A model reasoning ("thinking") chunk.
    Reasoning,
    /// Answer prose that streamed mid-turn but was superseded by more work.
    Prose,
    /// A tool call (started, and — if it finished within the buffered turn —
    /// completed).
    Tool,
    /// The progress observer's transient narration (`AgentEvent::Progress`) —
    /// the work block's dim "what's happening now" line. Carried in
    /// [`WireWorkStep::text`]; the client folds it exactly like the live
    /// `notice { transient: true }` frame it mirrors.
    Status,
}

/// One step inside a turn's in-flight work block, carried in the
/// [`Frame::SubscribeState`] bundle. Mirrors the client's rendered work-step model:
/// `reasoning` / `prose` bodies live in [`Self::text`]; a `tool` step carries
/// the call's `call_id` (so a later live [`Frame::ToolCompleted`] still pairs by
/// id), a display `tool` name + optional `label`, and — once the call finished
/// within the buffered turn — a `status` (`"ok"` / `"error"` / `"denied"`, else
/// the tool is still running) and a `summary`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-export",
    ts(export, export_to = "../../../sidecars/sdk/channel-ts/src/generated/")
)]
pub struct WireWorkStep {
    pub kind: WireWorkStepKind,
    /// Reasoning trace or superseded prose body. Empty for `tool` steps.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// Pairs a `tool` step with a later live [`Frame::ToolCompleted`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub call_id: Option<String>,
    /// Persisted assistant message containing this tool call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub message_ordinal: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional, type = "unknown"))]
    pub tool_input: Option<baybo_model::ToolInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub result_ordinal: Option<i64>,
    /// Tool name, set when `kind == Tool`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub tool: Option<String>,
    /// Human preview for the call (path / command / url), when the live
    /// `progress_label` was present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub label: Option<String>,
    /// `"ok"` / `"error"` / `"denied"` once the call completed within the
    /// buffered turn; `None` while it is still running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub status: Option<String>,
    /// Short result summary, set alongside `status` on completion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub summary: Option<String>,
    /// Decision the call's approval prompt returned, once it completed
    /// within the buffered turn; `None` when it never prompted (or is
    /// still running / still waiting on the prompt).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional, type = "string"))]
    pub approval: Option<ApprovalDecision>,
    /// Typed summary of a finished `AskUser` call, derived server-side from
    /// its input and result so live tabs and REST reloads render the same card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub ask: Option<AskStepSummary>,
    /// When this step happened, so a client can time the stretches BETWEEN the
    /// model's mid-turn remarks rather than only the turn as a whole. Stamped
    /// as the buffer records the event; the REST reconstruction stamps its own
    /// steps from the source row's `created_at`, so the two planes agree on a
    /// turn's shape after a reload. `None` from a gateway that predates this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional, type = "string"))]
    pub at: Option<DateTime<Utc>>,
}

impl WireWorkStep {
    /// A reasoning ("thinking") step.
    pub fn reasoning(text: String) -> Self {
        Self {
            message_ordinal: None,
            tool_input: None,
            result_ordinal: None,
            kind: WireWorkStepKind::Reasoning,
            text,
            call_id: None,
            tool: None,
            label: None,
            status: None,
            summary: None,
            approval: None,
            ask: None,
            at: None,
        }
    }

    /// A superseded mid-turn answer-prose step.
    pub fn prose(text: String) -> Self {
        Self {
            message_ordinal: None,
            tool_input: None,
            result_ordinal: None,
            kind: WireWorkStepKind::Prose,
            text,
            call_id: None,
            tool: None,
            label: None,
            status: None,
            summary: None,
            approval: None,
            ask: None,
            at: None,
        }
    }

    /// A transient progress-narration step (the progress observer's line).
    pub fn status(text: String) -> Self {
        Self {
            message_ordinal: None,
            tool_input: None,
            result_ordinal: None,
            kind: WireWorkStepKind::Status,
            text,
            call_id: None,
            tool: None,
            label: None,
            status: None,
            summary: None,
            approval: None,
            ask: None,
            at: None,
        }
    }

    /// Stamp this step with when it happened. Chained at construction so the
    /// caller decides the source of truth — the buffer's record for a live
    /// step, the source row's `created_at` for a reconstructed one.
    #[must_use]
    pub fn stamped(mut self, at: DateTime<Utc>) -> Self {
        self.at = Some(at);
        self
    }

    /// A tool step (status / summary filled in later on completion). `call_id`
    /// is `Some` for a still-running in-flight tool (so a later live
    /// `ToolCompleted` can pair by id) and `None` for a completed-turn replay
    /// (nothing live to pair with).
    pub fn tool(call_id: Option<String>, tool: Option<String>, label: Option<String>) -> Self {
        Self {
            message_ordinal: None,
            tool_input: None,
            result_ordinal: None,
            kind: WireWorkStepKind::Tool,
            text: String::new(),
            call_id,
            tool,
            label,
            status: None,
            summary: None,
            approval: None,
            ask: None,
            at: None,
        }
    }
}

/// Whether a turn (the session's in-flight reply) is being produced at
/// snapshot time, carried in the [`Frame::SubscribeState`] bundle.
/// `started_at` is `Some` iff `active` — it doubles as the turn's
/// identity for the client-side staleness test: the snapshot's
/// turn/work halves are discarded only when the client already holds a
/// turn-end signal for the *same* turn, matched by `started_at`, never
/// by comparing a sync cursor against `as_of_ordinal` (the cursor
/// advances mid-turn as tool rows persist).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-export",
    ts(export, export_to = "../../../sidecars/sdk/channel-ts/src/generated/")
)]
pub struct TurnSnapshot {
    pub active: bool,
    /// `Some` iff `active`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional, type = "string"))]
    pub started_at: Option<DateTime<Utc>>,
}

/// One pending tool-approval prompt, carried in the
/// [`Frame::SubscribeState`] bundle as part of the authoritative
/// replacement set for the session. Field-compatible with the live
/// [`Frame::ApprovalRequested`] (minus `session_id`, which the bundle
/// carries once) so clients render both through the same card.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-export",
    ts(export, export_to = "../../../sidecars/sdk/channel-ts/src/generated/")
)]
pub struct ApprovalCard {
    #[cfg_attr(feature = "ts-export", ts(type = "string"))]
    pub ask_id: AskId,
    /// `call_id` of the TOOL call the prompt blocks — see
    /// [`Frame::ApprovalRequested::tool_call_id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user_id: String,
    pub tool: String,
    pub accesses: Vec<ResourceAccess>,
    pub params_preview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub description: Option<String>,
}

/// One pending `AskUser` prompt carried in [`Frame::SubscribeState`].
/// Field-compatible with [`Frame::QuestionAsked`] minus `session_id`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-export",
    ts(export, export_to = "../../../sidecars/sdk/channel-ts/src/generated/")
)]
pub struct QuestionCard {
    /// Position among all pending asks in this session snapshot.
    pub queue_index: usize,
    #[cfg_attr(feature = "ts-export", ts(type = "string"))]
    pub ask_id: AskId,
    pub tool_call_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user_id: String,
    pub questions: Vec<Question>,
}

/// Client answer payload on [`Frame::AnswerQuestion`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-export",
    ts(export, export_to = "../../../sidecars/sdk/channel-ts/src/generated/")
)]
pub enum QuestionReply {
    Answered { answers: Vec<QuestionAnswer> },
    Cancelled,
}

/// Frame envelope. Tagged on the `kind` field so the receive side
/// never has to guess. Encoded with
/// [`rmp_serde::to_vec_named`] so field names
/// round-trip — makes it trivial to hand-write a TypeScript decoder.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-export",
    ts(export, export_to = "../../../sidecars/sdk/channel-ts/src/generated/")
)]
pub enum Frame {
    /// First frame after the WebSocket handshake. Names the channel
    /// this connection serves. `token` is the connection's capability
    /// token (injected via `BAYBO_CHANNEL_TOKEN`); for the built-in TUI
    /// the field is left empty because the channel-auth middleware
    /// already validated a vault-issued token on the upgrade request.
    ///
    /// Per-session interest is expressed by subsequent `Subscribe`
    /// frames, not by the Register frame. `Multiplexed`-kind channels
    /// (telegram, weixin) auto-subscribe to every session of their
    /// type and ignore Subscribe entirely.
    Register {
        token: String,
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        channel_type: ChannelType,
    },
    /// Server response to `Register`. `ok: false` carries a
    /// human-readable reason.
    RegisterAck { ok: bool, reason: Option<String> },
    /// Client → server. Subscribe this connection to `session_id`.
    /// Server returns no per-Subscribe ack — the connection sees
    /// outbound frames for that session start arriving, led by one
    /// [`Frame::SubscribeState`] bundle. `Subscribed`-kind only;
    /// `Multiplexed` clients sending Subscribe receive a `Notice`
    /// (level=`"error"`) and the frame is dropped.
    ///
    /// The server replays no history on subscribe — transcript
    /// recovery is the client's REST sync call
    /// (`GET /v1/chat/sessions/{id}/sync`), the one forward-recovery
    /// pull for every scenario.
    Subscribe {
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        session_id: SessionId,
    },
    /// Client → server. Drop one subscription. Idempotent (no error if
    /// the connection wasn't subscribed).
    Unsubscribe {
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        session_id: SessionId,
    },
    /// Server → client: the one atomic state-plane bundle, sent
    /// immediately after a `Subscribe` registers. REPLACES the client's
    /// prior view of the session's current state: whether a turn is in
    /// flight (`turn`), the in-flight work block streamed so far
    /// (`work_steps`, empty unless mid-turn), the authoritative pending
    /// approval set (full cards from one atomic queue read), and the
    /// planning checklist (`tasks`). `as_of_ordinal` is the session's
    /// newest persisted ordinal at snapshot time — it orders the bundle
    /// against sync pages, but staleness of the turn/work halves is
    /// judged by turn identity ([`TurnSnapshot::started_at`]), never by
    /// ordinal arithmetic. Live `TurnState` / `TaskList` /
    /// `ApprovalRequested` / `AskResolved` frames arriving after
    /// this bundle win by normal frame order.
    SubscribeState {
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        session_id: SessionId,
        /// Newest persisted `session_messages.ordinal` at snapshot
        /// time; `None` for a session with no rows yet.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-export", ts(optional))]
        as_of_ordinal: Option<i64>,
        turn: TurnSnapshot,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        work_steps: Vec<WireWorkStep>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pending_approvals: Vec<ApprovalCard>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pending_questions: Vec<QuestionCard>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tasks: Vec<TaskView>,
    },
    /// Server → client: the server dropped one or more frames it owed
    /// this connection (slow-consumer drop on the bounded per-connection
    /// queue). `Some(id)` scopes the loss to one session — the client
    /// runs sync for it. `None` means the loss couldn't be attributed
    /// to a session (a dropped session-less broadcast such as
    /// `SessionActivity` / `SessionUpdated` / `FoldersChanged`) — the
    /// client syncs every subscribed session and refetches the session
    /// list + folders. Best-effort by construction (it rides the same
    /// queue it reports on); the client-side periodic safety-net sync
    /// backstops a lost Gap.
    Gap {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-export", ts(optional, type = "string"))]
        session_id: Option<SessionId>,
    },
    /// A user-visible message flowing in either direction. Inbound it
    /// is user input (role=User); outbound it is either the agent's
    /// final response for a turn (role=Assistant) or the server's
    /// echo of inbound to other subscribers of the same session
    /// (role=User).
    Message(Message),
    /// Client → server. Several user messages for **one** session that
    /// must run as a single coalesced turn — the web "send every queued
    /// message at once" affordance. Delivered to the actor atomically (as
    /// one mailbox item) so the actor's coalescing can't lose stragglers to
    /// the per-message router latency, which a burst of separate
    /// [`Frame::Message`]s would. The server echoes each entry back as its
    /// own [`Frame::Message`] (role=User) so every subscriber renders the
    /// same N rows, then runs one merged turn with one reply. Outbound never
    /// uses this kind.
    Messages { messages: Vec<Message> },
    /// Server → client: incremental assistant **answer** text chunk for
    /// the in-flight response on a session (the reply prose — distinct
    /// from `Reasoning`, the thinking trace). Channels without a partial
    /// surface may drop this. `user_id` mirrors the Message frame so
    /// sidecars that route outbound by platform user (Telegram chat,
    /// Discord DM) don't need a `session_id → user` reverse map.
    /// Empty string for non-user-addressed emissions (cron, system).
    AnswerDelta {
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        session_id: SessionId,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        user_id: String,
        text: String,
    },
    /// Server → client: incremental model reasoning ("thinking") chunk
    /// for the in-flight response. Rendered dim/collapsible; channels
    /// without a reasoning surface drop it. `user_id` mirrors `AnswerDelta` —
    /// empty string for non-user-addressed emissions (cron, system).
    Reasoning {
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        session_id: SessionId,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        user_id: String,
        text: String,
    },
    /// Server → client: a tool call started. Clients render it as a live
    /// work-progress line; `label` is a human preview (falling back to
    /// `tool` when absent) and `call_id` pairs it with the later
    /// `ToolCompleted`. Channels without a progress surface drop it.
    ToolStarted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-export", ts(optional))]
        message_ordinal: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-export", ts(optional, type = "unknown"))]
        tool_input: Option<baybo_model::ToolInput>,
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        session_id: SessionId,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        user_id: String,
        call_id: String,
        tool: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-export", ts(optional))]
        label: Option<String>,
    },
    /// Server → client: a tool call finished. `status` is a lower-case
    /// string (`"ok"` / `"error"` / `"denied"`) like `Notice.level`, so
    /// third-party clients don't need a typed enum; `summary` is a short
    /// result rendering. Pairs with `ToolStarted` by `call_id`.
    /// `approval` is the decision the call's approval prompt returned
    /// (absent when it never prompted) so clients can label the step.
    ToolCompleted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-export", ts(optional))]
        result_ordinal: Option<i64>,
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        session_id: SessionId,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        user_id: String,
        call_id: String,
        status: String,
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-export", ts(optional, type = "string"))]
        approval: Option<ApprovalDecision>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-export", ts(optional))]
        ask: Option<AskStepSummary>,
    },
    /// Server → client: a coarse turn-phase transition for a transient
    /// status line. `phase` is a lower-case string (today `"compacting"` /
    /// `"compacted"` for context compaction start/end); clients show a
    /// spinner/banner on the start and clear it on the matching end, and
    /// surfaces without one drop it.
    Status {
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        session_id: SessionId,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        user_id: String,
        phase: String,
    },
    /// Server → client: out-of-band notice surfaced by the agent
    /// (skill warnings, degraded-mode banners). `level` is a lower-
    /// case string (`"warn"` / `"error"`) so third-party clients don't
    /// need a typed enum to render it.
    Notice {
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        session_id: SessionId,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        user_id: String,
        level: String,
        text: String,
        /// `true` for a *transient* mid-turn progress update (the progress
        /// observer) rather than a terminal notice. Clients that render a
        /// per-turn work block must fold it into the open block and keep
        /// the turn going; clients without one render it like any notice.
        /// Omitted on the wire when `false` (the default), so existing
        /// terminal notices are byte-identical.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        transient: bool,
        /// `Some(true)` only for a tool-authored aside emitted while the turn
        /// keeps running (`SessionNotifier`): work-block clients may fold it
        /// into the open turn card as a leveled step. `Some(false)` for
        /// terminal or durable notices — turn failures, `/stop` acks,
        /// `/compact` confirmations — which must stay a visible standalone
        /// row. The emitter declares this because the client cannot infer it:
        /// a terminal notice races ahead of `turn_state{inactive}`, so "the
        /// turn looks live" proves nothing.
        ///
        /// Deliberately a TRI-STATE, not a defaulted bool: the gateway always
        /// sets `Some`, so `None` means the frame crossed a peer that
        /// predates the field — clients then fall back to the legacy
        /// fold-if-active heuristic. A defaulted `bool` cannot survive a
        /// re-encode hop (the iOS FFI decodes into this shared struct and
        /// re-encodes for its webview): absence would be manufactured into
        /// `false` and the fallback could never fire. `skip_serializing_if`
        /// keeps `None` absent across exactly that hop.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mid_turn: Option<bool>,
        /// The persisted control event's stable transcript row id (`n<seq>`)
        /// when this notice was recorded durably BEFORE being emitted (the
        /// blank-reply fallback, the `/compact` confirmation). Clients key
        /// their live-minted notice row by it so the row the next sync
        /// redelivers dedups by id instead of rendering the same text twice.
        /// Absent for live-only notices and for ones persisted only after
        /// the emit (the `/stop` acks, which clients pull via sync instead).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        durable_id: Option<String>,
    },
    /// Server → client: the session's full planning checklist after it changed
    /// (a `Task*` call) or at turn start. An idempotent snapshot
    /// that REPLACES the client's prior list for this session — not a delta.
    /// Empty `tasks` means the list is currently empty. Clients without a
    /// checklist surface drop it.
    TaskList {
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        session_id: SessionId,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        user_id: String,
        tasks: Vec<TaskView>,
    },
    /// Server → client: whether a turn (the session's in-flight reply)
    /// is currently being produced. An idempotent snapshot, recomputed
    /// from the turn store and broadcast by the turn-state projector on
    /// every turn lifecycle transition — the `Pending → InProgress` start
    /// edge (`active: true` + start instant) and the terminal edges
    /// (`active: false`, so the close can't be skipped by an error or
    /// crash). A late joiner (new tab, reconnect) learns the in-flight
    /// turn from the [`Frame::SubscribeState`] bundle instead — this
    /// frame is live-update only. Clients that infer turn activity
    /// locally (TUI, sidecars) drop it.
    TurnState {
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        session_id: SessionId,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        user_id: String,
        active: bool,
        /// `Some` iff `active`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-export", ts(optional, type = "string"))]
        started_at: Option<DateTime<Utc>>,
    },
    /// Server → client: a tool call is blocked waiting for the
    /// channel's user to approve or deny. Clients with an approval UX
    /// should echo a [`Frame::ResolveApproval`] back; clients without
    /// one can ignore it. The prompt stays pending (across a gateway
    /// restart too) until a client answers it or the turn moves on — only a
    /// during-execute approval expires, after 30 minutes — and
    /// [`Frame::AskResolved`] retires it either way.
    ApprovalRequested {
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        ask_id: AskId,
        /// `call_id` of the TOOL call this prompt blocks (the id
        /// `ToolStarted`/`ToolCompleted` carry — NOT this frame's own
        /// `ask_id`, which is minted per prompt). Lets clients badge
        /// the exact work step that is waiting. The gateway always sends
        /// it; optional only so a client still parses an older gateway's
        /// frames, which omitted it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-export", ts(optional))]
        tool_call_id: Option<String>,
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        session_id: SessionId,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        user_id: String,
        tool: String,
        accesses: Vec<ResourceAccess>,
        params_preview: String,
        /// Optional human-readable label or warning the tool attached via
        /// `Tool::pre_execute_ask` (defaulting to `Tool::progress_label`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    /// Server → client: a pending ask of any kind left the pending set —
    /// answered, declined, or abandoned. Emitted once for every close, so
    /// every client showing the card drops it, however it closed.
    AskResolved {
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        ask_id: AskId,
        outcome: AskOutcomeKind,
        /// What a human decided, when this was an approval somebody
        /// answered — what a client labels the blocked work step with.
        /// Absent for questions and for every undecided close.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-export", ts(optional, type = "string"))]
        decision: Option<ApprovalDecision>,
    },
    /// Client → server: resolve a pending approval the client
    /// previously saw in an [`Frame::ApprovalRequested`].
    ResolveApproval {
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        ask_id: AskId,
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        decision: ApprovalDecision,
    },
    /// Server → client: the model called `AskUser` and is waiting for the
    /// user's structured answers. Stays pending (across restarts too) until a
    /// client sends [`Frame::AnswerQuestion`] or the turn moves on;
    /// [`Frame::AskResolved`] retires it either way.
    QuestionAsked {
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        ask_id: AskId,
        tool_call_id: String,
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        session_id: SessionId,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        user_id: String,
        questions: Vec<Question>,
    },
    /// Client → server: answer or decline a pending question the client saw in
    /// [`Frame::QuestionAsked`] or [`Frame::SubscribeState`].
    AnswerQuestion {
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        ask_id: AskId,
        reply: QuestionReply,
    },
    /// Client → server: persist one submitted input line to the
    /// server-side history store. Used by the built-in TUI to get
    /// zsh-style history without the client holding any encryption key
    /// itself — the gateway's `baybo_security::SecretVault` is the
    /// single writer. Fire-and-forget; the server does not ack
    /// per-append.
    HistoryAppend {
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        session_id: SessionId,
        entry: String,
    },
    /// Server → client: the full history ring the TUI should rehydrate
    /// its in-memory scrollback from. Sent exactly once right after
    /// `RegisterAck { ok: true }` for the TUI channel; sidecars never
    /// receive this.
    HistorySnapshot {
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        session_id: SessionId,
        entries: Vec<String>,
    },
    /// Server → client: attach a new bot (or other per-tenant
    /// credential) to a broadcast sidecar that multiplexes many
    /// tenants over one WS. For the Telegram channel `bot_id` is an
    /// operator-chosen stable label and `token` is the @BotFather
    /// token. Sidecars reply with [`Frame::BotStatus`] to ack.
    StartBot { bot_id: String, token: String },
    /// Server → client: detach a previously-attached bot. The sidecar
    /// stops polling for that bot and drops its in-process state.
    StopBot { bot_id: String },
    /// Client → server: ack for a `StartBot` / `StopBot` command.
    /// `ok: true` means the command ran; `ok: false` carries a
    /// human-readable reason so baybo can surface it (e.g. bad token).
    BotStatus {
        bot_id: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-export", ts(optional))]
        message: Option<String>,
    },
    /// Server → client: gateway-authored list of slash commands the
    /// sidecar should publish on its native command surface (e.g.
    /// Telegram's `setMyCommands`). Sent once right after a successful
    /// `RegisterAck` for broadcast channels; the manifest replaces any
    /// prior list. Sidecars that don't surface client-side autocomplete
    /// may ignore this.
    SlashManifest { commands: Vec<SlashCommandSpec> },
    /// Server → client: the chat-list folder tree changed (create /
    /// rename / delete / reorder / reparent). Broadcast to every
    /// `http` connection as a full snapshot — clients replace their local
    /// folder list wholesale, no patch-merge. Folders are few, so the
    /// snapshot is tiny. Per-session `folder_id` reassignment rides
    /// [`SessionPatch`] instead. Sidecars and non-web channels ignore it.
    FoldersChanged { folders: Vec<FolderView> },
    /// Server → client: structural session-metadata change. Broadcast
    /// to every connection on the `http` channel regardless of
    /// subscription so every open chat tab converges on the new state
    /// without a full list refetch. Sidecars and non-web channels
    /// ignore this frame.
    ///
    /// Reserved for low-frequency, operator-driven mutations: Create,
    /// Hide, Unhide. Per-turn liveness bumps are a separate frame
    /// ([`Frame::SessionActivity`]) so this one stays sparse and
    /// cacheable.
    ///
    /// Patch semantics — see [`SessionPatch`]:
    /// * fields the producer didn't touch are absent (`None`); clients
    ///   merge present fields onto their local row and leave the rest;
    /// * a patch for a `session_id` the client doesn't yet know
    ///   constructs a new row iff it carries enough fields (currently
    ///   `created_at` + `last_active`); otherwise the patch is dropped
    ///   and the client picks the session up at next list refetch.
    ///
    /// Producers: `POST /v1/chat/sessions` (Created — full patch),
    /// `DELETE /v1/chat/sessions/:id` (hidden=true), `unhide` (full
    /// patch).
    SessionUpdated {
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        session_id: SessionId,
        patch: SessionPatch,
    },
    /// Server → client: a session just had activity (a user message
    /// landed, or the agent emitted output). Broadcast to every
    /// connection on the `http` channel regardless of subscription —
    /// that is the whole point: a sidebar tab whose operator is
    /// looking at session A still gets a cheap unread signal for
    /// session F, without having to subscribe to F and pay for the
    /// full AnswerDelta stream.
    ///
    /// Throttled at the broadcaster (see
    /// `gateway::channel::session_pulse`) to one frame per
    /// `(session_id, kind)` per ~1.5 s window. `kind` lets the client
    /// distinguish "user typed in another tab" (might already be
    /// visible elsewhere) from "agent replied" (truly inbound from
    /// the client's perspective).
    ///
    /// Receivers project `at` onto their local `last_active` for the
    /// session — that's what drives sidebar age strings and
    /// most-recent-first sort — and bump the unread badge if the
    /// session isn't currently in the foreground. Sidecars and TUI
    /// ignore this frame.
    SessionActivity {
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        session_id: SessionId,
        /// Renamed from the natural `kind` because `kind` is the
        /// Frame-level serde discriminator — a same-named variant
        /// field would collide on the wire.
        source: ActivityKind,
        #[cfg_attr(feature = "ts-export", ts(type = "string"))]
        at: DateTime<Utc>,
    },
    /// Server → client: a deck card's service emitted a fresh snapshot.
    /// Broadcast to every connection on the owner channel regardless of
    /// subscription (the [`Frame::SessionActivity`] pattern) — the deck
    /// tab has no session to subscribe to, so a session-scoped frame
    /// could never reach it. Clients accept the push iff `seq` is
    /// greater than their cached seq for the card; on a
    /// [`Frame::DeckChanged`]-triggered refetch they replace cached
    /// snapshot + seq unconditionally. `payload` is the card's own JSON
    /// text, opaque to the gateway beyond rate/size policing. Clients
    /// without deck UI (web today, sidecars, TUI) ignore this frame.
    DeckCardData {
        card_id: String,
        /// Persisted per-card monotonic counter (`deck_cards.last_seq`)
        /// assigned by the gateway at emit-accept time — never derived
        /// from the prunable snapshot table, so it cannot regress
        /// across a gateway restart. `u32` for the same reason as
        /// [`WireAttachment::size`]: avoids the TS-side `BigInt`
        /// round-trip the default msgpack encoder rejects.
        seq: u32,
        payload: String,
    },
    /// Server → client: deck structure changed — install, update,
    /// delete, restore, enable, disable, quarantine, layout. Carries no
    /// payload; clients respond by refetching `GET /v1/deck` (the
    /// refetch also replaces cached snapshots + seqs). Clients without
    /// deck UI ignore this frame.
    DeckChanged,
    /// Server → client: something changed inside a project — a board move,
    /// a run transition. Broadcast to every connection on the owner
    /// channel regardless of subscription, exactly like
    /// [`Frame::DeckChanged`]: a board has no session to subscribe to, so
    /// a session-scoped frame could never reach the page.
    ///
    /// Carries no state, only what to refetch. Deliberately not a patch: a
    /// move renumbers the whole destination column in one transaction, so
    /// a per-issue delta would have to carry the column anyway. Clients
    /// without board UI ignore this frame.
    ProjectChanged {
        project_id: String,
        scope: ProjectChangeScope,
        /// The issue the change is about, when it is about one. A detail
        /// page ignores anything for another number.
        ///
        /// `u32` for the same reason as `seq` on [`Frame::DeckCardData`]: keeps
        /// `bigint` out of the generated TS contract.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-export", ts(optional))]
        issue_number: Option<u32>,
    },
    /// Liveness probe (either direction). The receiver MUST reply with
    /// [`Frame::Pong`].
    ///
    /// Half-open WS detection: a TCP connection can stay "open" client-
    /// side after the peer goes silent (NAT idle, laptop sleep, mobile
    /// roaming) — the browser fires no `onclose`, so the chat tab keeps
    /// looking healthy while outbound sends pile into kernel buffers and
    /// silently disappear. The web chat client paces a `Ping` every
    /// ~20 s and force-closes if it hasn't seen any frame for ~45 s,
    /// which then trips the normal reconnect ladder. WS protocol-level
    /// `Ping`/`Pong` would do the same on the server side but browsers
    /// hide control-frame reception from JS, so the client-side
    /// watchdog needs an app-level signal it can actually observe.
    Ping,
    /// Reply to [`Frame::Ping`]. Carries no payload — receipt itself is
    /// the liveness signal.
    Pong,
}

impl Frame {
    /// Session id a client can use to route this frame into a per-session bucket.
    /// Returns `None` for connection-global frames. `Messages` returns the first
    /// message's session id; empty batches route nowhere.
    pub fn routing_session_id(&self) -> Option<&SessionId> {
        match self {
            Frame::Subscribe { session_id }
            | Frame::Unsubscribe { session_id }
            | Frame::SubscribeState { session_id, .. }
            | Frame::AnswerDelta { session_id, .. }
            | Frame::Reasoning { session_id, .. }
            | Frame::ToolStarted { session_id, .. }
            | Frame::ToolCompleted { session_id, .. }
            | Frame::Status { session_id, .. }
            | Frame::Notice { session_id, .. }
            | Frame::TaskList { session_id, .. }
            | Frame::TurnState { session_id, .. }
            | Frame::ApprovalRequested { session_id, .. }
            | Frame::QuestionAsked { session_id, .. }
            | Frame::HistoryAppend { session_id, .. }
            | Frame::HistorySnapshot { session_id, .. }
            | Frame::SessionUpdated { session_id, .. }
            | Frame::SessionActivity { session_id, .. } => Some(session_id),
            Frame::Gap { session_id } => session_id.as_ref(),
            Frame::Message(message) => Some(&message.session_id),
            Frame::Messages { messages } => messages.first().map(|message| &message.session_id),
            Frame::Register { .. }
            | Frame::RegisterAck { .. }
            | Frame::AskResolved { .. }
            | Frame::ResolveApproval { .. }
            | Frame::AnswerQuestion { .. }
            | Frame::StartBot { .. }
            | Frame::StopBot { .. }
            | Frame::BotStatus { .. }
            | Frame::SlashManifest { .. }
            | Frame::FoldersChanged { .. }
            | Frame::DeckCardData { .. }
            | Frame::DeckChanged
            | Frame::ProjectChanged { .. }
            | Frame::Ping
            | Frame::Pong => None,
        }
    }
}

/// Sparse mutation surface carried on [`Frame::SessionUpdated`].
/// Every field is independently optional; producers populate only what
/// changed. Receivers merge present fields onto their local view —
/// absent does *not* mean "set to null", it means "no change".
///
/// New session-metadata fields slot in by adding another optional
/// here; the existing producers don't have to learn about them, and
/// older clients ignore unknown keys (msgpack-named decode tolerates
/// unknown fields).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-export",
    ts(export, export_to = "../../../sidecars/sdk/channel-ts/src/generated/")
)]
pub struct SessionPatch {
    /// Populated on Create / Unhide so a sibling tab that doesn't have
    /// the session in its local list can still construct a sidebar
    /// row without a list refetch. Stable for the lifetime of the
    /// session; bumps on touch are carried via `last_active` instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional, type = "string"))]
    pub created_at: Option<DateTime<Utc>>,
    /// Authoritative `last_active` snapshot at patch-emit time. Only
    /// carried on Create / Unhide so a sibling tab that doesn't have
    /// the row yet (or hid it earlier) can render a correct age
    /// string immediately. Per-turn liveness updates ride
    /// [`Frame::SessionActivity`] instead, which the client projects
    /// onto its local `last_active`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional, type = "string"))]
    pub last_active: Option<DateTime<Utc>>,
    /// Flipped by `DELETE /v1/chat/sessions/:id` (true) and `unhide`
    /// (false). `true` means remove from sidebar; `false` paired with
    /// `created_at` + `last_active` lets a client re-add a previously-
    /// hidden session it might never have seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub hidden: Option<bool>,
    /// Flipped by `PUT /v1/chat/sessions/:id/pin`. `true` moves the row
    /// into the sidebar's pinned block, `false` moves it back into the
    /// regular list. Carried on Create / Unhide too so a sibling tab
    /// re-adding the row renders it in the right block immediately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub pinned: Option<bool>,
    /// Flipped by `PUT /v1/chat/sessions/:id/archive`. `true` moves the
    /// row into the client's archived group, `false` restores it to the
    /// main list. Carried on Create / Unhide too so a sibling client
    /// re-adding the row places it correctly immediately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub archived: Option<bool>,
    /// Set by `PUT /v1/chat/sessions/:id/folder` (and on folder delete,
    /// which clears every direct member to `Uncategorized`). Present means
    /// "the assignment changed to this value"; absent means "no change".
    /// `Set { id }` files the session under `id`; `Uncategorized` clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub folder_id: Option<FolderChange>,
    /// Conversation title; absent means no change. Written either by the
    /// first-turn title pass or by a user rename
    /// (`PUT /v1/chat/sessions/:id/title`). There is no cleared form — a title
    /// can only be replaced, never taken away.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional, type = "string"))]
    pub title: Option<String>,
    /// `true` while at least one ask of any kind — a tool approval or a
    /// question — is pending in this session; `false` the moment its LAST
    /// one is answered or abandoned. Absent means no change.
    ///
    /// This rides a patch rather than [`Frame::ApprovalRequested`] because the
    /// prompt frame is dispatched only to connections **subscribed to that
    /// session**, and the client that most needs to know is the one parked on
    /// its conversation list, subscribed to nothing. Patches broadcast to
    /// every connection on the channel, so the mark reaches a session the
    /// device has never opened.
    ///
    /// Carries nothing about *what* is asked — a list row must not leak a
    /// command line. Opening the conversation is what shows the prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub awaiting_human: Option<bool>,
}

/// Serialize a frame with named fields (MessagePack map representation).
pub fn encode(frame: &Frame) -> Result<Vec<u8>, WireError> {
    rmp_serde::to_vec_named(frame).map_err(WireError::from)
}

/// Deserialize a frame.
pub fn decode(bytes: &[u8]) -> Result<Frame, WireError> {
    rmp_serde::from_slice(bytes).map_err(WireError::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_register() -> Frame {
        Frame::Register {
            token: "deadbeef".into(),
            channel_type: ChannelType::from("slack"),
        }
    }

    fn sample_message(session_id: &str) -> Message {
        Message {
            content: "hi".into(),
            session_id: session_id.into(),
            user_id: "u1".into(),
            channel_type: ChannelType::from("http"),
            bot_id: String::new(),
            attachments: Vec::new(),
            platform_msg_id: String::new(),
            role: MessageRole::User,
            ordinal: None,
        }
    }

    #[test]
    fn routing_session_id_reads_direct_session_fields() {
        let subscribe = Frame::Subscribe {
            session_id: "sess-x".into(),
        };
        assert_eq!(
            subscribe.routing_session_id().map(|id| id.as_str()),
            Some("sess-x")
        );

        let activity = Frame::SessionActivity {
            session_id: "sess-y".into(),
            source: ActivityKind::Assistant,
            at: chrono::Utc::now(),
        };
        assert_eq!(
            activity.routing_session_id().map(|id| id.as_str()),
            Some("sess-y")
        );
    }

    #[test]
    fn routing_session_id_reads_message_payloads() {
        let message = Frame::Message(sample_message("sess-message"));
        assert_eq!(
            message.routing_session_id().map(|id| id.as_str()),
            Some("sess-message")
        );

        let batch = Frame::Messages {
            messages: vec![sample_message("sess-first"), sample_message("sess-second")],
        };
        assert_eq!(
            batch.routing_session_id().map(|id| id.as_str()),
            Some("sess-first")
        );

        let empty_batch = Frame::Messages {
            messages: Vec::new(),
        };
        assert!(empty_batch.routing_session_id().is_none());
    }

    #[test]
    fn routing_session_id_ignores_connection_global_frames() {
        assert!(Frame::Ping.routing_session_id().is_none());
        assert!(
            Frame::Gap { session_id: None }
                .routing_session_id()
                .is_none()
        );
        assert_eq!(
            Frame::Gap {
                session_id: Some("sess-g".into())
            }
            .routing_session_id()
            .map(|id| id.as_str()),
            Some("sess-g")
        );
    }

    #[test]
    fn round_trip_register() {
        let frame = sample_register();
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_subscribe() {
        let frame = Frame::Subscribe {
            session_id: "sess-x".into(),
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_unsubscribe() {
        let frame = Frame::Unsubscribe {
            session_id: "sess-x".into(),
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_gap_session_scoped_and_global() {
        let scoped = Frame::Gap {
            session_id: Some("sess-x".into()),
        };
        assert_eq!(scoped, decode(&encode(&scoped).unwrap()).unwrap());

        let global = Frame::Gap { session_id: None };
        assert_eq!(global, decode(&encode(&global).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_project_changed() {
        let frame = Frame::ProjectChanged {
            project_id: "proj-1".into(),
            scope: ProjectChangeScope::Timeline,
            issue_number: Some(7),
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn a_scope_this_build_has_never_heard_of_still_decodes() {
        #[derive(Serialize)]
        struct FutureFrame {
            kind: &'static str,
            project_id: &'static str,
            scope: &'static str,
            issue_number: u32,
        }
        let bytes = rmp_serde::to_vec_named(&FutureFrame {
            kind: "project_changed",
            project_id: "proj-1",
            scope: "swimlane",
            issue_number: 7,
        })
        .unwrap();

        let frame = decode(&bytes).expect("an unknown scope must not fail the frame");
        let Frame::ProjectChanged {
            project_id,
            scope,
            issue_number,
        } = frame
        else {
            panic!("expected a project_changed frame, got {frame:?}");
        };
        assert_eq!(project_id, "proj-1");
        assert_eq!(scope, ProjectChangeScope::Unknown);
        assert_eq!(issue_number, Some(7));
    }

    #[test]
    fn round_trip_subscribe_state_mid_turn() {
        use std::path::PathBuf;
        let frame = Frame::SubscribeState {
            session_id: "sess-x".into(),
            as_of_ordinal: Some(41),
            turn: TurnSnapshot {
                active: true,
                started_at: Some(chrono::Utc::now()),
            },
            work_steps: vec![
                WireWorkStep::reasoning("weighing it".into()),
                WireWorkStep::tool(Some("c1".into()), Some("edit".into()), None),
            ],
            pending_approvals: vec![ApprovalCard {
                ask_id: "c1".parse().unwrap(),
                tool_call_id: Some("t-use-1".into()),
                user_id: "u1".into(),
                tool: "fs.read".into(),
                accesses: vec![ResourceAccess::ReadFile {
                    path: PathBuf::from("/tmp/x"),
                }],
                params_preview: "{}".into(),
                description: None,
            }],
            pending_questions: vec![QuestionCard {
                queue_index: 1,
                ask_id: "q1".parse().unwrap(),
                tool_call_id: "t-use-2".into(),
                user_id: String::new(),
                questions: vec![Question {
                    header: "Auth".into(),
                    question: "Which auth?".into(),
                    options: vec![
                        QuestionOption {
                            label: "JWT".into(),
                            description: "stateless".into(),
                        },
                        QuestionOption {
                            label: "Session".into(),
                            description: "server".into(),
                        },
                    ],
                    multi_select: false,
                }],
            }],
            tasks: vec![TaskView {
                id: "t1".into(),
                subject: "do it".into(),
                status: "pending".into(),
                depends_on: Vec::new(),
            }],
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_subscribe_state_idle_empty() {
        // The idle shape: no turn, nothing pending, no rows yet. Empty
        // vecs are skipped on the wire and must decode back to empty.
        let frame = Frame::SubscribeState {
            session_id: "sess-x".into(),
            as_of_ordinal: None,
            turn: TurnSnapshot {
                active: false,
                started_at: None,
            },
            work_steps: Vec::new(),
            pending_approvals: Vec::new(),
            pending_questions: Vec::new(),
            tasks: Vec::new(),
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_message_with_role() {
        let frame = Frame::Message(Message {
            content: "hi".into(),
            session_id: "s1".into(),
            user_id: "u1".into(),
            channel_type: ChannelType::from("http"),
            bot_id: String::new(),
            attachments: Vec::new(),
            platform_msg_id: String::new(),
            role: MessageRole::User,
            ordinal: None,
        });
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_message_with_ordinal_cursor() {
        let frame = Frame::Message(Message {
            content: "hi".into(),
            session_id: "s1".into(),
            user_id: "u1".into(),
            channel_type: ChannelType::from("http"),
            bot_id: String::new(),
            attachments: Vec::new(),
            platform_msg_id: String::new(),
            role: MessageRole::Assistant,
            ordinal: Some(7),
        });
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn message_role_defaults_to_assistant_when_field_missing() {
        // A producer that omits `role` (e.g. tests written against an
        // earlier draft) decodes as Assistant.
        let frame = Frame::Message(Message {
            content: "hi".into(),
            session_id: "s1".into(),
            user_id: "u1".into(),
            channel_type: ChannelType::from("slack"),
            bot_id: String::new(),
            attachments: Vec::new(),
            platform_msg_id: String::new(),
            role: MessageRole::Assistant,
            ordinal: None,
        });
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_slash_manifest() {
        let frame = Frame::SlashManifest {
            commands: vec![
                SlashCommandSpec {
                    command: "new".into(),
                    description: "Start a fresh session".into(),
                },
                SlashCommandSpec {
                    command: "help".into(),
                    description: "Show help".into(),
                },
            ],
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_ack_rejected() {
        let frame = Frame::RegisterAck {
            ok: false,
            reason: Some("bad token".into()),
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_delta() {
        let frame = Frame::AnswerDelta {
            session_id: "s1".into(),
            user_id: "u1".into(),
            text: "hel".into(),
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_notice() {
        let frame = Frame::Notice {
            session_id: "s1".into(),
            user_id: "u1".into(),
            level: "warn".into(),
            text: "heads up".into(),
            transient: false,
            mid_turn: Some(false),
            durable_id: None,
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_transient_notice() {
        let frame = Frame::Notice {
            session_id: "s1".into(),
            user_id: "u1".into(),
            level: "info".into(),
            text: "still working on it".into(),
            transient: true,
            mid_turn: Some(false),
            durable_id: None,
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_mid_turn_notice() {
        let frame = Frame::Notice {
            session_id: "s1".into(),
            user_id: "u1".into(),
            level: "warn".into(),
            text: "sandbox downgraded".into(),
            transient: false,
            mid_turn: Some(true),
            durable_id: None,
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn legacy_notice_keeps_mid_turn_absent_across_a_re_encode_hop() {
        // An old gateway's notice carries no `mid_turn`. The iOS FFI decodes
        // into this struct and re-encodes for its webview — if `None` were
        // manufactured into a serialized `false`, the client-side legacy
        // fold fallback (keyed on the field's ABSENCE) could never fire.
        let frame = Frame::Notice {
            session_id: "s1".into(),
            user_id: "u1".into(),
            level: "warn".into(),
            text: "degraded".into(),
            transient: false,
            mid_turn: None,
            durable_id: None,
        };
        let bytes = encode(&frame).unwrap();
        assert!(
            !bytes.windows(b"mid_turn".len()).any(|w| w == b"mid_turn"),
            "None must stay absent on the wire"
        );
        assert_eq!(frame, decode(&bytes).unwrap());
    }

    #[test]
    fn round_trip_durable_notice() {
        let frame = Frame::Notice {
            session_id: "s1".into(),
            user_id: "u1".into(),
            level: "info".into(),
            text: "Context compacted.".into(),
            transient: false,
            mid_turn: Some(false),
            durable_id: Some("n7".into()),
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_approval_requested() {
        use std::path::PathBuf;
        let frame = Frame::ApprovalRequested {
            ask_id: "c1".parse().unwrap(),
            tool_call_id: Some("t-use-1".into()),
            session_id: "s1".into(),
            user_id: "u1".into(),
            tool: "fs.read".into(),
            accesses: vec![ResourceAccess::ReadFile {
                path: PathBuf::from("/tmp/x"),
            }],
            params_preview: "{}".into(),
            description: Some("read x".into()),
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_ask_resolved() {
        for outcome in [
            AskOutcomeKind::Answered,
            AskOutcomeKind::Declined,
            AskOutcomeKind::Cancelled,
            AskOutcomeKind::Abandoned,
        ] {
            let frame = Frame::AskResolved {
                ask_id: "c1".parse().unwrap(),
                outcome,
                decision: None,
            };
            assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
            assert!(frame.routing_session_id().is_none());
        }
        let decided = Frame::AskResolved {
            ask_id: "c1".parse().unwrap(),
            outcome: AskOutcomeKind::Answered,
            decision: Some(ApprovalDecision::ApproveAlways),
        };
        assert_eq!(decided, decode(&encode(&decided).unwrap()).unwrap());
    }

    #[test]
    fn awaiting_human_is_the_patch_wire_key() {
        let patch = SessionPatch {
            awaiting_human: Some(true),
            ..Default::default()
        };
        let json = serde_json::to_value(&patch).unwrap();
        assert_eq!(json, serde_json::json!({ "awaiting_human": true }));
    }

    #[test]
    fn ask_close_keeps_only_the_decision() {
        assert_eq!(
            ask_close(&AskResolution::Approval(ApprovalDecision::Deny)),
            (AskOutcomeKind::Answered, Some(ApprovalDecision::Deny))
        );
        assert_eq!(
            ask_close(&AskResolution::Answered(Vec::new())),
            (AskOutcomeKind::Answered, None)
        );
        assert_eq!(
            ask_close(&AskResolution::Declined),
            (AskOutcomeKind::Declined, None)
        );
        assert_eq!(
            ask_close(&AskResolution::PolicyDenied),
            (AskOutcomeKind::Declined, None)
        );
        assert_eq!(
            ask_close(&AskResolution::Abandoned),
            (AskOutcomeKind::Abandoned, None)
        );
        assert_eq!(
            ask_close(&AskResolution::TimedOut),
            (AskOutcomeKind::Abandoned, None)
        );
    }

    #[test]
    fn round_trip_resolve_approval() {
        let frame = Frame::ResolveApproval {
            ask_id: "c1".parse().unwrap(),
            decision: ApprovalDecision::Deny,
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_question_asked_and_answer_question() {
        let asked = Frame::QuestionAsked {
            ask_id: "q1".parse().unwrap(),
            tool_call_id: "t-use-q1".into(),
            session_id: "s1".into(),
            user_id: String::new(),
            questions: vec![Question {
                header: "DB".into(),
                question: "Which database?".into(),
                options: vec![
                    QuestionOption {
                        label: "Postgres".into(),
                        description: "relational".into(),
                    },
                    QuestionOption {
                        label: "SQLite".into(),
                        description: "embedded".into(),
                    },
                ],
                multi_select: true,
            }],
        };
        assert_eq!(asked, decode(&encode(&asked).unwrap()).unwrap());
        assert_eq!(
            asked.routing_session_id().map(SessionId::as_str),
            Some("s1")
        );

        let answered = Frame::AnswerQuestion {
            ask_id: "q1".parse().unwrap(),
            reply: QuestionReply::Answered {
                answers: vec![QuestionAnswer {
                    header: "DB".into(),
                    selected: vec!["Postgres".into()],
                    other: Some("plus cache".into()),
                }],
            },
        };
        assert_eq!(answered, decode(&encode(&answered).unwrap()).unwrap());
        assert!(answered.routing_session_id().is_none());

        let cancelled = Frame::AnswerQuestion {
            ask_id: "q1".parse().unwrap(),
            reply: QuestionReply::Cancelled,
        };
        assert_eq!(cancelled, decode(&encode(&cancelled).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_tool_completed_and_work_step_with_ask_summary() {
        let summary = AskStepSummary {
            cancelled: false,
            declined: false,
            questions: vec![AskStepQuestion {
                header: "Auth".into(),
                question: "Which auth?".into(),
                options: vec![
                    QuestionOption {
                        label: "JWT".into(),
                        description: "stateless".into(),
                    },
                    QuestionOption {
                        label: "Session".into(),
                        description: "cookie".into(),
                    },
                ],
                multi_select: false,
                selected: vec!["JWT".into()],
                other: None,
                skipped: false,
            }],
        };
        let completed = Frame::ToolCompleted {
            result_ordinal: Some(8),
            session_id: "s1".into(),
            user_id: String::new(),
            call_id: "tc1".into(),
            status: "ok".into(),
            summary: "Asked 1 question · Auth: JWT".into(),
            approval: None,
            ask: Some(summary.clone()),
        };
        assert_eq!(completed, decode(&encode(&completed).unwrap()).unwrap());

        let mut step = WireWorkStep::tool(
            Some("tc1".into()),
            Some("AskUser".into()),
            Some("Auth".into()),
        );
        step.status = Some("ok".into());
        step.summary = Some("Asked 1 question · Auth: JWT".into());
        step.ask = Some(summary);
        let bundle = Frame::SubscribeState {
            session_id: "s1".into(),
            as_of_ordinal: Some(1),
            turn: TurnSnapshot {
                active: true,
                started_at: None,
            },
            work_steps: vec![step],
            pending_approvals: Vec::new(),
            pending_questions: Vec::new(),
            tasks: Vec::new(),
        };
        assert_eq!(bundle, decode(&encode(&bundle).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_history_append() {
        let frame = Frame::HistoryAppend {
            session_id: "sess-1".into(),
            entry: "echo hello".into(),
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_history_snapshot() {
        let frame = Frame::HistorySnapshot {
            session_id: "sess-1".into(),
            entries: vec!["one".into(), "two".into(), "three".into()],
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_start_bot() {
        let frame = Frame::StartBot {
            bot_id: "prod-bot".into(),
            token: "123:ABC".into(),
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_stop_bot() {
        let frame = Frame::StopBot {
            bot_id: "prod-bot".into(),
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_bot_status_ok_without_message() {
        let frame = Frame::BotStatus {
            bot_id: "prod-bot".into(),
            ok: true,
            message: None,
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_bot_status_error_with_message() {
        let frame = Frame::BotStatus {
            bot_id: "prod-bot".into(),
            ok: false,
            message: Some("401 Unauthorized".into()),
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_ping() {
        let frame = Frame::Ping;
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_pong() {
        let frame = Frame::Pong;
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_session_updated_full_patch() {
        let now = chrono::Utc::now();
        let frame = Frame::SessionUpdated {
            session_id: "sess-abc".into(),
            patch: SessionPatch {
                created_at: Some(now),
                last_active: Some(now),
                hidden: Some(false),
                pinned: Some(false),
                archived: Some(true),
                folder_id: Some(FolderChange::Set { id: "f1".into() }),
                title: Some("Reset password flow".into()),
                awaiting_human: Some(true),
            },
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_session_updated_sparse_patch() {
        // A `last_active`-only patch — the per-turn broadcaster shape.
        // Absent fields stay absent on decode (None), so older clients
        // that don't know about future fields still see a clean merge.
        let now = chrono::Utc::now();
        let frame = Frame::SessionUpdated {
            session_id: "sess-abc".into(),
            patch: SessionPatch {
                created_at: None,
                last_active: Some(now),
                hidden: None,
                pinned: None,
                archived: None,
                folder_id: None,
                title: None,
                awaiting_human: None,
            },
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_session_updated_awaiting_human_only() {
        // The pending-ask shape: a lone bool, both edges. The clear is the
        // only list-level signal an abandoned ask emits, so `Some(false)` must
        // survive the round trip distinctly from absent (no change).
        for pending in [true, false] {
            let frame = Frame::SessionUpdated {
                session_id: "sess-abc".into(),
                patch: SessionPatch {
                    awaiting_human: Some(pending),
                    ..Default::default()
                },
            };
            let decoded = decode(&encode(&frame).unwrap()).unwrap();
            assert_eq!(frame, decoded);
            let Frame::SessionUpdated { patch, .. } = decoded else {
                panic!("expected SessionUpdated");
            };
            assert_eq!(patch.awaiting_human, Some(pending));
            assert_eq!(patch.title, None, "a lone flag carries nothing else");
        }
    }

    #[test]
    fn round_trip_session_updated_folder_change() {
        // Both arms of the three-state folder field survive the msgpack
        // round-trip, distinct from "absent" (no change).
        let to_folder = Frame::SessionUpdated {
            session_id: "sess-abc".into(),
            patch: SessionPatch {
                folder_id: Some(FolderChange::Set { id: "work".into() }),
                ..SessionPatch::default()
            },
        };
        assert_eq!(to_folder, decode(&encode(&to_folder).unwrap()).unwrap());

        let uncategorized = Frame::SessionUpdated {
            session_id: "sess-abc".into(),
            patch: SessionPatch {
                folder_id: Some(FolderChange::Uncategorized),
                ..SessionPatch::default()
            },
        };
        assert_eq!(
            uncategorized,
            decode(&encode(&uncategorized).unwrap()).unwrap()
        );

        // Absent folder_id decodes back to None (no change).
        let no_change = Frame::SessionUpdated {
            session_id: "sess-abc".into(),
            patch: SessionPatch {
                pinned: Some(true),
                ..SessionPatch::default()
            },
        };
        let decoded = decode(&encode(&no_change).unwrap()).unwrap();
        assert_eq!(no_change, decoded);
        if let Frame::SessionUpdated { patch, .. } = decoded {
            assert!(patch.folder_id.is_none());
        }
    }

    #[test]
    fn round_trip_folders_changed() {
        let now = chrono::Utc::now();
        let frame = Frame::FoldersChanged {
            folders: vec![
                FolderView {
                    id: "p".into(),
                    parent_id: None,
                    name: "Parent".into(),
                    position: 0,
                    created_at: now,
                },
                FolderView {
                    id: "c".into(),
                    parent_id: Some("p".into()),
                    name: "Child".into(),
                    position: 0,
                    created_at: now,
                },
            ],
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_session_updated_hidden_only() {
        let frame = Frame::SessionUpdated {
            session_id: "sess-abc".into(),
            patch: SessionPatch {
                hidden: Some(true),
                ..SessionPatch::default()
            },
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_session_activity_user() {
        let now = chrono::Utc::now();
        let frame = Frame::SessionActivity {
            session_id: "sess-abc".into(),
            source: ActivityKind::User,
            at: now,
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }

    #[test]
    fn round_trip_session_activity_assistant() {
        let now = chrono::Utc::now();
        let frame = Frame::SessionActivity {
            session_id: "sess-abc".into(),
            source: ActivityKind::Assistant,
            at: now,
        };
        assert_eq!(frame, decode(&encode(&frame).unwrap()).unwrap());
    }
}
