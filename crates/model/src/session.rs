use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent_profile::{AgentFramework, AgentProfileId};
use crate::approval::ApprovedResource;
use crate::ids::{SessionId, TurnId};
use crate::llm_entry_name::LlmEntryName;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    pub id: String,
    pub name: Option<String>,
    pub channel: ChannelType,
}

/// Open-ended channel identifier, stored as a snake_case string.
///
/// Well-known channels have associated constants (`OWNER`, `TUI`,
/// `TELEGRAM`, `DISCORD`) but the type is deliberately not a closed enum
/// so runtime-registered sidecars can declare arbitrary names (`"slack"`,
/// `"wechat"`, …) without a core enum extension.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChannelType(pub String);

impl ChannelType {
    pub const TUI: &'static str = "tui";
    pub const TELEGRAM: &'static str = "telegram";
    pub const DISCORD: &'static str = "discord";
    pub const WEIXIN: &'static str = "weixin";

    /// The single self-service chat channel the owner's surfaces — web and
    /// mobile — both operate on. One human on however many screens, so there
    /// is one channel, one transcript pool, one identity. The web-vs-device
    /// distinction lives entirely at the auth boundary (the admin bearer vs
    /// an approved device token, and the device store for pairing/push); it
    /// is not a channel. `Subscribed` like `TUI`, but the shared owner
    /// surface rather than the private terminal one.
    pub const OWNER: &'static str = "owner";

    pub fn owner() -> Self {
        Self(Self::OWNER.to_owned())
    }

    pub fn tui() -> Self {
        Self(Self::TUI.to_owned())
    }

    pub fn telegram() -> Self {
        Self(Self::TELEGRAM.to_owned())
    }

    pub fn discord() -> Self {
        Self(Self::DISCORD.to_owned())
    }

