use serde::{Deserialize, Serialize};

use crate::approval::ApprovalDecision;
use crate::fingerprint::FileFingerprint;

pub type ToolInput = serde_json::Value;

/// Inline only complete, sanitized arguments. A bounded writer stops on the
/// first oversized field without allocating another copy of a large Write.
pub fn inline_tool_input(input: &ToolInput) -> Option<ToolInput> {
    const MAX_INPUT_BYTES: usize = 8 * 1024;
    let mut buffer = [0; MAX_INPUT_BYTES];
    serde_json::to_writer(&mut buffer[..], input).ok()?;
    Some(input.clone())
}

#[cfg(test)]
#[test]
fn inline_input_limit_counts_json_bytes() {
    let exact = serde_json::json!("é".repeat(4095));
    assert_eq!(inline_tool_input(&exact), Some(exact));
    assert!(inline_tool_input(&serde_json::json!("é".repeat(4096))).is_none());
    assert!(inline_tool_input(&serde_json::json!("\n".repeat(4096))).is_none());
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ContentBlock {
    Text(String),
    /// `filename` is the ORIGINAL name when one is known — an agent-attached
    /// image, or an inbound one whose channel supplied a name. It is `Option`
    /// because plenty of images genuinely arrive nameless (a pasted screenshot,
    /// a Telegram photo, an MCP-returned bitmap), not to accommodate callers.
    /// Nothing renders it beside the picture; it exists so a client SHARING or
    /// saving the image hands over the real name instead of `attachment.png`.
    /// `#[serde(default)]` keeps transcripts persisted before this field readable.
    Image {
        blob: BlobRef,
        mime_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
        /// Pixel width and height, the only honest price input the context
        /// budget has for an image. Providers cut an image into tiles of a
        /// fixed PIXEL size and bill per tile, so byte count is not a
        /// stand-in: a 12000x9000 flat render sits under the 5 MiB payload
        /// cap and costs 49,536 tokens where a 4096-px ceiling charged
        /// 9,288.
        ///
        /// **Server-derived, never client-declared**, from
        /// `baybo_llm::media_probe::image_dimensions` — a header parse,
        /// not a decode. `None` for a vector image, a raster format the
        /// probe cannot read, or a row persisted before the fields existed;
        /// the budget then charges the delivery cap, which the delivery
        /// path's own probe makes a real ceiling by stubbing anything
        /// pricier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height: Option<u32>,
    },
    Audio {
        blob: BlobRef,
        mime_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
        /// Playback length in milliseconds, probed from the container at
        /// attach time (`AttachFile`). `None` when unknown — inbound channel
        /// audio, unparseable containers, rows persisted before the field
        /// existed. Carried so a client can show a track's length before any
        /// byte is downloaded or played.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u32>,
    },
    File {
        blob: BlobRef,
        filename: String,
        mime_type: String,
        /// Playback length in milliseconds for VIDEO files (video rides the
        /// `File` kind — it has no block variant of its own), probed from the
        /// container at attach time. Same contract as `Audio::duration_ms`:
        /// `None` when unknown or not a video.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u32>,
        /// Pages, for a PDF the model may receive as a native document.
        /// Providers bill such a document per PAGE, so this is the only
        /// honest price input the context budget has — byte count is not a
        /// stand-in for it (measured across three producers, real documents
        /// run 10 to 4,007 bytes per page).
        ///
        /// **Server-derived, never client-declared.** Set by whoever ingests
        /// the blob, from the bytes, via
        /// `baybo_llm::media_probe::pdf_page_count`. `None` when the file
        /// is not a PDF, when it did not parse, or for rows persisted before
        /// the field existed — the budget then charges the delivery cap
        /// rather than guessing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        page_count: Option<u32>,
        /// Byte length of the blob, for a file the model receives as
        /// inlined prompt text. Those bytes ARE the prompt, so this is the
        /// price input for that arm the way `page_count` is for a PDF —
        /// without it the budget can only charge the delivery cap, and a
        /// 400-byte `.md` was billed 17,529 tokens.
        ///
        /// **Server-derived, never client-declared**, from
        /// [`crate::BlobRef`]'s stored metadata rather than from anything
        /// on the wire. `None` for rows persisted before the field existed
        /// or when the blob could not be stat'd — the budget then falls
        /// back to the delivery cap.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size_bytes: Option<u32>,
    },
    /// A tool invocation emitted by the assistant. Stored in conversation
    /// history so subsequent LLM calls see their own prior tool calls.
    ToolUse {
        id: String,
        name: String,
        input: ToolInput,
        /// Provider-specific cryptographic signature (e.g. Gemini's
        /// `thought_signature`). Must be echoed back verbatim.
        #[serde(skip_serializing_if = "Option::is_none", default)]
        signature: Option<String>,
    },
    /// The result of a tool invocation, keyed back to the originating
    /// [`ToolUse`](ContentBlock::ToolUse) via `tool_use_id`.
    ToolResult {
        tool_use_id: String,
        content: String,
        /// Side-band metadata persisted with the transcript but **never sent to
        /// the LLM** (the provider conversion emits only `content`). `None` for
        /// legacy rows and synthetic results without metadata; see
        /// [`ToolResultMeta`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        meta: Option<ToolResultMeta>,
    },
    /// Thinking/reasoning blocks emitted by the model. Must be preserved
    /// and echoed back for providers that require it (Anthropic extended
    /// thinking, Gemini thought signatures).
    Thinking {
        #[serde(skip_serializing_if = "Option::is_none", default)]
        id: Option<String>,
        content: Vec<ThinkingContent>,
    },
}

/// Which media [`ContentBlock`] a stored blob becomes, decided from its MIME
/// type alone.
///
/// Lives next to `ContentBlock` because it names that enum's three media
/// arms and nothing else. Deliberately **not** `baybo_wire::AttachmentKind`:
/// that one is a *client's declaration* on the wire, carried alongside the
/// mime and free to disagree with it. This one is the server's own reading
/// of bytes it has already stat'd, so a producer that never accepted a
/// declaration in the first place has nothing to reconcile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Audio,
    File,
}

