use baybo_model::human_ask::{AskId, AskStepSummary, Question};
use baybo_model::{ChannelType, ResourceAccess, SessionId, User};
use baybo_model::{ContentBlock, MessageMetadata};
use baybo_tools::ApprovalDecision;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use wire::AskOutcomeKind;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub id: String,
    pub session_id: SessionId,
    pub channel: ChannelType,
    pub sender: User,
    pub content: Vec<ContentBlock>,
    pub timestamp: DateTime<Utc>,
    pub reply_to: Option<String>,
    pub metadata: MessageMetadata,
}

/// Incoming message from a channel adapter, before security processing.
#[derive(Debug, Clone)]
pub struct IncomingMessage {
    pub message: Message,
    /// Client-supplied idempotency key carried over from
    /// [`crate::wire::Message::platform_msg_id`]. Echoed back unchanged
    /// in the [`SessionEvent::UserEcho`] fan-out so the sender's tab
    /// can reconcile its optimistic placeholder against the
    /// authoritative server-emitted row instead of double-rendering.
    /// Empty when the inbound carrier didn't set one (older web
    /// bundles, TUI, fixtures).
    pub platform_msg_id: String,
    /// The dedup key's third leg, carried so the router can UN-record
    /// `(channel, bot_id, platform_msg_id)` when its gates reject the
    /// message (nothing persisted => the key must not stay burned, or
    /// every same-id retry is black-holed). Empty on subscribed
    /// channels (web/iOS/TUI have no bot); a multiplexed sidecar's
    /// upstream bot identity otherwise.
    pub bot_id: String,
}

/// What a channel transport hands the router over the inbound intake
/// channel. Most traffic is a [`Self::One`] single message; [`Self::Batch`]
/// carries several messages for one session that the router must deliver to
/// the actor as a single mailbox item so they run as one coalesced turn (the
/// web "send every queued message at once" path). Keeping both on one ordered
/// channel preserves the order between a batch and any later single send.
#[derive(Debug, Clone)]
pub enum RouterInbound {
    // Boxed so the common single-message variant doesn't bloat the enum to the
    // size of an `IncomingMessage` (matches `AgentMessage::UserInput`).
    One(Box<IncomingMessage>),
    Batch(Vec<IncomingMessage>),
}

/// Outgoing message to be sent back through a channel adapter.
#[derive(Debug, Clone)]
pub struct OutgoingMessage {
    pub session_id: SessionId,
    /// Baybo user id this response is addressed to — the same value the
    /// inbound `Message.sender.id` carried. Channel adapters that route
    /// replies by user (e.g. the Telegram sidecar keying `user_id` to
    /// `chat_id`) consume this instead of reverse-mapping from
    /// `session_id`. Empty string when the message isn't user-addressed
    /// (e.g. cron ticks emitted outside a live conversation).
    pub user_id: String,
    pub channel: ChannelType,
    pub content: Vec<ContentBlock>,
    pub reply_to: Option<String>,
    pub metadata: MessageMetadata,
    /// Persisted `session_messages.ordinal` of this assistant row.
    /// `Some` when the agent loop captured it from the storage append
    /// before dispatching; gateway adapters stamp it onto
    /// `Frame::Message.ordinal` so reconnecting web/TUI clients
    /// advance their catch-up cursor past this row. `None` only when
    /// persistence failed (logged) or the producer doesn't go through
    /// the persisted-message path (cron stubs, test fixtures).
    pub ordinal: Option<i64>,
}