    pub fn weixin() -> Self {
        Self(Self::WEIXIN.to_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

impl From<&str> for ChannelType {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl From<String> for ChannelType {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl std::fmt::Display for ChannelType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CronTrigger {
    pub cron_job_id: String,
    /// The conversation that created the cron job, carried onto every
    /// fire session so a `CronCreate` invoked *inside* a fire inherits
    /// the real user conversation as its origin instead of pointing at
    /// the (transient, invisible) fire session.
    #[serde(default)]
    pub origin_session_id: Option<SessionId>,
    /// Whether this fire session is a first-class conversation: listed
    /// in the chat sidebar, replyable, pushable. True for recurring
    /// fires — each one *is* the notification. False for one-shot fires
    /// (their result is delivered into the origin conversation instead).
    pub conversation: bool,
    /// The job's title at the moment this fire was minted. A tombstone,
    /// not a source of truth: clients group a job's fires into one
    /// chat-list row (see `docs/cron-groups.md`) and the gateway labels
    /// that group with the job's *live* title, so a rename propagates
    /// with no rewrite here. This snapshot answers only the one question
    /// the live lookup cannot — "the turn is gone; what was this history
    /// called?" — which is why it is written once at mint and never
    /// updated, and why it cannot go stale. `None` for fires persisted
    /// before it existed; those group only while their turn is alive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_title: Option<String>,
    /// The board this fire files work on, snapshotted from the job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<crate::ProjectId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueTrigger {
    pub project_id: crate::ProjectId,
    pub issue_id: crate::IssueId,
    /// The issue's human address, so a reader does not need a join to
    /// say which card this belongs to.
    pub number: i64,
}

/// What externally observable signal started this session.
///
/// `Cron` carries its own contextual reference; `User` is purely "a person
/// typed a message". A session spawned via subagent
/// **inherits its trigger from its root session** — the `TriggerSource`
/// answers "who paid for this work" / "what was the business reason",
/// not "who literally constructed this session row".
///
/// Closed strong-typed enum. Extend by adding variants, never by string.
/// Every accessor below — and [`Session::can_host_background_jobs`], which
/// reads the trigger too — matches exhaustively rather than through a
/// catch-all or a `matches!`, so adding a variant fails the build until
/// each one says what the new trigger answers. `matches!` is not
/// exhaustiveness-checked, which is the whole reason none is used here:
/// under one a new trigger variant could silently inherit the wrong chat,
/// push, memory, or background-job behaviour.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TriggerSource {
    User,
    Cron(CronTrigger),
    /// The session an issue's work happens in. One per **agent that works
    /// the issue**, reused by every run of that agent on it — so a
    /// follow-up sees what the same agent did last time — and never listed
    /// in the chat surface: its transcript belongs to the issue.
    Issue(IssueTrigger),
    SuperAgentSession,
    SuperAgentWork {
        work_id: crate::WorkId,
    },
}

impl TriggerSource {
    pub fn work_id(&self) -> Option<crate::WorkId> {
        match self {
            Self::SuperAgentWork { work_id } => Some(*work_id),
            Self::User | Self::Cron(_) | Self::Issue(_) | Self::SuperAgentSession => None,
        }
    }

    pub fn is_worker(&self) -> bool {
        self.work_id().is_some()
    }

    pub fn has_fixed_binding(&self) -> bool {
        match self {
            Self::SuperAgentSession | Self::SuperAgentWork { .. } => true,
            Self::User | Self::Cron(_) | Self::Issue(_) => false,
        }
    }

    pub fn is_super_agent_session(&self) -> bool {
        matches!(self, Self::SuperAgentSession)
    }

    /// The global chat list, attachment, unread badge and push share this set.
    pub fn is_chat_conversation(&self) -> bool {
        match self {
            Self::User => true,
            Self::Cron(_) => self.is_cron_conversation(),
            Self::Issue(_) | Self::SuperAgentWork { .. } | Self::SuperAgentSession => false,
        }
    }

    /// Kind discriminator for this trigger.
    pub fn kind(&self) -> TriggerKind {
        match self {
            TriggerSource::User => TriggerKind::User,
            TriggerSource::Cron(_) => TriggerKind::Cron,
            TriggerSource::Issue(_) => TriggerKind::Issue,
            Self::SuperAgentSession => TriggerKind::SuperAgentSession,
            Self::SuperAgentWork { .. } => TriggerKind::SuperAgentWork,
        }
    }

    /// The board this session belongs to, if it belongs to one.
    pub fn project(&self) -> Option<&crate::ProjectId> {
        match self {
            TriggerSource::Issue(issue) => Some(&issue.project_id),
            TriggerSource::Cron(cron) => cron.project_id.as_ref(),
            Self::User | Self::SuperAgentSession | Self::SuperAgentWork { .. } => None,
        }
    }

    fn cron(&self) -> Option<&CronTrigger> {
        match self {
            Self::Cron(cron) => Some(cron),
            Self::User | Self::Issue(_) | Self::SuperAgentSession | Self::SuperAgentWork { .. } => {
                None
            }
        }
    }

    /// The cron job this session fired for.
    pub fn cron_job_id(&self) -> Option<&str> {
        Some(&self.cron()?.cron_job_id)
    }

    /// The trigger half of [`Session::can_host_background_jobs`]. Lives here
    /// so the tool layer can ask the same question without a `Session`: a
    /// scope only ever sees a `TriggerSource`, and a second hand-written
    /// spelling of this is how the `on_timeout` descriptions came to promise
    /// a card's run something the runtime then refused it.
    ///
    /// The lineage half — a subagent's turn ends with the child — stays on
    /// [`Session`], which is the only place that knows it.
    pub fn can_host_background_jobs(&self) -> bool {
        match self {
            Self::User | Self::SuperAgentWork { .. } => true,
            Self::Cron(_) => self.is_cron_conversation(),
            Self::Issue(_) | Self::SuperAgentSession => false,
        }
    }

    /// Whether this session may hold an LLM pin of its own, outranking the
    /// pin on the agent it is bound to.
    ///
    /// A conversation may: the model picker in its header is the operator
    /// saying "this thread, this model". A card's run session may not. It is
    /// minted per (issue, agent) and reused by every later run of that agent
    /// on that card, so a pin left on it would outlive the run that set it
    /// and silently outrank every later edit of the agent's own profile —
    /// leaving the board's roster showing a model the runs are not on. A run
    /// follows its agent's current profile, and the door that writes a
    /// session pin refuses one here rather than storing a pin nothing reads.
    pub fn can_pin_its_own_llm(&self) -> bool {
        match self {
            TriggerSource::User | TriggerSource::Cron(_) => true,
            Self::Issue(_) | Self::SuperAgentWork { .. } | Self::SuperAgentSession => false,
        }
    }

    /// The issue this session works on, if it is an issue session.
    pub fn issue(&self) -> Option<&IssueTrigger> {
        match self {
            Self::Issue(issue) => Some(issue),
            Self::User | Self::Cron(_) | Self::SuperAgentSession | Self::SuperAgentWork { .. } => {
                None
            }
        }
    }

    /// Whether this is an issue run session. It is never listed in the chat
    /// surface, pushed, or fed to the dream pass: its transcript belongs to
    /// the issue.
    pub fn is_issue_session(&self) -> bool {
        self.issue().is_some()
    }

    /// The conversation that created this session's cron job, if any. Used
    /// for chained-creation origin inheritance (a `CronCreate` run inside a
    /// fire) and as the delivery target of a one-shot fire's result.
    pub fn cron_origin_session_id(&self) -> Option<&SessionId> {
        self.cron()?.origin_session_id.as_ref()
    }

    /// True for a cron fire session that is a first-class conversation
    /// (recurring fires). Chat-list filtering and the push allowlist key off
    /// this: a cron session that is *not* a conversation stays invisible.
    pub fn is_cron_conversation(&self) -> bool {
        self.cron().is_some_and(|cron| cron.conversation)
    }

    /// One-shot workspaces and historical fires have no conversation of their own.
    pub fn is_private_cron_session(&self) -> bool {
        self.cron().is_some_and(|cron| !cron.conversation)
    }

    /// The job's title as it stood when this fire was minted — the fallback
    /// label for a cron group whose job has since been deleted. Prefer the
    /// job's live title when the job still exists.
    pub fn cron_job_title(&self) -> Option<&str> {
        self.cron()?.job_title.as_deref()
    }
}

/// Discriminator for `TriggerSource`, also recorded on each `Turn` as its
/// `origin` (the owning session's root trigger). `Spawned` has no
/// `TriggerSource` counterpart — a spawned session inherits its parent's
/// trigger — but it is a valid turn origin, since a subagent session's
/// root is itself `Spawned`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerKind {
    User,
    Cron,
    Spawned,
    /// Work on a project board. See docs/todo/kanban.md.
    Issue,
    SuperAgentSession,
    SuperAgentWork,
}

impl TriggerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Cron => "cron",
            Self::Spawned => "spawned",
            Self::Issue => "issue",
            Self::SuperAgentSession => "super_agent_session",
            Self::SuperAgentWork => "super_agent_work",
        }
    }
}

/// Direct parent relationship for sessions spawned from another session.
///
/// `parent_session_id` + `parent_turn_id` together pin the **exact moment**
/// in the parent's lifeline that the spawn happened. `kind` distinguishes
/// the two semantically distinct spawn paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lineage {
    pub parent_session_id: SessionId,
    pub parent_turn_id: TurnId,
    /// The parent's `SpanId` that birthed this session. For
    /// `Subagent`, this is the parent's `ToolCall(spawn_subagent)`
    /// span — disambiguates sibling subagents from the same turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<crate::ids::SpanId>,
    pub kind: LineageKind,
}

/// How this session was spawned from its parent.
///
/// `Subagent`: the parent agent invoked the spawn-subagent tool inside an
/// LLM iteration; the parent waits synchronously for the child to finish
/// (cancellation propagates down via the cancellation-token tree).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LineageKind {
    Subagent,
}