impl MediaKind {
    /// `image/*` and `audio/*` are the two the providers render natively;
    /// everything else — video included, which rides `File` for the reason
    /// [`ContentBlock::File::duration_ms`] gives — is a file.
    pub fn of_mime(mime_type: &str) -> Self {
        let mime = mime_type.trim();
        // `get`, not a `[..n]` slice: the type is whatever a `Content-Type`
        // header or a tool parameter said, so it need not be ASCII — and a
        // byte range that lands inside a multi-byte character panics. A
        // length check does not rule that out. `get` simply answers `None`.
        if starts_with_ignore_ascii_case(mime, IMAGE_MIME_PREFIX) {
            Self::Image
        } else if starts_with_ignore_ascii_case(mime, AUDIO_MIME_PREFIX) {
            Self::Audio
        } else {
            Self::File
        }
    }
}

/// A [`ContentBlock`] known to be one of the three **media** arms.
///
/// Exists for the places that carry attachments and nothing else — a card's
/// files on their way to a run, say. Typing those as `Vec<ContentBlock>`
/// admits `ToolUse`, `Thinking` and bare `Text`, none of which a file can be,
/// and leaves every reader to wonder whether it has to handle them.
///
/// **A wrapper rather than a parallel three-variant enum**, deliberately: a
/// copy of `Image`/`Audio`/`File` would have to restate six field lists, and
/// the day `ContentBlock::Image` grows a seventh the copy would keep
/// compiling while quietly dropping it. Here the constructors below are the
/// only way in, so the same change breaks them and forces a decision.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaBlock(ContentBlock);

impl MediaBlock {
    pub fn image(
        blob: BlobRef,
        mime_type: String,
        filename: Option<String>,
        width: Option<u32>,
        height: Option<u32>,
    ) -> Self {
        Self(ContentBlock::Image {
            blob,
            mime_type,
            filename,
            width,
            height,
        })
    }

    pub fn audio(
        blob: BlobRef,
        mime_type: String,
        filename: Option<String>,
        duration_ms: Option<u32>,
    ) -> Self {
        Self(ContentBlock::Audio {
            blob,
            mime_type,
            filename,
            duration_ms,
        })
    }

    pub fn file(
        blob: BlobRef,
        filename: String,
        mime_type: String,
        duration_ms: Option<u32>,
        page_count: Option<u32>,
        size_bytes: Option<u32>,
    ) -> Self {
        Self(ContentBlock::File {
            blob,
            filename,
            mime_type,
            duration_ms,
            page_count,
            size_bytes,
        })
    }

    pub fn as_block(&self) -> &ContentBlock {
        &self.0
    }
}

impl From<MediaBlock> for ContentBlock {
    fn from(media: MediaBlock) -> Self {
        media.0
    }
}

/// A message body: the prose, then the media that came with it.
///
/// The single spelling of an ordering the prompt framings depend on — a
/// framing wraps the **text** block and the media follows it, which is the
/// whole reason those two are carried as separate values in the first place.
/// It had been hand-rolled twice, once as `once().chain()` and once as
/// `vec![].extend()`, in two functions that call each other; a reader's first
/// question was whether the difference meant something.
pub fn prose_with_media(text: String, files: &[MediaBlock]) -> Vec<ContentBlock> {
    std::iter::once(ContentBlock::Text(text))
        .chain(files.iter().cloned().map(ContentBlock::from))
        .collect()
}

const IMAGE_MIME_PREFIX: &str = "image/";

const AUDIO_MIME_PREFIX: &str = "audio/";

fn starts_with_ignore_ascii_case(haystack: &str, prefix: &str) -> bool {
    haystack
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutputSpill {
    pub sha256: [u8; 32],
    pub bytes: u64,
}

/// Side-band metadata for a [`ContentBlock::ToolResult`]: data the runtime
/// needs to persist with the transcript but that must stay off the universal
/// `content` string (so it never reaches the LLM). A typed extension point —
/// new per-result metadata adds a field here rather than re-touching every
/// `ToolResult` match site.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ToolResultMeta {
    /// Time inside the executor, including approvals, excluding batch queueing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spill: Option<ToolOutputSpill>,
    /// Fingerprint of the file a `Read` returned. On session hydration the
    /// read-before-write tracker is rebuilt from these, so a `Read` in a
    /// pre-restart turn still satisfies an `Edit` afterwards. `None` for every
    /// non-`Read` tool result. See [`FileFingerprint`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_fingerprint: Option<FileFingerprint>,
    /// Fingerprint this call **left on disk**, set only when an `Edit`/`Write`
    /// actually rewrote the file.
    ///
    /// Deliberately not [`Self::read_fingerprint`], which those tools also
    /// carry: that one is the anchor the call *vouched for*, and a write that
    /// failed, errored, or was denied still has one — the pre-call value — so a
    /// reader asking "did this conversation leave these bytes" would answer yes
    /// for an edit that never landed. `None` here means this call changed
    /// nothing, which is the question `baybo-context` asks before it tells the
    /// model a persona file still says what the model wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_fingerprint: Option<FileFingerprint>,
    /// Decision the user's approval gate returned for this call — the durable
    /// record behind the transcript's "approved / always / denied" step label.
    /// `None` for calls that never raised a prompt (covered by prior grants or
    /// an ungated tool) and for rows persisted before the field existed. When
    /// a call prompts more than once (mid-call `ApprovalHandle` asks), the
    /// last decision wins, which matches the call's final status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<ApprovalDecision>,
}

/// Open-tag prefix of the `<tool_output name="...">` envelope the agent wraps
/// untrusted tool results in before they enter the LLM transcript. Shared so
/// the wrapper (`baybo-context`) and the injection detector's forged-delimiter
/// rule (`baybo-security`) can never disagree on the literal they key off.
pub const TOOL_OUTPUT_OPEN_PREFIX: &str = "<tool_output";