/// Something the agent emits about an in-flight turn, addressed to one
/// session. The addressing triple (`session_id` / `user_id` / `channel`)
/// is hoisted into this envelope so every [`AgentEvent`] variant shares
/// it without repetition; `event` carries what actually happened.
///
/// Narrow on purpose: producers in the agent crate construct these.
/// Channel-side fan-out events (user echo, approval prompts) live on
/// [`SessionEvent`] instead, so the agent can't accidentally synthesise
/// a frame that's supposed to come from the channel.
#[derive(Debug, Clone)]
pub struct AgentOutput {
    /// Session this emission belongs to. Channel fan-out keys on this
    /// for selective-kind channels; broadcast channels still expose it
    /// for logging.
    pub session_id: SessionId,
    /// Baybo user id this emission is addressed to. See
    /// [`OutgoingMessage::user_id`] for the per-channel routing
    /// rationale. Empty string when not user-addressed (cron / system).
    pub user_id: String,
    pub channel: ChannelType,
    pub event: AgentEvent,
}

/// What the agent emitted, minus the addressing carried by the
/// enclosing [`AgentOutput`].
#[derive(Debug, Clone)]
pub enum AgentEvent {
    /// Incremental answer-prose chunk for the in-flight response — the
    /// reply text, distinct from the `Reasoning` thinking trace.
    AnswerDelta(String),
    /// Incremental model reasoning ("thinking") chunk. Rendered
    /// dim/collapsible by channels that support it; never persisted as
    /// answer content. Goes through the same sanitize/reveal boundary as
    /// `AnswerDelta`.
    Reasoning(String),
    /// A tool call has started. `label` is the human preview
    /// (`Tool::progress_label`), falling back to the tool name client-side;
    /// `call_id` pairs this with the matching [`AgentEvent::ToolCompleted`].
    ToolStarted {
        message_ordinal: Option<i64>,
        tool_input: Option<baybo_model::ToolInput>,
        call_id: String,
        tool: String,
        label: Option<String>,
    },
    /// A tool call finished. `summary` is a short, presentation-only
    /// rendering of the result ("Read 200 lines", "exit 0", "Error: …").
    /// `approval` is the decision the call's approval prompt returned
    /// (`None` when it never prompted) so clients can label the step —
    /// the same value persisted in `ToolResultMeta::approval`.
    ToolCompleted {
        result_ordinal: i64,
        call_id: String,
        status: ToolStatus,
        summary: String,
        approval: Option<ApprovalDecision>,
        ask: Option<AskStepSummary>,
    },
    /// Coarse turn-phase transition for a transient status line (today:
    /// context compaction start/end). Channels show a spinner/banner and
    /// clear it on the matching end; surfaces without one drop it.
    Status(StatusPhase),
    /// Final, canonical assistant response for the turn.
    Message(OutgoingMessage),
    /// Out-of-band notice addressed to the user.
    ///
    /// Distinct from `Message` because the user did not prompt for it —
    /// it's emitted by the agent when an operational condition warrants
    /// surfacing (e.g. a skill the user invoked has been rated
    /// `Suspicious`, so it still runs but the user should know).
    /// Channels decide how to render; the TUI inlines it into scrollback
    /// styled by `level`, transports without a banner surface may drop it.
    Notice {
        level: NoticeLevel,
        text: String,
        /// `true` only for a tool-authored aside emitted WHILE the turn keeps
        /// running (`SessionNotifier` — sandbox downgrades, skill warnings):
        /// work-block clients may fold it into the open turn card. `false`
        /// for everything terminal or durable — the turn-failed / crash /
        /// blank-reply notices, `/stop` acks, `/compact` confirmations —
        /// which must stay a visible standalone row: the client cannot
        /// reliably tell the two apart from text or timing (a terminal
        /// notice races ahead of `turn_state{inactive}`), so the emitter
        /// declares it.
        mid_turn: bool,
        /// The persisted control event's stable transcript row id
        /// (`control_event_row_id`, `n<seq>`) when this notice was ALSO
        /// recorded durably before being emitted (the blank-reply fallback,
        /// the `/compact` confirmation). Clients key their live-minted notice
        /// row by it so the row the next sync redelivers dedups instead of
        /// rendering the same text twice. `None` for live-only notices and
        /// for ones persisted only after the emit (the `/stop` acks).
        durable_id: Option<String>,
    },
    /// Out-of-band, *transient* progress narration for the in-flight turn
    /// — the progress observer's one-line "what's happening now". Unlike
    /// [`AgentEvent::Notice`] it is **not** terminal: the turn keeps
    /// running after it. Channels that render a per-turn work block (the
    /// web dashboard) must fold this into that block and keep it open
    /// rather than collapsing the turn; simpler surfaces render it like an
    /// `Info` notice. This is the user-facing twin of [`AgentEvent::Status`]
    /// (compaction) but carries free text instead of a coarse phase.
    Progress(String),
    /// The session's planning checklist (`Task*`) after it
    /// changed, or at turn start. An idempotent snapshot — channels that
    /// render a live checklist (the web dashboard) replace their stored list
    /// for the session; surfaces without one drop it.
    TaskList(Vec<baybo_model::Task>),
    /// Whether a turn (an agent-loop run producing this session's reply)
    /// is in flight. An idempotent snapshot, not an edge. Every emission
    /// is derived from one truth — a non-terminal turn-kind turn in the turn
    /// store: the turn-state projector recomputes and broadcasts on each
    /// turn lifecycle transition (the `Pending → InProgress` start edge and
    /// the terminal edges — covering success, error, cancel and crash),
    /// and the gateway derives one snapshot on every WS Subscribe, so a
    /// late-joining client (new tab, reconnect) learns about a turn whose
    /// progress frames it never received. The actor itself never emits
    /// this. Channels that render a per-turn work block (the web
    /// dashboard) drive its open/closed state from this; surfaces that
    /// infer turn activity locally (TUI) drop it.
    TurnState {
        active: bool,
        /// `Some` iff `active` — when the in-flight turn started, so a
        /// late joiner's elapsed timer shows true turn age rather than
        /// restarting at zero.
        started_at: Option<DateTime<Utc>>,
    },
}