/// A persisted conversation session — the root container of one trace
/// tree (Turn → Step → Span). Trigger and lineage are **orthogonal**:
/// trigger names the business source of work, lineage names the parent
/// session relationship.
///
/// The conversation transcript itself lives in the `baybo-context`
/// `ContextManager` for the actor handling this session. `Session`
/// holds only metadata: identifiers, ownership, lineage, soul binding.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: SessionId,
    pub user: User,
    pub channel: ChannelType,
    pub created_at: DateTime<Utc>,
    pub last_active: DateTime<Utc>,
    pub state: SessionState,

    /// Topmost ancestor in the lineage chain. Equal to `id` for
    /// root sessions; otherwise points to the ultimate parent. Lets
    /// "all work descended from session X" queries hit one row.
    pub root_session_id: SessionId,

    /// What started this session. A spawned session inherits its
    /// trigger from its root.
    pub trigger: TriggerSource,

    /// Direct parent relationship, present iff this session was spawned
    /// from another (subagent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage: Option<Lineage>,

    /// User-facing "hide from my list" flag. Set via the chat admin
    /// `DELETE /v1/chat/sessions/:id` endpoint, which intentionally
    /// does not remove the row — agent state, transcript, and
    /// channel-token all stay live. The chat list endpoint filters
    /// `hidden = true` out; `baybo_store::SessionStore::list_all`
    /// does not, so admin / trace browsers continue to see hidden
    /// sessions.
    #[serde(default)]
    pub hidden: bool,

    /// User-facing "pin to top" flag for the chat list. Set via the
    /// chat admin `PUT /v1/chat/sessions/:id/pin` endpoint. The chat
    /// list surfaces pinned sessions in their own block above the rest;
    /// it changes presentation only — the row is otherwise an ordinary
    /// session.
    #[serde(default)]
    pub pinned: bool,

    /// User-facing "archived" flag for the chat list. Set via the chat
    /// admin `PUT /v1/chat/sessions/:id/archive` endpoint. Presentation
    /// only — clients group archived rows into their own view; the list
    /// endpoint does NOT filter on it and new activity does not clear
    /// it.
    #[serde(default)]
    pub archived: bool,

    /// Which user-created folder this session is filed under in the chat
    /// list (`None` = uncategorized). Set via the chat admin
    /// `PUT /v1/chat/sessions/:id/folder` endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<crate::FolderId>,

    /// Conversation title — generated on the first user turn, and editable by
    /// the user from a chat client thereafter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// Upper bound on a conversation title, in Unicode scalars. Single source of
/// truth for every site that produces one: the auto-titler's sanitizer caps
/// the model's output here, and the rename endpoint rejects anything longer,
/// so both writers land the same shape.
pub const MAX_SESSION_TITLE_LEN: usize = 80;

impl Session {
    /// Identity shared by a stored session and the actor allowed to update it.
    pub fn same_binding(&self, other: &Self) -> bool {
        self.id == other.id
            && self.trigger == other.trigger
            && self.user.id == other.user.id
            && self.user.channel == other.user.channel
            && self.channel == other.channel
            && self.root_session_id == other.root_session_id
            && self.lineage == other.lineage
            && self.state.agent_id == other.state.agent_id
            && self.state.agent_framework == other.state.agent_framework
    }

    pub fn is_super_agent_session_for(&self, owner: &str) -> bool {
        self.trigger.is_super_agent_session()
            && self.id == self.root_session_id
            && self.lineage.is_none()
            && self.channel == ChannelType::owner()
            && self.user.channel == self.channel
            && !owner.trim().is_empty()
            && self.user.id == owner
    }

    /// The parent link, root and inherited business trigger must all agree.
    pub fn is_direct_child_of(&self, parent: &Session) -> bool {
        self.id != parent.id
            && self
                .lineage
                .as_ref()
                .is_some_and(|link| link.parent_session_id == parent.id)
            && self.root_session_id == parent.root_session_id
            && self.trigger == parent.trigger
    }

    /// Whether this session can receive results from detached subagents
    /// and `Bash` commands. Work permissions can further restrict these tools.
    ///
    /// Top-level user sessions and recurring cron conversations can receive
    /// a follow-up notification turn through their registered actor (see
    /// [`BackgroundNotificationState::cron_report_handles`]). A Worker root
    /// collects results in the same Turn before submitting its report.
    /// Subagent sessions cannot host jobs, even with a Worker trigger.
    ///
    /// This session property stays fixed across turns so the tool schemas
    /// and prompt-cache prefix can stay stable.
    pub fn can_host_background_jobs(&self) -> bool {
        self.trigger.can_host_background_jobs()
            && match &self.lineage {
                None => true,
                Some(l) => !matches!(l.kind, LineageKind::Subagent),
            }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionState {
    /// Tool resources the user has granted permanent approval for in this
    /// session. Populated on each `ApproveAlways` decision by the approval
    /// gate; persisted with the session so restored sessions remember the
    /// grants. See `baybo_model::approval` for matching semantics.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approved_resources: Vec<ApprovedResource>,

    /// Durable state for the complete background-notification pipeline:
    /// collecting terminal turn results, waiting on grouped barriers, and
    /// actively delivering one transcript-backed notification turn.
    ///
    /// The cron recovery query reads `state.cron_report_awaited` directly.
    #[serde(default, flatten)]
    pub background_notifications: BackgroundNotificationState,

    /// Which backend created this subagent session, plus (for
    /// External) the agent's `workspace_dir` and `resume_key`.
    /// `None` for non-subagent sessions (top-level user, cron) and
    /// for pre-tag subagent rows.
    ///
    /// Decoded leniently: a tag this build can't parse — a row written
    /// by a build whose `ExternalAgentKind` had a variant since retired
    /// (e.g. `gemini`) — degrades to `None`, the same state a pre-tag
    /// row already has. Strict decoding would fail the whole `Session`,
    /// which means the row is dropped from listings and `get()` errors:
    /// a user-facing conversation and its transcript would effectively
    /// disappear, which CLAUDE.md forbids. Degrading costs only resume
    /// (an untagged session is refused with "spawn fresh").
    #[serde(
        default,
        deserialize_with = "lenient_subagent_backend",
        skip_serializing_if = "Option::is_none"
    )]
    pub subagent_backend: Option<crate::SubagentBackendTag>,

    /// `subagent_type` (profile name) this subagent session was spawned
    /// with, pinned at genesis. Lets a `resume_session_id` call reject a
    /// profile swap — resuming a `planner` child as `general-purpose`
    /// would run a different profile's prompt/contract over the existing
    /// transcript. `None` for non-subagent sessions and pre-pin rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_type: Option<String>,

    /// The only tools this subagent session is offered, from its profile's
    /// `tools:` list and pinned here at genesis like `subagent_type` — so the
    /// list a session runs with cannot move when the profile file does, and
    /// the tool block stays byte-stable for the prompt cache. `None` for a
    /// session that is not a subagent, and for a profile that named none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_allowlist: Option<Vec<String>>,