/// Close-tag prefix (`</tool_output`, without the trailing `>`): the wrapper
/// neutralises any literal occurrence inside the body so untrusted content
/// can't forge a boundary back to instructions, and the injection detector
/// flags forged ones in untrusted input.
pub const TOOL_OUTPUT_CLOSE_PREFIX: &str = "</tool_output";

/// Prefix stamped on a tool result whose call failed. The structured outcome
/// is not persisted, so this literal *is* the durable failure signal: every
/// producer (`baybo-agent`'s loop and its external-agent legs) writes it and
/// the transcript reader that colour-codes failures on reload keys off it.
/// Shared so a fourth producer cannot invent a spelling the reader misses.
pub const TOOL_RESULT_ERROR_PREFIX: &str = "Error:";

/// Frame of a denied tool result: `{PREFIX}<tool name>{INFIX}<reason>. …`.
/// Like [`TOOL_RESULT_ERROR_PREFIX`], the literal is the durable signal the
/// transcript reader keys off on reload — the writer (`baybo-agent`'s loop)
/// and the sniffer must share one spelling. Rows persisted before this frame
/// carry `The user explicitly denied permission …`; that historical literal
/// lives only in the reader.
pub const TOOL_DENIED_PREFIX: &str = "Permission for tool '";
/// See [`TOOL_DENIED_PREFIX`].
pub const TOOL_DENIED_INFIX: &str = "' was denied: ";

/// A single thinking/reasoning content item from the model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ThinkingContent {
    /// Main thinking text with optional cryptographic signature.
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        signature: Option<String>,
    },
    /// A provider summary of thinking.
    Summary { text: String },
    /// Opaque encrypted or redacted reasoning that must be echoed verbatim.
    Redacted { data: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobRef {
    pub blob_id: String,
}

impl BlobRef {
    /// See [`blob_content_digest`].
    pub fn content_digest(&self) -> Option<&str> {
        blob_content_digest(&self.blob_id)
    }
}

/// Algorithm prefix on every [`BlobRef::blob_id`]. The full id is
/// `"sha256:<64 lower-hex>.<read-token>"`, so a content-addressed blob is
/// recognizable at a glance while the suffix stays the read capability. Lives in
/// `model` (next to [`BlobRef`]) so both the server (`baybo-store`, which mints
/// ids) and the device client (which parses them) reference one source of truth.
pub const SHA256_PREFIX: &str = "sha256:";

/// The content-addressed half of a `blob_id` — the SHA-256 hex, without the
/// algorithm prefix or the trailing read token.
///
/// Every `BlobStore::put` mints a **fresh** read token, so two writes of
/// identical bytes yield two distinct `blob_id`s that share this digest. The
/// digest, not the id, is a blob's content identity; comparing ids to answer
/// "is this the same file?" silently always says no. `None` for a malformed id.
pub fn blob_content_digest(blob_id: &str) -> Option<&str> {
    blob_id
        .strip_prefix(SHA256_PREFIX)?
        .split('.')
        .next()
        .filter(|hex| !hex.is_empty())
}

/// Where a [`ChatMessage`] row came from — its provenance, independent of the
/// LLM-facing [`Role`]. Several distinct origins all ride as a `Role::User`
/// turn (a human's input, a cron fire's framed prompt, an agent-injected skill
/// reminder), so role alone can't tell them apart; operator surfaces key off
/// this instead of guessing by content. Sealed behind the [`ChatMessage`]
/// constructors — set once, never flipped by a raw literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageSource {
    /// A direct channel prompt, eligible for slash expansion.
    User,
    /// A genuine human channel message that arrived **mid-turn**, while the
    /// agent loop was still working on the user's previous request. Renders as
    /// a user bubble just like [`MessageSource::User`] (see
    /// [`ChatMessage::from_user`]), but is tracked distinctly so the wire layer
    /// can frame it with a `<user_interjection>` steering envelope
    /// (`baybo_context::prompts::interjection`). See
    /// `docs/mid-turn-user-interjection.md`.
    UserInterjection,
    /// Owner text delivered through Super Agent intake. Slash-prefixed text stays literal.
    SuperAgentInput,
    /// An assistant message linked to a committed Work notification.
    WorkNotification,
    SuperAgentReply,
    /// A board issue's brief, framed at run time: synthesized by the agent
    /// rather than typed by anyone, but tracked distinctly so a card's work
    /// log can tell "this is the instruction" from "this is what the agent
    /// said about it" — which is what lets a run's transcript open on the ask
    /// it answers, with the model-facing framing taken back off
    /// (`baybo_context::prompts::issue::unframe_issue_brief`).
    IssueBrief,
    /// A cron job's fire-time framed prompt: synthesized by the agent and
    /// hidden from the chat transcript, but tracked distinctly so operator
    /// surfaces identify a fire by provenance rather than by sniffing the
    /// framing tag out of the content.
    Cron,
    /// A one-shot cron job's result, delivered into the conversation that
    /// created the turn. A `Role::Assistant` row the agent appended **without
    /// running inference** (see the actor's `CronResultReady` handler): the
    /// fire ran in its own isolated session and this row carries its reply
    /// framed with a scheduled-task header. Chat surfaces render it as an
    /// assistant bubble with a scheduled-task badge.
    CronNotification,
    /// A block of memories recalled from long-term storage and injected to
    /// inform the current turn. Synthesized by the agent (so hidden from the
    /// chat transcript like [`MessageSource::Agent`]), but tracked distinctly
    /// so the wire layer frames it with a `<recalled_memory>` steering envelope
    /// (`baybo_context::prompts::recalled_memory`) and operator surfaces can tell
    /// recalled context apart from a genuine turn. Always rides as a framed
    /// `Role::User` row — never `Role::System`, which would re-assert itself on
    /// every later turn (the failure mode that retired the prior memory
    /// pipeline).
    RecalledMemory,
    /// A notice that the sources behind the leading `Role::System` row have
    /// moved on since it was written, carrying the parts that now differ. The
    /// system row is durable and a session outlives the deploy that seeded it,
    /// so a persona-path migration or an edited `SOUL.md` would otherwise leave
    /// the model working from paths that no longer exist until the next
    /// compaction reseeds. Rides as a framed `Role::User` row — never
    /// `Role::System`, which providers accept only in the leading slot — and is
    /// tracked distinctly so the reconciler can find what it has already said
    /// by provenance instead of sniffing its envelope tag out of the content.
    SystemPromptUpdate,
    /// The full listing of skills this session may invoke, as
    /// `baybo_skills::render::render_skill_reminder` writes it. Seeded once and
    /// re-broadcast by the post-compaction skill trailer, so it is the standing
    /// baseline a [`MessageSource::SkillsUpdate`] measures the live registry
    /// against.
    ///
    /// Tracked distinctly because provenance is the only thing that separates
    /// it from its neighbours: the post-compaction skill *detail* payload rides
    /// the same `<system-reminder>` envelope one row away, as does a slash
    /// expansion's body, and a workspace-authored skill could otherwise forge
    /// the header and poison the baseline.
    SkillListing,
    /// A notice that the skill registry has moved since the standing
    /// [`MessageSource::SkillListing`] was written, carrying the difference.
    /// The registry is mutated at runtime — `SkillInstall`/`SkillUninstall`
    /// reload it, as does the operator dashboard — so a long conversation would
    /// otherwise keep advertising skills that no longer exist, and never learn
    /// of ones that do, until the next compaction. Rides as a framed
    /// `Role::User` row for the same reason [`MessageSource::SystemPromptUpdate`]
    /// does.
    SkillsUpdate,
    /// The standing notice of deferred MCP tool servers — schemas withheld
    /// from the tool block, discovered via `ToolSearch` and called via
    /// `ToolInvoke`. Config-derived and seeded once per session
    /// (byte-stable: never re-rendered from live reconciler state), framed
    /// `Role::User` for the same provider reason as
    /// [`MessageSource::SkillListing`]. Hidden from chat surfaces.
    DeferredToolListing,
    /// The errand a parent agent handed a spawned subagent — the child
    /// session's opening prompt. Agent-authored (so NOT [`ChatMessage::from_user`]:
    /// no echo, no outbox, no idempotency key), but tracked distinctly because
    /// it is the one agent-injected row a chat surface SHOULD render: the
    /// child's transcript opens with the instruction it was given, exactly as
    /// a user turn opens a root session. Everything else that shares the
    /// framed `Role::User` shape (skill reminders, compaction summaries, the
    /// detail payloads) stays hidden — provenance is the only thing that
    /// separates the errand from that machinery, which is why guessing by
    /// content was ripped out (`c4f2ef10`) and rows written before this
    /// variant existed stay hidden as plain [`Self::Agent`].
    SubagentSeed,
    /// Any other agent-originated row: the skill detail payload, the
    /// subagent-finished notification, summary instructions, the system
    /// prompt, assistant output, tool results. Hidden from chat surfaces.
    Agent,
}