/// Outcome of a finished tool call, carried by
/// [`AgentEvent::ToolCompleted`]. Presentation-only — flattened to a
/// lower-case string on the wire (`Frame::ToolCompleted`), mirroring how
/// [`NoticeLevel`] becomes `Notice.level`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    /// Tool returned normally.
    Ok,
    /// Tool errored (`ToolOutput::Error`, or the executor itself failed).
    Error,
    /// The user denied the call at the approval gate.
    Denied,
}

/// Coarse turn-phase signal carried by [`AgentEvent::Status`]. Today only
/// context compaction reports start/end; future phases (Thinking,
/// Responding, …) can extend this. Presentation-only — flattened to a
/// lower-case string on the wire (`Frame::Status.phase`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusPhase {
    /// Context compaction (summarisation) has started — the turn paused
    /// to shrink the transcript before the next LLM call.
    Compacting,
    /// Context compaction finished; the turn resumes.
    Compacted,
}

impl From<OutgoingMessage> for AgentOutput {
    /// Wrap a final response into an output addressed to its own
    /// session — the envelope's addressing triple mirrors the message's.
    fn from(m: OutgoingMessage) -> Self {
        Self {
            session_id: m.session_id.clone(),
            user_id: m.user_id.clone(),
            channel: m.channel.clone(),
            event: AgentEvent::Message(m),
        }
    }
}