    /// Per-session LLM pin: the `baybo.json` entry name this session's
    /// turns should resolve against, overriding `default-llm`. `None`
    /// (the default) means "follow the pool default", so a session that
    /// was never switched tracks global `default-llm` changes. Set via
    /// the chat `PUT /v1/chat/sessions/{id}/model` endpoint and read by
    /// the actor spawner (`Router::handle_incoming`) as the loop's
    /// `initial_llm`; a live actor is re-pinned in place via
    /// `AgentMessage::SetModel`. A stranded name (entry later removed)
    /// degrades safely — `LlmClientPool::resolve` falls back to the
    /// default with a warn.
    ///
    /// This field and its two siblings belong to a **conversation**: a
    /// session [`TriggerSource::can_pin_its_own_llm`] says no to (a card's
    /// run) is refused at that endpoint and skipped at spawn, so a value
    /// left on such a row by an older build is inert.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_llm: Option<LlmEntryName>,

    /// Per-session MODEL pin WITHIN [`Self::last_llm`]'s entry: a specific id
    /// from that entry's `[model] + model_list`. `None` (the default)
    /// means "use the entry's default `model`", so an entry that offers only
    /// one model never needs this set. Sibling to `last_llm` rather than a
    /// change to it: the resolution stays entry-first, and old sessions (no
    /// key) keep resolving to the entry default. Set alongside `last_llm` via
    /// `PUT /v1/chat/sessions/{id}/model`; a stranded model (not among the
    /// entry's candidates) degrades to the entry default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_model: Option<String>,

    /// Per-session reasoning-effort pin
    /// (`none`/`minimal`/`low`/`medium`/`high`/`xhigh`), or `None` to use the
    /// entry's configured default. Sibling to `last_llm`/`last_model`; the
    /// agent loop carries it onto every `ChatRequest` so the chat header's
    /// thinking level is per-session. Consumed only by openai-subscription.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_effort: Option<String>,

    /// The agent profile this session's work belongs to: its soul, its skill
    /// overlay, and its memory partition. `None` — every pre-binding row, plus
    /// channel and TUI sessions — reads as the built-in, so
    /// [`Self::agent_id_or_builtin`] is the only correct way to consume it.
    ///
    /// Seeded by the session-creation INSERT and never written again: a
    /// mid-thread swap would split the memory partition and leave two personas'
    /// output in one transcript with no marker. Sessions whose work originates
    /// inside a bound one (subagent children, cron fires) copy the value at
    /// their own creation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<AgentProfileId>,

    /// Snapshot of the bound profile's framework at creation — deliberately
    /// not re-read from the row, because a transcript written by baybo's agent
    /// loop cannot be served by an external CLI that has never seen it.
    /// Editing a profile's framework only affects new sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_framework: Option<AgentFramework>,

    /// Reserved extension fields for plugins and experiments.
    #[serde(default)]
    pub extra: HashMap<String, Value>,
}

impl SessionState {
    /// The agent this session runs as, resolving the unbound case to the
    /// built-in profile. Consumers must never read [`Self::agent_id`]
    /// directly: `None` is not "no agent", it is the built-in, whose id is
    /// also the memory partition every pre-binding memory was written under.
    pub fn agent_id_or_builtin(&self) -> AgentProfileId {
        self.agent_id
            .clone()
            .unwrap_or_else(AgentProfileId::builtin)
    }
}

/// Decode `subagent_backend` without ever failing the enclosing
/// `Session`. See the field's docstring for why a stricter decode is
/// not an option here.
///
/// Buffering through `Value` first is what makes the fallback possible:
/// a failed `from_value` leaves the outer deserializer's position
/// untouched, so `None` is a safe answer. This is JSON-only, which
/// matches how sessions are actually persisted (`sessions.data`).
fn lenient_subagent_backend<'de, D>(de: D) -> Result<Option<crate::SubagentBackendTag>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<Value>::deserialize(de)?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    match serde_json::from_value::<crate::SubagentBackendTag>(raw) {
        Ok(tag) => Ok(Some(tag)),
        Err(e) => {
            tracing::warn!(
                error = %e,
                "unreadable session subagent_backend tag; treating the session as untagged \
                 (its transcript is unaffected, but it cannot be resumed as a subagent)",
            );
            Ok(None)
        }
    }
}

/// The complete durable state of background-result notification delivery.
///
/// `buffered_results` and `active_delivery` are different pipeline stages,
/// not alternatives: while one batch is waiting for a proactive delivery
/// retry, newly finished turns continue accumulating in the buffer for the
/// next batch.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BackgroundNotificationState {
    /// Terminal background-turn results not yet committed to the transcript as
    /// a notification prompt. The actor merges this buffer into one turn once
    /// higher-priority mailbox work has drained.
    ///
    /// No alias for the older `pending_subagent_results` key: it used an
    /// incompatible element shape. Ignoring that retired key keeps the rest of
    /// a legacy session row hydratable.
    #[serde(
        default,
        rename = "pending_background_results",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub buffered_results: Vec<crate::spawn_protocol::PendingBackgroundResult>,

    /// Barrier cohorts for grouped subagents, keyed by the turn-namespaced
    /// group key. Ready or timed-out groups release their results into
    /// `buffered_results`.
    #[serde(
        default,
        rename = "background_groups",
        skip_serializing_if = "HashMap::is_empty"
    )]
    pub groups: HashMap<crate::CohortKey, BackgroundNotificationGroup>,

    /// The one batch whose prompt is already durable in the transcript but
    /// whose proactive reply has not yet settled. A fresh batch may remain in
    /// `buffered_results` until this delivery succeeds or degrades to passive.
    #[serde(
        default,
        rename = "pending_notification_turn",
        skip_serializing_if = "Option::is_none"
    )]
    pub active_delivery: Option<BackgroundNotificationDelivery>,

    /// Handles of the background jobs a recurring cron fire started — its own
    /// turn, and the follow-ups reporting them, which may hand over more —
    /// recorded as each of those turns ends. A notification batch carrying
    /// one of them is the fire's real report — it may be silenced with
    /// `report_nothing`, and it pushes — whereas work a user later starts by
    /// replying in the same conversation reports like any chat's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cron_report_handles: Vec<crate::BackgroundHandle>,

    /// The subset of [`Self::cron_report_handles`] whose result has not
    /// arrived yet. A job's in-flight record is process-local, so this is the
    /// only durable trace that a fire still owes a report: a restart that
    /// kills the job leaves its handle here, and the next boot says so in the
    /// conversation instead of leaving "results will follow" unanswered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cron_report_awaited: Vec<crate::BackgroundHandle>,
}