impl MessageSource {
    pub const HUMAN_AUTHORED: [Self; 3] =
        [Self::User, Self::UserInterjection, Self::SuperAgentInput];

    /// Canonical lowercase wire/db spelling, matching the
    /// `#[serde(rename_all = "snake_case")]` form.
    pub fn as_str(&self) -> &'static str {
        match self {
            MessageSource::User => "user",
            MessageSource::UserInterjection => "user_interjection",
            MessageSource::SuperAgentInput => "super_agent_input",
            MessageSource::WorkNotification => "work_notification",
            MessageSource::SuperAgentReply => "super_agent_reply",
            MessageSource::Cron => "cron",
            MessageSource::IssueBrief => "issue_brief",
            MessageSource::CronNotification => "cron_notification",
            MessageSource::RecalledMemory => "recalled_memory",
            MessageSource::SystemPromptUpdate => "system_prompt_update",
            MessageSource::SkillListing => "skill_listing",
            MessageSource::SkillsUpdate => "skills_update",
            MessageSource::DeferredToolListing => "deferred_tool_listing",
            MessageSource::SubagentSeed => "subagent_seed",
            MessageSource::Agent => "agent",
        }
    }
}

impl std::str::FromStr for MessageSource {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "user" => Ok(MessageSource::User),
            "issue_brief" => Ok(MessageSource::IssueBrief),
            "user_interjection" => Ok(MessageSource::UserInterjection),
            "super_agent_input" => Ok(MessageSource::SuperAgentInput),
            "work_notification" => Ok(MessageSource::WorkNotification),
            "super_agent_reply" => Ok(MessageSource::SuperAgentReply),
            "cron" => Ok(MessageSource::Cron),
            "cron_notification" => Ok(MessageSource::CronNotification),
            "recalled_memory" => Ok(MessageSource::RecalledMemory),
            "system_prompt_update" => Ok(MessageSource::SystemPromptUpdate),
            "skill_listing" => Ok(MessageSource::SkillListing),
            "skills_update" => Ok(MessageSource::SkillsUpdate),
            "deferred_tool_listing" => Ok(MessageSource::DeferredToolListing),
            "subagent_seed" => Ok(MessageSource::SubagentSeed),
            "agent" => Ok(MessageSource::Agent),
            other => Err(format!("unknown message source: {other}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: Role,
    pub content: Vec<ContentBlock>,
    /// Client-supplied idempotency key for genuine channel input. Persisted so
    /// reconnect/history replay can reconcile optimistic user bubbles.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    platform_msg_id: String,
    /// Provenance is set once by a typed constructor.
    source: MessageSource,
}

impl ChatMessage {
    /// A genuine message a human sent through a channel input — the **only**
    /// constructor that marks a row [`MessageSource::User`].
    ///
    /// Every synthetic `Role::User` row the agent injects — a skill reminder, a
    /// spawned/subagent task prompt, the subagent-finished notification — must
    /// use [`ChatMessage::agent_context`] instead (and a cron fire uses
    /// [`ChatMessage::cron_fire`]), so chat surfaces never present synthesized
    /// content as something the user typed.
    pub fn user(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::User,
            content,
            platform_msg_id: String::new(),
            source: MessageSource::User,
        }
    }

    /// A genuine human channel message that arrived **mid-turn**, while the
    /// agent loop was still working on the user's previous request. Like
    /// [`Self::user`] it carries human-authored content and renders as a user
    /// bubble, but it is stamped [`MessageSource::UserInterjection`] so the wire
    /// layer frames it with a `<user_interjection>` steering envelope. The
    /// **only** constructor that marks a row [`MessageSource::UserInterjection`].
    pub fn user_interjection(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::User,
            content,
            platform_msg_id: String::new(),
            source: MessageSource::UserInterjection,
        }
    }