/// Everything fanned out to the connections subscribed to a
/// `session_id`. Wraps the agent's own [`AgentOutput`] alongside the
/// events the channel itself produces (inbound echo, approval-gate
/// prompts). The gateway's per-connection translator converts each
/// variant into the matching [`crate::wire::Frame`] before serialisation.
///
/// Splitting this from [`AgentOutput`] makes the producer/consumer
/// roles explicit: the agent router only ever hands us
/// `SessionEvent::Agent(_)` (statically); the channel hands us the
/// rest. Adding a new channel-side event no longer means widening the
/// agent's output surface.
#[derive(Debug, Clone)]
pub enum SessionEvent {
    /// Wraps an agent emission. Constructed via `From<AgentOutput>`.
    Agent(AgentOutput),
    /// Echo of an inbound user message back to every subscriber of the
    /// message's `session_id`. Lets multi-tab views render the user's
    /// own input through the same render path as agent output, so
    /// tab1 and tab2 of the same session converge on identical
    /// transcripts. The sender's tab receives it too; clients render
    /// straight from the echo rather than maintaining optimistic
    /// state.
    UserEcho(IncomingMessage),
    /// A tool call is blocked waiting for a human decision. Emitted by
    /// the channel's ask-queue watcher when the ask enters the queue, so every
    /// subscriber to the call's `session_id` can show the approval UI
    /// concurrently; the first `ResolveApproval` wins, and the channel
    /// publishes [`SessionEvent::AskResolved`] to dismiss the prompt
    /// elsewhere.
    ApprovalRequested {
        ask_id: AskId,
        /// `call_id` of the TOOL call the prompt blocks (the id
        /// `ToolStarted`/`ToolCompleted` carry) — see
        /// [`baybo_model::approval::ApprovalRequest::tool_call_id`].
        tool_call_id: String,
        session_id: SessionId,
        user_id: String,
        tool: String,
        accesses: Vec<ResourceAccess>,
        params_preview: String,
        description: Option<String>,
    },
    /// An `AskUser` call is parked waiting for the user's answers. Emitted by
    /// the channel's ask-queue watcher when the question enters the queue; the
    /// first `AnswerQuestion` wins and publishes [`SessionEvent::AskResolved`].
    QuestionAsked {
        ask_id: AskId,
        tool_call_id: String,
        session_id: SessionId,
        user_id: String,
        questions: Vec<Question>,
    },
    /// A pending ask of any kind closed — answered, declined or abandoned.
    /// Dispatched for every close the channel's ask queue publishes, so an
    /// approval nobody decided still leaves every open client. `session_id`
    /// keys delivery; the frame drops it.
    AskResolved {
        session_id: SessionId,
        ask_id: AskId,
        outcome: AskOutcomeKind,
        /// A human's decision on an approval; `None` otherwise.
        decision: Option<ApprovalDecision>,
    },
}

impl From<AgentOutput> for SessionEvent {
    fn from(output: AgentOutput) -> Self {
        SessionEvent::Agent(output)
    }
}

impl SessionEvent {
    /// `session_id` this event belongs to. Channel fan-out keys on
    /// this for selective-kind channels; broadcast channels still
    /// expose it for logging.
    pub fn session_id(&self) -> &SessionId {
        match self {
            SessionEvent::Agent(out) => &out.session_id,
            SessionEvent::UserEcho(m) => &m.message.session_id,
            SessionEvent::ApprovalRequested { session_id, .. }
            | SessionEvent::QuestionAsked { session_id, .. }
            | SessionEvent::AskResolved { session_id, .. } => session_id,
        }
    }

    /// Optional `user_id` addressee, when one is known. Empty string
    /// when the event isn't user-addressed (cron / system / resolution
    /// notice).
    pub fn user_id(&self) -> &str {
        match self {
            SessionEvent::Agent(out) => &out.user_id,
            SessionEvent::UserEcho(m) => &m.message.sender.id,
            SessionEvent::ApprovalRequested { user_id, .. }
            | SessionEvent::QuestionAsked { user_id, .. } => user_id,
            SessionEvent::AskResolved { .. } => "",
        }
    }
}

/// Severity attached to an `AgentEvent::Notice`. Used only for
/// presentation — semantics (whether the action proceeded) are already
/// baked into the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    /// Action fully succeeded, surfaced as an out-of-band confirmation
    /// the LLM might not echo back into the conversation.
    Info,
    /// Action proceeded with a caveat worth seeing (e.g. suspicious
    /// skill still injected; profile write succeeded but git commit
    /// failed).
    Warn,
    /// Action was blocked or degraded (e.g. dangerous skill filtered
    /// out; tools the user asked for are unavailable this turn).
    Error,
}