impl BackgroundNotificationState {
    /// Whether a batch settling `handle_ids` reports only work the cron fire
    /// started (see [`Self::cron_report_handles`]). A batch that also carries work a
    /// user started reports like any chat's: treating it as the fire's would
    /// let `report_nothing` silence the user's own result.
    pub fn is_cron_report(&self, handle_ids: &[crate::BackgroundHandle]) -> bool {
        !handle_ids.is_empty()
            && handle_ids
                .iter()
                .all(|id| self.cron_report_handles.contains(id))
    }

    /// Record the background jobs a recurring fire's turn handed over: their
    /// follow-up is the fire's report, and each is owed until it arrives.
    pub fn expect_cron_reports(&mut self, handles: Vec<crate::BackgroundHandle>) {
        self.cron_report_awaited.extend(handles.iter().cloned());
        self.cron_report_handles.extend(handles);
    }

    /// A job's result arrived, or the user stopped it: either way its report
    /// is no longer owed.
    pub fn settle_cron_report(&mut self, handle_id: &crate::BackgroundHandle) {
        self.cron_report_awaited.retain(|id| id != handle_id);
    }

    /// Whether a recurring fire is still owed a background report.
    pub fn awaits_cron_reports(&self) -> bool {
        !self.cron_report_awaited.is_empty()
    }

    /// Whether the actor must stay on its notification timer path.
    pub fn has_work(&self) -> bool {
        !self.buffered_results.is_empty()
            || !self.groups.is_empty()
            || self.active_delivery.is_some()
    }

    /// Whether a terminal result is already owned by any pipeline stage.
    pub fn knows_handle(&self, handle_id: &crate::BackgroundHandle) -> bool {
        self.buffered_results
            .iter()
            .any(|result| &result.handle_id == handle_id)
            || self.groups.values().any(|group| {
                group
                    .results
                    .iter()
                    .any(|result| &result.handle_id == handle_id)
            })
            || self
                .active_delivery
                .as_ref()
                .is_some_and(|delivery| delivery.handle_ids.contains(handle_id))
    }

    /// Count one successfully dispatched member in a turn-namespaced barrier
    /// cohort. The completion path uses the same key constructor when routing
    /// the member back into this aggregate.
    pub fn register_group_member(&mut self, turn_id: TurnId, group: &crate::BackgroundGroupName) {
        self.groups
            .entry(crate::CohortKey::new(turn_id, group))
            .or_default()
            .expected += 1;
    }
}

/// Retry ledger for the one background-notification batch whose prompt is
/// already in the transcript. It is self-sufficient: `content` freezes the
/// prompt so a compaction-invalidated ordinal can be repaired without reading
/// and reconstructing the original result batch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackgroundNotificationDelivery {
    /// Handles owned by this delivery. Besides making the batch auditable,
    /// they keep a re-published terminal event from entering the next buffer
    /// while this batch is awaiting retry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub handle_ids: Vec<crate::BackgroundHandle>,
    /// Task labels this batch carries, in prompt order — the audit counterpart
    /// to `handle_ids`. A handle never appears in user-facing prose, so it
    /// cannot answer "did the analysed report account for every result this
    /// delivery settles"; the labels let the framing require and audit one
    /// numbered verbatim heading per result.
    /// Absent on ledgers written before the audit existed: such a batch still
    /// delivers, it just cannot be audited.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub result_labels: Vec<String>,
    /// The framed notification prompt, exactly as persisted.
    pub content: Vec<crate::ContentBlock>,
    /// `session_messages` ordinal of the persisted prompt row. Dangles after
    /// any compaction (compaction supersedes every active row and re-inserts
    /// at fresh ordinals), which the retry path detects and repairs by
    /// re-appending from `content`.
    pub prompt_ordinal: i64,
    /// Failed delivery attempts so far. At the actor's attempt cap the
    /// ledger clears and delivery degrades to passive.
    #[serde(default, rename = "attempts")]
    pub failed_attempts: u32,
}

/// A barrier cohort of grouped subagents. Members' results accumulate in
/// `results` until the group is complete (`sealed` and `results.len() ==
/// expected`) or its timeout elapses, then release into the notification
/// buffer as one merged notification.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BackgroundNotificationGroup {
    /// Member count the dispatching turn issued. The agent loop bumps it
    /// per grouped `spawn_subagent` call; the barrier fires when
    /// `results.len()` reaches it (and the group is sealed).
    pub expected: usize,
    /// Sealed at the end of the dispatching turn — membership is then
    /// final, so the barrier may fire.
    #[serde(default)]
    pub sealed: bool,
    /// Seal time, for the group timeout. `None` until sealed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Held results for members that have reached a terminal state.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub results: Vec<crate::spawn_protocol::PendingBackgroundResult>,
}

impl BackgroundNotificationGroup {
    /// Whether the cohort may fire: sealed, and either every member has a
    /// result (complete) or the group timeout has elapsed since sealing.
    pub fn is_ready(&self, now: chrono::DateTime<chrono::Utc>, timeout: chrono::Duration) -> bool {
        self.sealed
            && (self.results.len() >= self.expected
                || self.sealed_at.is_some_and(|t| now - t >= timeout))
    }