    /// A cron job's fire-time framed prompt — a `Role::User` turn the agent
    /// synthesized at fire time (see the agent crate's
    /// `baybo_context::prompts::cron::frame_cron_prompt`). Carries [`MessageSource::Cron`] so
    /// the operator cron inbox can locate it by provenance instead of sniffing
    /// the `[cron:<id>]` framing tag, while the chat transcript still hides it.
    /// A board issue's brief, as the run reads it.
    pub fn issue_brief(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::User,
            content,
            platform_msg_id: String::new(),
            source: MessageSource::IssueBrief,
        }
    }

    pub fn cron_fire(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::User,
            content,
            platform_msg_id: String::new(),
            source: MessageSource::Cron,
        }
    }

    /// A block of memories recalled from long-term storage, injected as a framed
    /// `Role::User` row to inform the current turn — the **only** constructor
    /// that marks a row [`MessageSource::RecalledMemory`]. Never `Role::System`
    /// (which would pollute every later turn); the wire layer wraps it in a
    /// `<recalled_memory>` envelope (`baybo_context::prompts::recalled_memory`)
    /// re-derived per call. Carries [`MessageSource::RecalledMemory`] so it never
    /// surfaces as a user bubble.
    pub fn recalled_memory(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::User,
            content,
            platform_msg_id: String::new(),
            source: MessageSource::RecalledMemory,
        }
    }

    /// A one-shot cron fire's result, appended to the conversation that created
    /// the turn — the **only** constructor that marks a row
    /// [`MessageSource::CronNotification`].
    ///
    /// `Role::Assistant`, but produced with no inference of its own: the actor's
    /// `CronResultReady` handler builds `content` by framing the isolated fire
    /// session's reply (see `baybo_context::prompts::cron::frame_cron_notification`)
    /// and appends it at a turn boundary. The framing lives in the persisted
    /// content, so user, model, and boot-time replay all read the same bytes.
    pub fn cron_notification(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::Assistant,
            content,
            platform_msg_id: String::new(),
            source: MessageSource::CronNotification,
        }
    }

    /// A notice that the leading `Role::System` row no longer matches the
    /// sources it was assembled from, carrying the parts that differ — the
    /// **only** constructor that marks a row [`MessageSource::SystemPromptUpdate`].
    ///
    /// `Role::User` rather than `Role::System` for the same reason
    /// [`Self::recalled_memory`] is: a second system row is rejected outside the
    /// leading slot by providers that validate placement. The reconciler
    /// (`baybo_context::ContextManager::reconcile_system_prompt`) reads back the
    /// rows it has already appended to decide what is genuinely new, so the
    /// content must stay exactly what was sent — no wire-only re-framing.
    pub fn system_prompt_update(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::User,
            content,
            platform_msg_id: String::new(),
            source: MessageSource::SystemPromptUpdate,
        }
    }

    /// The standing listing of skills this session may invoke — the **only**
    /// constructor that marks a row [`MessageSource::SkillListing`], so the
    /// drift delta can find its baseline by provenance rather than by matching
    /// an envelope its neighbours also use.
    ///
    /// `Role::User` because providers reject a `Role::System` row outside the
    /// leading slot; `merge_for_llm` folds it into the first real user message.
    pub fn skill_listing(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::User,
            content,
            platform_msg_id: String::new(),
            source: MessageSource::SkillListing,
        }
    }

    /// The standing notice of deferred MCP tool servers — the only
    /// constructor that marks a row [`MessageSource::DeferredToolListing`],
    /// so compaction can drop the stale row and the trailer re-insert a
    /// fresh one by provenance. `Role::User` for the same reason as
    /// [`Self::skill_listing`].
    pub fn deferred_tool_listing(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::User,
            content,
            platform_msg_id: String::new(),
            source: MessageSource::DeferredToolListing,
        }
    }

    /// A spawned child session's opening errand — see
    /// [`MessageSource::SubagentSeed`].
    pub fn subagent_seed(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::User,
            content,
            platform_msg_id: String::new(),
            source: MessageSource::SubagentSeed,
        }
    }

    /// A notice that the skill registry has moved since the standing listing
    /// was written — the **only** constructor that marks a row
    /// [`MessageSource::SkillsUpdate`]. Same role and same read-back contract
    /// as [`Self::system_prompt_update`].
    pub fn skills_update(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::User,
            content,
            platform_msg_id: String::new(),
            source: MessageSource::SkillsUpdate,
        }
    }

    /// An agent-injected `Role::User` row: content the model should read as a
    /// user turn (a skill reminder, a spawned subagent's task, the
    /// subagent-finished notification) but that no human sent. Carries
    /// [`MessageSource::Agent`], so it never surfaces as a user bubble.
    pub fn agent_context(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::User,
            content,
            platform_msg_id: String::new(),
            source: MessageSource::Agent,
        }
    }

    /// An assistant turn (model output: text, tool calls, thinking blocks).
    pub fn assistant(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::Assistant,
            content,
            platform_msg_id: String::new(),
            source: MessageSource::Agent,
        }
    }

    /// A leading/system-prompt row.
    pub fn system(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::System,
            content,
            platform_msg_id: String::new(),
            source: MessageSource::Agent,
        }
    }

    /// A `Role::Tool` row carrying tool output back to the model.
    pub fn tool(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::Tool,
            content,
            platform_msg_id: String::new(),
            source: MessageSource::Agent,
        }
    }

    /// Convenience for the common single-[`ContentBlock::ToolResult`] row.
    pub fn tool_result(tool_use_id: String, content: String) -> Self {
        Self::tool(vec![ContentBlock::ToolResult {
            tool_use_id,
            content,
            meta: None,
        }])
    }

    /// Like [`Self::tool_result`] but carries [`ToolResultMeta`] (an empty/`None`
    /// meta collapses to [`Self::tool_result`]). The agent loop uses this for
    /// `Read` results so the read-before-write tracker can be rebuilt on
    /// hydration; the metadata is persisted but not LLM-visible.
    pub fn tool_result_with_meta(
        tool_use_id: String,
        content: String,
        meta: Option<ToolResultMeta>,
    ) -> Self {
        Self::tool(vec![ContentBlock::ToolResult {
            tool_use_id,
            content,
            meta,
        }])
    }

    /// This row's provenance — see [`MessageSource`]. Operator surfaces use it
    /// to tell a genuine prompt, a cron fire, and agent-injected context apart
    /// even though all three are `Role::User`.
    pub fn source(&self) -> MessageSource {
        self.source
    }

    pub fn with_platform_msg_id(mut self, platform_msg_id: impl Into<String>) -> Self {
        self.platform_msg_id = platform_msg_id.into();
        self
    }

    pub fn platform_msg_id(&self) -> &str {
        &self.platform_msg_id
    }

    pub fn super_agent_input(content: Vec<ContentBlock>) -> Self {
        Self {
            source: MessageSource::SuperAgentInput,
            ..Self::user(content)
        }
    }

    pub fn work_notification(content: Vec<ContentBlock>) -> Self {
        Self {
            source: MessageSource::WorkNotification,
            ..Self::assistant(content)
        }
    }

    pub fn super_agent_reply(content: Vec<ContentBlock>) -> Self {
        Self {
            source: MessageSource::SuperAgentReply,
            ..Self::assistant(content)
        }
    }

    pub fn requires_source_event(&self) -> bool {
        matches!(
            self.source,
            MessageSource::SuperAgentInput
                | MessageSource::WorkNotification
                | MessageSource::SuperAgentReply
        )
    }

    pub fn allows_slash_command(&self) -> bool {
        self.source == MessageSource::User
    }

    /// Human-authored rows visible as user bubbles.
    pub fn from_user(&self) -> bool {
        MessageSource::HUMAN_AUTHORED.contains(&self.source)
    }

    /// True when this message carries any [`ContentBlock::ToolUse`]. For an
    /// assistant turn that marks it as an *intermediate* agentic iteration
    /// (it issued tool calls, so the loop continued) rather than the final
    /// reply — the chat surface treats such a turn's narration as live-only
    /// work progress, not a durable answer bubble.
    pub fn has_tool_use(&self) -> bool {
        self.content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolUse { .. }))
    }

    /// `true` when this row's prose belongs in the full-text index: everything
    /// a human authored or an agent said, across every session — a subagent's
    /// own run and a cron fire's are as searchable as a chat. Search scopes by
    /// `sessions.channel` at query time. See `docs/search.md`.
    ///
    /// What stays out is text nobody composed as a turn: the system prompt and
    /// skill reminders and `<system-reminder>` blocks
    /// ([`MessageSource::Agent`] on a non-assistant role), recalled memories
    /// ([`MessageSource::RecalledMemory`], whose text the memory backend already
    /// owns, so indexing it stores the same prose twice), and tool output
    /// (`Role::Tool`, which cannot be ranked beside prose — a tool row runs five
    /// orders of magnitude longer than a typed question and `bm25` weights
    /// columns, not rows).
    ///
    /// Neither field decides this alone: [`MessageSource::Agent`] covers both
    /// assistant output (a real turn) and the system prompt (not one), and
    /// `Role::User` covers both a typed prompt and an injected reminder.
    pub fn is_searchable(&self) -> bool {
        self.from_user() || self.role == Role::Assistant || self.source == MessageSource::Cron
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

impl Role {
    /// Canonical lowercase wire/db spelling. Matches the
    /// `#[serde(rename_all = "snake_case")]` form so JSON, sqlite
    /// rows, and any other string-shaped channel agree.
    pub fn as_str(&self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
    }
}

impl std::str::FromStr for Role {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "system" => Ok(Role::System),
            "user" => Ok(Role::User),
            "assistant" => Ok(Role::Assistant),
            "tool" => Ok(Role::Tool),
            other => Err(format!("unknown role: {other}")),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MessageMetadata {}

#[cfg(test)]
mod media_kind_tests {
    use super::MediaKind;

    #[test]
    fn a_mime_decides_which_block_a_blob_becomes() {
        assert_eq!(MediaKind::of_mime("image/png"), MediaKind::Image);
        assert_eq!(MediaKind::of_mime("audio/mpeg"), MediaKind::Audio);
        assert_eq!(MediaKind::of_mime("application/pdf"), MediaKind::File);
        assert_eq!(
            MediaKind::of_mime("video/mp4"),
            MediaKind::File,
            "video rides `File`, which is why `File` carries a duration at all"
        );
    }

    #[test]
    fn the_reading_survives_what_a_real_content_type_header_looks_like() {
        assert_eq!(MediaKind::of_mime("IMAGE/PNG"), MediaKind::Image);
        assert_eq!(MediaKind::of_mime("  image/jpeg"), MediaKind::Image);
        assert_eq!(
            MediaKind::of_mime(""),
            MediaKind::File,
            "an unknown type is a file, never an image the renderer would try to draw"
        );
        assert_eq!(
            MediaKind::of_mime("image"),
            MediaKind::File,
            "the slash is part of the prefix: a type that merely starts with the word is not one"
        );
    }

    #[test]
    fn a_media_block_is_the_block_it_says_it_is() {
        use super::{BlobRef, ContentBlock, MediaBlock};

        let blob = || BlobRef {
            blob_id: "sha256:aa.bb".to_owned(),
        };
        // The wrapper is transparent — it narrows what can be *put in*, and
        // hands back exactly what a `Vec<ContentBlock>` consumer expects.
        assert!(matches!(
            ContentBlock::from(MediaBlock::image(
                blob(),
                "image/png".to_owned(),
                Some("a.png".to_owned()),
                Some(10),
                Some(20),
            )),
            ContentBlock::Image {
                width: Some(10),
                height: Some(20),
                ..
            }
        ));
        assert!(matches!(
            ContentBlock::from(MediaBlock::audio(
                blob(),
                "audio/mpeg".to_owned(),
                None,
                Some(1_000)
            )),
            ContentBlock::Audio {
                duration_ms: Some(1_000),
                ..
            }
        ));
        assert!(matches!(
            ContentBlock::from(MediaBlock::file(
                blob(),
                "r.pdf".to_owned(),
                "application/pdf".to_owned(),
                None,
                Some(3),
                Some(99),
            )),
            ContentBlock::File {
                page_count: Some(3),
                ..
            }
        ));
        // The field is private and these three are the only constructors, so
        // there is no `MediaBlock` holding a `Text`, a `ToolUse` or a
        // `Thinking` for a reader to have to consider.
    }

    #[test]
    fn a_body_puts_the_prose_first_and_the_files_after_it() {
        use super::{BlobRef, ContentBlock, MediaBlock, prose_with_media};

        let files = vec![
            MediaBlock::image(
                BlobRef {
                    blob_id: "sha256:a.b".to_owned(),
                },
                "image/png".to_owned(),
                None,
                None,
                None,
            ),
            MediaBlock::file(
                BlobRef {
                    blob_id: "sha256:c.d".to_owned(),
                },
                "r.pdf".to_owned(),
                "application/pdf".to_owned(),
                None,
                None,
                None,
            ),
        ];
        let body = prose_with_media("the card".to_owned(), &files);
        // The framings wrap the block at index 0 and nothing else, so the
        // text being first is the contract, not a formatting preference.
        assert!(matches!(&body[0], ContentBlock::Text(t) if t == "the card"));
        assert!(matches!(body[1], ContentBlock::Image { .. }));
        assert!(matches!(body[2], ContentBlock::File { .. }));
        assert_eq!(body.len(), 3);

        assert_eq!(
            prose_with_media("alone".to_owned(), &[]).len(),
            1,
            "a card with no files is still a body, not an empty one"
        );
    }

    #[test]
    fn a_mime_that_is_not_ascii_is_answered_rather_than_panicked_on() {
        // A `&str[..6]` here panics: byte 6 lands inside the second emoji.
        // The type is whatever a Content-Type header or a tool parameter
        // said, so this is a reachable input, not a hypothetical one — and
        // the caller is the gateway and the board's run dispatcher.
        assert_eq!(MediaKind::of_mime("😀😀"), MediaKind::File);
        assert_eq!(MediaKind::of_mime("imagé/png"), MediaKind::File);
        assert_eq!(MediaKind::of_mime("é"), MediaKind::File);
        assert_eq!(MediaKind::of_mime("image/é"), MediaKind::Image);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::time::{Duration, SystemTime};

    #[test]
    fn identical_bytes_staged_twice_share_a_digest_but_not_an_id() {
        // The shape `BlobStore::put` mints: same content, fresh read token.
        let hex = "a".repeat(64);
        let first = BlobRef {
            blob_id: format!("{SHA256_PREFIX}{hex}.tok-one"),
        };
        let second = BlobRef {
            blob_id: format!("{SHA256_PREFIX}{hex}.tok-two"),
        };
        assert_ne!(first.blob_id, second.blob_id);
        assert_eq!(first.content_digest(), Some(hex.as_str()));
        assert_eq!(first.content_digest(), second.content_digest());
    }

    #[test]
    fn a_malformed_blob_id_has_no_digest() {
        for id in ["", "sha256:", "md5:abcdef", "abcdef", "sha256:.tok"] {
            assert_eq!(blob_content_digest(id), None, "id={id:?}");
        }
    }

    #[test]
    fn a_tokenless_id_is_all_digest() {
        let hex = "b".repeat(64);
        assert_eq!(
            blob_content_digest(&format!("{SHA256_PREFIX}{hex}")),
            Some(hex.as_str())
        );
    }

    #[test]
    fn tool_result_meta_round_trips() {
        let fp = FileFingerprint::new(SystemTime::UNIX_EPOCH + Duration::from_secs(99), 1234);
        let block = ContentBlock::ToolResult {
            tool_use_id: "t1".into(),
            content: "body".into(),
            meta: Some(ToolResultMeta {
                elapsed_ms: Some(42),
                spill: None,
                read_fingerprint: Some(fp),
                write_fingerprint: Some(fp),
                approval: Some(ApprovalDecision::ApproveAlways),
            }),
        };
        let json = serde_json::to_string(&block).unwrap();
        let back: ContentBlock = serde_json::from_str(&json).unwrap();
        assert_eq!(block, back);
    }

    #[test]
    fn tool_result_without_meta_omits_the_key() {
        // `None` must not serialize the key, so existing rows stay byte-stable
        // and the field is invisible wherever the block is rendered.
        let json = serde_json::to_string(&ContentBlock::ToolResult {
            tool_use_id: "t1".into(),
            content: "body".into(),
            meta: None,
        })
        .unwrap();
        assert!(!json.contains("meta"), "{json}");
    }

    #[test]
    fn legacy_tool_result_without_field_deserializes_to_none() {
        // A row persisted before the field existed must still load.
        let legacy = r#"{"ToolResult":{"tool_use_id":"t1","content":"body"}}"#;
        let block: ContentBlock = serde_json::from_str(legacy).unwrap();
        match block {
            ContentBlock::ToolResult { meta, .. } => assert!(meta.is_none()),
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    /// A `File` row written before the price inputs existed is the common case
    /// in any live transcript, and the budget reads both fields on every count
    /// — so the stored form has to keep loading, and a `None` has to stay off
    /// the wire so already-written rows stay byte-stable.
    #[test]
    fn legacy_file_block_without_price_inputs_deserializes_to_none() {
        let legacy = r#"{"File":{"blob":{"blob_id":"sha256:aa.tok"},"filename":"report.pdf","mime_type":"application/pdf"}}"#;
        let block: ContentBlock = serde_json::from_str(legacy).unwrap();
        match &block {
            ContentBlock::File {
                page_count,
                size_bytes,
                duration_ms,
                filename,
                ..
            } => {
                assert_eq!(*page_count, None);
                assert_eq!(*size_bytes, None);
                assert_eq!(*duration_ms, None);
                assert_eq!(filename, "report.pdf");
            }
            other => panic!("expected File, got {other:?}"),
        }
        assert_eq!(serde_json::to_string(&block).unwrap(), legacy);
    }

    #[test]
    fn probed_price_inputs_round_trip() {
        let block = ContentBlock::File {
            blob: BlobRef {
                blob_id: "sha256:aa.tok".into(),
            },
            filename: "report.pdf".into(),
            mime_type: "application/pdf".into(),
            duration_ms: None,
            page_count: Some(12),
            size_bytes: Some(4_096),
        };
        let json = serde_json::to_string(&block).unwrap();
        assert_eq!(serde_json::from_str::<ContentBlock>(&json).unwrap(), block);
    }

    /// Every `MessageSource` variant. The exhaustive `match` makes adding a
    /// variant a compile error here until it's listed below — which forces both
    /// the round-trip test and the TS-mirror test to account for the new variant.
    fn all_message_sources() -> Vec<MessageSource> {
        fn _exhaustive(s: MessageSource) {
            match s {
                MessageSource::User
                | MessageSource::UserInterjection
                | MessageSource::SuperAgentInput
                | MessageSource::WorkNotification
                | MessageSource::SuperAgentReply
                | MessageSource::Cron
                | MessageSource::IssueBrief
                | MessageSource::CronNotification
                | MessageSource::RecalledMemory
                | MessageSource::SystemPromptUpdate
                | MessageSource::SkillListing
                | MessageSource::SkillsUpdate
                | MessageSource::DeferredToolListing
                | MessageSource::SubagentSeed
                | MessageSource::Agent => {}
            }
        }
        vec![
            MessageSource::IssueBrief,
            MessageSource::User,
            MessageSource::UserInterjection,
            MessageSource::SuperAgentInput,
            MessageSource::WorkNotification,
            MessageSource::SuperAgentReply,
            MessageSource::Cron,
            MessageSource::CronNotification,
            MessageSource::RecalledMemory,
            MessageSource::SystemPromptUpdate,
            MessageSource::SkillListing,
            MessageSource::SkillsUpdate,
            MessageSource::DeferredToolListing,
            MessageSource::SubagentSeed,
            MessageSource::Agent,
        ]
    }

    #[test]
    fn message_source_string_round_trips() {
        for src in all_message_sources() {
            assert_eq!(src.as_str().parse::<MessageSource>(), Ok(src));
        }
        assert_eq!(
            MessageSource::UserInterjection.as_str(),
            "user_interjection"
        );
    }

    /// The hand-maintained TS mirrors are **not** covered by
    /// `scripts/check-ts-bindings.sh` (that gate only spans the ts-rs
    /// surfaces), so they have silently drifted before. This guards them
    /// directly: each `MessageSource` union must list exactly the serialized
    /// form of every Rust variant — catching both a new Rust variant a mirror
    /// forgot and a stale member it kept.
    ///
    /// **Both** mirrors, because covering only the dashboard is what let the
    /// bench viewer's copy fall two variants behind unnoticed.
    #[test]
    fn message_source_matches_ts_mirror() {
        let rust_members: BTreeSet<String> = all_message_sources()
            .iter()
            .map(|s| s.as_str().to_string())
            .collect();
        for rel in [
            "/../../app/web/src/types/trace.ts",
            "/../../bench/bench-web/web/src/types/trace.ts",
        ] {
            let path = format!("{}{rel}", env!("CARGO_MANIFEST_DIR"));
            let src = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));

            // Slice the `export type MessageSource = ...;` declaration (robust to
            // the union spanning multiple lines) and pull its quoted members.
            let start = src
                .find("export type MessageSource")
                .unwrap_or_else(|| panic!("`export type MessageSource` not found in {path}"));
            let decl = &src[start..];
            let end = decl
                .find(';')
                .unwrap_or_else(|| panic!("MessageSource union not `;`-terminated in {path}"));
            let ts_members: BTreeSet<String> = decl[..end]
                .split('\'')
                .skip(1)
                .step_by(2)
                .map(str::to_string)
                .collect();

            assert_eq!(
                rust_members, ts_members,
                "MessageSource drift between baybo_model and {path} — \
                 keep the TS union in sync with the Rust enum"
            );
        }
    }

    #[test]
    fn user_interjection_is_a_user_bubble_role_and_source() {
        let m = ChatMessage::user_interjection(vec![ContentBlock::Text("hi".into())]);
        assert_eq!(m.role, Role::User);
        assert_eq!(m.source(), MessageSource::UserInterjection);
        // Renders as a user bubble (broadened from_user), unlike agent-injected
        // Role::User rows.
        assert!(m.from_user());
        assert!(!ChatMessage::agent_context(vec![ContentBlock::Text("x".into())]).from_user());
    }

    #[test]
    fn recalled_memory_is_hidden_user_role_with_distinct_source() {
        let m = ChatMessage::recalled_memory(vec![ContentBlock::Text("user prefers Rust".into())]);
        assert_eq!(m.role, Role::User);
        assert_eq!(m.source(), MessageSource::RecalledMemory);
        // Injected context, not human input: must NOT render as a user bubble
        // and must never be treated as a genuine prompt / slash command.
        assert!(!m.from_user());
    }
}