    /// Whether a firing cohort is partial — it timed out before every
    /// member finished, so the stragglers will deliver individually.
    pub fn is_partial(&self) -> bool {
        self.results.len() < self.expected
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(expected: usize, sealed: bool, results: usize) -> BackgroundNotificationGroup {
        BackgroundNotificationGroup {
            expected,
            sealed,
            sealed_at: sealed.then(chrono::Utc::now),
            results: (0..results)
                .map(|i| {
                    crate::spawn_protocol::PendingBackgroundResult::subagent(
                        format!("h{i}"),
                        "explorer",
                        "t",
                        SessionId::from("c"),
                        "r",
                        crate::SubagentExitStatus::Completed,
                    )
                })
                .collect(),
        }
    }

    #[test]
    fn group_not_ready_until_sealed_and_complete() {
        let now = chrono::Utc::now();
        let t = chrono::Duration::minutes(30);
        // Unsealed: never ready even if all results are in.
        assert!(!group(2, false, 2).is_ready(now, t));
        // Sealed but incomplete (1/2): not ready, and would fire partial.
        let partial = group(2, true, 1);
        assert!(!partial.is_ready(now, t));
        assert!(partial.is_partial());
        // Sealed and complete (2/2): ready, not partial.
        let complete = group(2, true, 2);
        assert!(complete.is_ready(now, t));
        assert!(!complete.is_partial());
    }

    fn name(raw: &str) -> crate::BackgroundGroupName {
        crate::BackgroundGroupName::parse(raw).unwrap()
    }

    #[test]
    fn cohort_key_namespaces_group_by_turn() {
        let j1 = TurnId::new();
        let j2 = TurnId::new();
        // Deterministic per (turn, name): same inputs → same key.
        assert_eq!(
            crate::CohortKey::new(j1, &name("g")),
            crate::CohortKey::new(j1, &name("g"))
        );
        // Reusing a name in a different turn yields a distinct cohort — the
        // property that stops a later turn from extending a prior cohort.
        assert_ne!(
            crate::CohortKey::new(j1, &name("g")),
            crate::CohortKey::new(j2, &name("g"))
        );
        // Distinct names within one turn stay distinct.
        assert_ne!(
            crate::CohortKey::new(j1, &name("a")),
            crate::CohortKey::new(j1, &name("b"))
        );
    }

    #[test]
    fn group_registration_counts_members_per_turn() {
        let first_turn = TurnId::new();
        let second_turn = TurnId::new();
        let mut notifications = BackgroundNotificationState::default();

        notifications.register_group_member(first_turn, &name("research"));
        notifications.register_group_member(first_turn, &name("research"));
        notifications.register_group_member(second_turn, &name("research"));

        assert_eq!(notifications.groups.len(), 2);
        assert_eq!(
            notifications
                .groups
                .get(&crate::CohortKey::new(first_turn, &name("research")))
                .map(|group| group.expected),
            Some(2)
        );
    }

    #[test]
    fn old_pending_subagent_results_field_is_ignored_not_fatal() {
        // A row persisted by the previous binary carried the OLD element shape
        // under the OLD field name `pending_subagent_results`. The new type
        // can't deserialize those, so the field must be *ignored* (no serde
        // alias) — the row still loads, dropping only the transient buffer.
        let old = r#"{
            "pending_subagent_results": [
                {"handle_id":"bg-1","subagent_type":"explorer","task_summary":"t",
                 "child_session_id":"c","final_text":"r","status":{"kind":"completed"}}
            ]
        }"#;
        let state: SessionState =
            serde_json::from_str(old).expect("an old-shape row must still deserialize");
        assert!(
            state.background_notifications.buffered_results.is_empty(),
            "the old buffer is dropped, not mis-migrated"
        );
    }

    /// The old cron delivery cache is dropped, not bridged. On the first boot
    /// of the new binary, an execution that was delivered under the old cache
    /// but whose ledger stamp was lost to a crash can re-deliver once (its
    /// historical transcript row predates the `source_event_id` column, so the
    /// idempotent append can't recognise it). That one-time upgrade duplicate
    /// is accepted — steady state is exactly-once via the unique key. Hydration
    /// itself must never break on the retired key.
    #[test]
    fn legacy_delivered_cron_executions_field_is_ignored() {
        let state: SessionState = serde_json::from_str(
            r#"{
                "delivered_cron_executions": ["execution-1"]
            }"#,
        )
        .expect("legacy cron delivery cache must not break session hydration");

        let current = serde_json::to_value(state).expect("serialize current session state");
        assert!(current.get("delivered_cron_executions").is_none());
    }

    #[test]
    fn background_notification_aggregate_preserves_flat_session_json() {
        let result = crate::spawn_protocol::PendingBackgroundResult::subagent(
            "bg-1",
            "explorer",
            "inspect",
            SessionId::from("child-1"),
            "done",
            crate::SubagentExitStatus::Completed,
        );
        let mut state = SessionState::default();
        state.background_notifications.buffered_results.push(result);
        let cohort = crate::CohortKey::new(TurnId::new(), &name("research"));
        state.background_notifications.groups.insert(
            cohort.clone(),
            BackgroundNotificationGroup {
                expected: 2,
                ..BackgroundNotificationGroup::default()
            },
        );
        state.background_notifications.active_delivery = Some(BackgroundNotificationDelivery {
            handle_ids: vec!["bg-active".into()],
            result_labels: vec!["summarise the ledger".into()],
            content: vec![crate::ContentBlock::Text("report".into())],
            prompt_ordinal: 7,
            failed_attempts: 2,
        });

        let json = serde_json::to_value(&state).expect("serialize session state");
        assert!(json.get("background_notifications").is_none());
        assert!(json.get("pending_background_results").is_some());
        assert!(json.get("background_groups").is_some());
        assert!(json.get("pending_notification_turn").is_some());

        let mut legacy_json = json.clone();
        let legacy_delivery = legacy_json
            .get_mut("pending_notification_turn")
            .and_then(Value::as_object_mut)
            .expect("serialized delivery object");
        legacy_delivery.remove("handle_ids");
        legacy_delivery.remove("result_labels");

        let restored: SessionState =
            serde_json::from_value(legacy_json).expect("deserialize flat legacy-compatible state");
        assert_eq!(
            restored
                .background_notifications
                .buffered_results
                .first()
                .map(|result| result.handle_id.as_str()),
            Some("bg-1")
        );
        assert_eq!(
            restored
                .background_notifications
                .groups
                .get(&cohort)
                .map(|group| group.expected),
            Some(2)
        );
        let delivery = restored
            .background_notifications
            .active_delivery
            .expect("active delivery");
        assert_eq!(delivery.failed_attempts, 2);
        assert!(
            delivery.handle_ids.is_empty(),
            "legacy ledgers predate cross-stage handle dedup"
        );
        assert!(
            delivery.result_labels.is_empty(),
            "legacy ledgers predate the coverage audit"
        );

        let current: SessionState =
            serde_json::from_value(json).expect("deserialize current flat state");
        assert_eq!(
            current
                .background_notifications
                .active_delivery
                .expect("current active delivery")
                .handle_ids,
            ["bg-active"]
        );
    }

    #[test]
    fn active_delivery_participates_in_handle_dedup() {
        let notifications = BackgroundNotificationState {
            active_delivery: Some(BackgroundNotificationDelivery {
                handle_ids: vec!["bg-active".into()],
                result_labels: Vec::new(),
                content: vec![],
                prompt_ordinal: 1,
                failed_attempts: 0,
            }),
            ..BackgroundNotificationState::default()
        };

        assert!(notifications.knows_handle(&"bg-active".into()));
        assert!(!notifications.knows_handle(&"bg-other".into()));
    }

    #[test]
    fn group_times_out_into_partial_fire() {
        // Sealed long ago, still incomplete → ready (timed out) + partial.
        let mut g = group(3, true, 1);
        g.sealed_at = Some(chrono::Utc::now() - chrono::Duration::minutes(31));
        assert!(g.is_ready(chrono::Utc::now(), chrono::Duration::minutes(30)));
        assert!(g.is_partial());
    }

    #[test]
    fn channel_type_tui_round_trip() {
        let s = serde_json::to_string(&ChannelType::tui()).unwrap();
        assert_eq!(s, "\"tui\"");
        let back: ChannelType = serde_json::from_str(&s).unwrap();
        assert_eq!(back, ChannelType::tui());
    }

    #[test]
    fn channel_type_open_string_round_trip() {
        let ct = ChannelType::from("slack");
        let s = serde_json::to_string(&ct).unwrap();
        assert_eq!(s, "\"slack\"");
        let back: ChannelType = serde_json::from_str(&s).unwrap();
        assert_eq!(back, ct);
    }

    #[test]
    fn trigger_source_user_round_trip() {
        let t = TriggerSource::User;
        let s = serde_json::to_string(&t).unwrap();
        assert_eq!(s, "{\"kind\":\"user\"}");
        let back: TriggerSource = serde_json::from_str(&s).unwrap();
        assert_eq!(back, t);
        assert_eq!(back.kind(), TriggerKind::User);
    }

    #[test]
    fn super_agent_session_trigger_and_origin_share_the_same_wire_name() {
        let trigger = TriggerSource::SuperAgentSession;
        let kind = trigger.kind();
        assert_eq!(kind, TriggerKind::SuperAgentSession);
        assert_eq!(kind.as_str(), "super_agent_session");
        let wire = serde_json::json!({ "kind": kind.as_str() });
        assert_eq!(serde_json::to_value(&trigger).unwrap(), wire);
        assert_eq!(serde_json::to_value(kind).unwrap(), wire["kind"]);
        assert_eq!(
            serde_json::from_value::<TriggerSource>(wire).unwrap(),
            trigger
        );
    }

    #[test]
    fn trigger_source_cron_round_trip() {
        let t = TriggerSource::Cron(CronTrigger {
            cron_job_id: "cron-1".into(),
            origin_session_id: Some(SessionId::from("sess-origin")),
            conversation: true,
            job_title: Some("Morning brief".into()),
            project_id: None,
        });
        let s = serde_json::to_string(&t).unwrap();
        let back: TriggerSource = serde_json::from_str(&s).unwrap();
        assert_eq!(back, t);
        assert_eq!(back.kind(), TriggerKind::Cron);
        assert_eq!(
            serde_json::to_value(&back).unwrap(),
            serde_json::json!({
                "kind": "cron",
                "cron_job_id": "cron-1",
                "origin_session_id": "sess-origin",
                "conversation": true,
                "job_title": "Morning brief"
            })
        );
        assert_eq!(back.cron_job_id(), Some("cron-1"));
        assert_eq!(
            back.cron_origin_session_id().map(|s| s.as_str()),
            Some("sess-origin")
        );
        assert!(back.is_cron_conversation());
        assert!(back.is_chat_conversation());
        assert!(!back.is_private_cron_session());
        assert_eq!(back.cron_job_title(), Some("Morning brief"));
    }

    /// The snapshot is a tombstone, not a source of truth — it must survive a
    /// round-trip through the `sessions.data` blob so a group whose turn has
    /// been deleted keeps its name.
    #[test]
    fn cron_job_title_snapshot_survives_a_blob_round_trip() {
        let t = TriggerSource::Cron(CronTrigger {
            cron_job_id: "cron-1".into(),
            origin_session_id: None,
            conversation: true,
            job_title: Some("每日晨报".into()),
            project_id: None,
        });
        let back: TriggerSource =
            serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
        assert_eq!(back.cron_job_title(), Some("每日晨报"));
    }

    #[test]
    fn every_accessor_answers_for_every_trigger() {
        let project_id = crate::ProjectId::generate();
        let cron = TriggerSource::Cron(CronTrigger {
            cron_job_id: "cron-1".into(),
            origin_session_id: None,
            conversation: false,
            job_title: None,
            project_id: Some(project_id.clone()),
        });
        let work_id = crate::WorkId::new();
        let worker = TriggerSource::SuperAgentWork { work_id };
        assert_eq!(worker.work_id(), Some(work_id));
        assert!(!worker.is_chat_conversation());
        assert!(!cron.is_chat_conversation());
        assert!(TriggerSource::User.is_chat_conversation());
        assert_eq!(cron.project(), Some(&project_id));
        assert!(!cron.is_issue_session());
        assert!(!TriggerSource::User.is_issue_session());
        assert!(TriggerSource::User.project().is_none());
        assert!(TriggerSource::User.issue().is_none());
        assert!(!TriggerSource::User.is_cron_conversation());
        assert!(!TriggerSource::User.is_private_cron_session());
        assert_eq!(TriggerSource::User.kind(), TriggerKind::User);
    }

    #[test]
    fn issue_trigger_answers_every_accessor() {
        let project_id = crate::ProjectId::generate();
        let issue = TriggerSource::Issue(IssueTrigger {
            project_id: project_id.clone(),
            issue_id: crate::IssueId::from("issue-1"),
            number: 7,
        });
        assert!(issue.cron_job_id().is_none());
        assert!(issue.cron_origin_session_id().is_none());
        assert!(issue.cron_job_title().is_none());
        assert!(!issue.is_cron_conversation());
        assert_eq!(issue.project(), Some(&project_id));
        assert!(issue.is_issue_session());
        assert!(!issue.is_chat_conversation());
        assert_eq!(issue.issue().map(|issue| issue.number), Some(7));
    }

    #[test]
    fn lineage_subagent_round_trip() {
        let l = Lineage {
            parent_session_id: SessionId::from("cli-parent"),
            parent_turn_id: TurnId::new(),
            parent_span_id: Some(crate::ids::SpanId::new()),
            kind: LineageKind::Subagent,
        };
        let s = serde_json::to_string(&l).unwrap();
        let back: Lineage = serde_json::from_str(&s).unwrap();
        assert_eq!(back, l);
    }

    #[test]
    fn lineage_legacy_without_parent_span_id_deserialises_as_none() {
        // Round-trip a Lineage with `parent_span_id: None` (the
        // serialised form skips the field entirely thanks to
        // `skip_serializing_if`), then deserialise back. Equivalent
        // shape to any pre-`parent_span_id` row.
        let l = Lineage {
            parent_session_id: SessionId::from("p"),
            parent_turn_id: TurnId::new(),
            parent_span_id: None,
            kind: LineageKind::Subagent,
        };
        let s = serde_json::to_string(&l).unwrap();
        assert!(!s.contains("parent_span_id"));
        let back: Lineage = serde_json::from_str(&s).unwrap();
        assert!(back.parent_span_id.is_none());
        assert_eq!(back.kind, LineageKind::Subagent);
    }
    #[test]
    fn session_state_last_llm_round_trip() {
        let state = SessionState {
            last_llm: Some(LlmEntryName::from("claude-opus")),
            ..Default::default()
        };
        let s = serde_json::to_string(&state).unwrap();
        let back: SessionState = serde_json::from_str(&s).unwrap();
        assert_eq!(back.last_llm, Some(LlmEntryName::from("claude-opus")));
    }

    #[test]
    fn session_folder_id_defaults_to_none_and_skips_when_unset() {
        // A legacy session row persisted before folders existed must load
        // with `folder_id == None`, and an uncategorized session must not
        // emit the key (skip_serializing_if) so the blob stays lean.
        let json = r#"{
            "id":"s1",
            "user":{"id":"u1","name":null,"channel":"http"},
            "channel":"http",
            "created_at":"2024-01-01T00:00:00Z",
            "last_active":"2024-01-01T00:00:00Z",
            "state":{},
            "root_session_id":"s1",
            "trigger":{"kind":"user"}
        }"#;
        let sess: Session = serde_json::from_str(json).expect("legacy row without folder_id loads");
        assert_eq!(sess.folder_id, None);
        let s = serde_json::to_string(&sess).unwrap();
        assert!(
            !s.contains("folder_id"),
            "unset folder_id must not serialize: {s}"
        );
        let sess2: Session = serde_json::from_str(json).expect("legacy row without title loads");
        assert_eq!(sess2.title, None);
        assert!(!s.contains("title"), "unset title must not serialize: {s}");
    }

    #[test]
    fn session_title_round_trips() {
        let json = r#"{
            "id":"s1",
            "user":{"id":"u1","name":null,"channel":"http"},
            "channel":"http",
            "created_at":"2024-01-01T00:00:00Z",
            "last_active":"2024-01-01T00:00:00Z",
            "state":{},
            "root_session_id":"s1",
            "trigger":{"kind":"user"},
            "title":"Fix the login redirect bug"
        }"#;
        let sess: Session = serde_json::from_str(json).expect("row with title loads");
        assert_eq!(sess.title.as_deref(), Some("Fix the login redirect bug"));
        let s = serde_json::to_string(&sess).unwrap();
        let back: Session = serde_json::from_str(&s).unwrap();
        assert_eq!(back.title, sess.title);
    }

    #[test]
    fn session_state_last_llm_defaults_to_none() {
        // Legacy rows persisted before the field existed must deserialize
        // with `last_llm == None`, and an unpinned state must not emit the
        // key (skip_serializing_if) so the JSON stays lean.
        let back: SessionState = serde_json::from_str("{}").unwrap();
        assert_eq!(back.last_llm, None);
        let s = serde_json::to_string(&SessionState::default()).unwrap();
        assert!(
            !s.contains("last_llm"),
            "unset last_llm must not serialize: {s}"
        );
    }
}

#[cfg(test)]
mod subagent_backend_decode_tests {
    use super::*;

    /// A session row written by a build whose `ExternalAgentKind` had a
    /// variant this build has retired must still load. Strict decoding
    /// would fail the whole `Session`, which makes the storage layer
    /// drop the row from listings and error on `get()` — a user-facing
    /// conversation and its transcript vanishing, which CLAUDE.md
    /// forbids outright.
    #[test]
    fn retired_external_kind_degrades_to_untagged_instead_of_failing() {
        let json = r#"{
            "subagent_backend": {
                "kind": "external",
                "external_kind": "gemini",
                "workspace_dir": "w1",
                "resume_key": "rk1"
            }
        }"#;
        let state: SessionState =
            serde_json::from_str(json).expect("a retired backend kind must not fail the row");
        assert!(state.subagent_backend.is_none());
    }

    #[test]
    fn known_backend_tags_still_round_trip() {
        for (json, expected) in [
            (
                r#"{"subagent_backend":{"kind":"baybo"}}"#,
                crate::SubagentBackendTag::Baybo,
            ),
            (
                r#"{"subagent_backend":{"kind":"external","external_kind":"codex","workspace_dir":"w"}}"#,
                crate::SubagentBackendTag::External {
                    external_kind: crate::ExternalAgentKind::Codex,
                    workspace_dir: "w".into(),
                    resume_key: None,
                },
            ),
        ] {
            let state: SessionState = serde_json::from_str(json).expect("parses");
            assert_eq!(state.subagent_backend, Some(expected));
        }
    }

    #[test]
    fn absent_and_null_tags_are_both_none() {
        for json in [r#"{}"#, r#"{"subagent_backend":null}"#] {
            let state: SessionState = serde_json::from_str(json).expect("parses");
            assert!(state.subagent_backend.is_none(), "for {json}");
        }
    }
}
