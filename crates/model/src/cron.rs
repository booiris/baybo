use crate::{ChannelType, SessionId, WorkId};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CronPreflight {
    /// Bash command or script invocation. Exit 10 skips this scheduled slot.
    pub command: String,
    /// Relative to the workspace work directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    #[serde(default = "CronPreflight::default_timeout")]
    pub timeout_seconds: u64,
    /// User Vault names to inject as environment variables for this check only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secret_env: Vec<String>,
}

impl CronPreflight {
    pub const MAX_TIMEOUT_SECONDS: u64 = 60;
    pub const fn default_timeout() -> u64 {
        15
    }

    /// Serde calls this only for a present key, so explicit null clears the check.
    pub fn deserialize_patch<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> Result<Option<Option<Self>>, D::Error> {
        Option::deserialize(d).map(Some)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PreflightDecision {
    Run,
    Skip,
    Error,
    Timeout,
    Denied,
    Unavailable,
    InvalidWorkdir,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct PreflightResult {
    pub decision: PreflightDecision,
    pub duration_ms: u64,
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
}

/// Lifecycle state of a cron job row.
///
/// `Executed` is reserved for one-shot (`At`) jobs after their single
/// fire — the row is kept (not deleted) so callers and the web UI can
/// see "this fired" history. Recurring (`Cron`) jobs cycle between
/// `Enabled` and `Disabled` and never enter `Executed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CronStatus {
    Enabled,
    Disabled,
    Executed,
}

impl CronStatus {
    /// Stable wire string. Mirrors `serde(rename_all = "snake_case")` so
    /// the storage row, CLI labels, and tool output stay in lockstep
    /// without three independent match ladders that can drift.
    pub fn as_str(&self) -> &'static str {
        match self {
            CronStatus::Enabled => "enabled",
            CronStatus::Disabled => "disabled",
            CronStatus::Executed => "executed",
        }
    }
}

/// When a cron job fires.
///
/// The variant alone determines recurrence: `Cron` expressions always repeat,
/// `At` timestamps always fire exactly once and then the job self-evicts.
/// There is no separate "run mode" — a recurring single timestamp or a
/// one-shot cron expression has no sensible meaning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CronSchedule {
    /// Standard cron expression (5/6/7-field), fires on every matching tick.
    Cron { expr: String },
    /// Absolute UTC instant, fires exactly once, then the job is deleted.
    At { time: DateTime<Utc> },
}

impl CronSchedule {
    pub fn cron(expr: impl Into<String>) -> Self {
        Self::Cron { expr: expr.into() }
    }

    pub fn at(time: DateTime<Utc>) -> Self {
        Self::At { time }
    }

    /// True when the schedule fires at most once (i.e. `At`).
    pub fn is_one_shot(&self) -> bool {
        matches!(self, Self::At { .. })
    }

    /// Human-friendly single-line rendering, used by CLI/tool output where
    /// the full typed variant is not meaningful to the reader.
    pub fn display(&self) -> String {
        match self {
            Self::Cron { expr } => expr.clone(),
            Self::At { time } => time.to_rfc3339(),
        }
    }
}

/// A required, versioned destination for a job and each execution snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
pub enum CronTarget {
    #[serde(rename = "agent_v1")]
    Agent,
    #[serde(rename = "super_agent_v1")]
    SuperAgent {
        work_id: WorkId,
        schedule_revision: u64,
    },
}

impl CronTarget {
    pub fn uses_inference(&self) -> bool {
        matches!(self, Self::Agent)
    }
}

// ── CronJob ──────────────────────────────────────────────────────────

/// A persistent cron job definition.
///
/// Bound to `user_id + channel` (not `session_id`) so it survives
/// session expiration. Session is resolved dynamically at trigger time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronJob {
    pub id: String,
    pub user_id: String,
    pub channel: ChannelType,
    /// Short human name for the job, written by the model at creation
    /// (`CronCreate` requires it). Names the fire's conversation
    /// (`{title} · {M/d}`), heads a one-shot's notification, and labels the
    /// job in the CLI and admin cron page.
    pub title: String,
    /// When this job fires. See [`CronSchedule`] for the two variants.
    pub schedule: CronSchedule,
    pub target: CronTarget,
    /// Instruction for agent fires. Event-only targets can leave it empty.
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preflight: Option<CronPreflight>,
    /// IANA timezone (e.g. `"Asia/Shanghai"`, `"UTC"`) the cron expression
    /// is evaluated in. Has no effect for `At` schedules — those carry an
    /// absolute UTC instant.
    pub timezone: String,
    pub status: CronStatus,
    pub last_triggered_at: Option<DateTime<Utc>>,
    /// Pre-computed next fire time for efficient DB queries. `None` means
    /// the job is disabled or its one-shot time has passed.
    pub next_trigger_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// The board this job files work on, if it was pointed at one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<crate::ProjectId>,
    /// Session where this cron job was created (for traceability).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_session_id: Option<SessionId>,
    /// When the user moved this job to the recycle bin. `None` = live.
    ///
    /// Orthogonal to [`Self::status`]: a deleted one-shot that already fired
    /// keeps `Executed`, and restoring it restores exactly the status it had.
    /// A deleted job never fires and is hidden from every listing, but stays
    /// resolvable by id — its execution rows and the conversations they opened
    /// still name a real job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<DateTime<Utc>>,
    /// Whether the job's **cron group** — the chat-list row collapsing all of
    /// its fires (`docs/cron-groups.md`) — is pinned to the top of the list. The
    /// group is a view with no row of its own, and the job is the only object
    /// whose identity and lifetime match it, so the bit lives here.
    ///
    /// `#[serde(skip)]` is load-bearing, not a style choice: it keeps `pinned`
    /// OUT of the `cron_jobs.data` blob, exactly like `deleted_at` above. Every
    /// blob write reconstructs the row from a snapshot the caller holds —
    /// `record_fire` re-serializes it on **every fire** from the pre-fire job,
    /// and `save_if_unchanged` on an edit — so a pin stored in the blob would be
    /// clobbered by the next tick, minutes after the user set it. The bit is a
    /// flat `cron_jobs.pinned` column instead, written only by the targeted
    /// `CronStore::set_pinned` and patched onto this field on read — the same
    /// flat-column discipline `deleted_at` and `sessions.pinned` use.
    #[serde(skip)]
    pub pinned: bool,
    /// Whether this job is one the runtime seeds and owns (currently only
    /// the dream pass — see [`BuiltinCronJob`]). Such a job can be
    /// paused, resumed and rescheduled like any other, but not deleted:
    /// it is a part of the assistant with a switch in `baybo.json`, not a
    /// reminder the user typed.
    ///
    /// `#[serde(skip)]` + a flat column for exactly the reason
    /// [`Self::pinned`] documents: every blob write reconstructs the row
    /// from a caller-held snapshot, so a bit living in the blob is
    /// reverted by the next fire's `record_fire`.
    #[serde(skip)]
    pub builtin: bool,
}

/// A cron job the runtime seeds and owns, rather than one a user asked for.
///
/// Each variant is a fixed id: seeding is `INSERT OR IGNORE` against it, so
/// re-seeding is idempotent, and the router recognises its own fires by
/// resolving the id back to a variant. A built-in job pauses and reschedules
/// like any other but cannot be deleted, and its title and instruction are
/// re-asserted from the binary at boot — see `CronJob::builtin`.
///
/// Adding one is: a variant here, its title/prompt beside the scheduler's
/// seed, a boot call, and (if it needs fire-time material) an arm in the
/// router's built-in dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinCronJob {
    /// Consolidates each agent's memory tree and rebalances it against that
    /// agent's identity files. See `docs/modules/memory-builtin.md`.
    Dream,
}

impl BuiltinCronJob {
    pub const fn id(self) -> &'static str {
        match self {
            Self::Dream => "baybo-dream",
        }
    }

    /// The built-in job this id names, or `None` for an ordinary job.
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|job| job.id() == id)
    }

    pub const ALL: [Self; 1] = [Self::Dream];
}

impl CronJob {
    pub fn is_enabled(&self) -> bool {
        self.status == CronStatus::Enabled
    }

    /// True while the job sits in the recycle bin.
    pub fn is_deleted(&self) -> bool {
        self.deleted_at.is_some()
    }

    pub fn is_one_shot(&self) -> bool {
        self.schedule.is_one_shot()
    }

    /// Format a UTC instant as RFC3339 in this job's `timezone`.
    /// Falls back to UTC (with a warn log) if the stored zone string
    /// is unparseable — display must never blow up on a single bad
    /// row, since the row was already accepted at creation time.
    pub fn format_time(&self, dt: DateTime<Utc>) -> String {
        match self.timezone.parse::<Tz>() {
            Ok(tz) => dt.with_timezone(&tz).to_rfc3339(),
            Err(e) => {
                tracing::warn!(
                    job_id = %self.id,
                    timezone = %self.timezone,
                    error = %e,
                    "stored cron job has unparseable timezone; formatting as UTC",
                );
                dt.to_rfc3339()
            }
        }
    }

    /// Convenience for optional timestamps.
    pub fn format_time_opt(&self, dt: Option<DateTime<Utc>>) -> Option<String> {
        dt.map(|t| self.format_time(t))
    }

    /// Use the prompt preview when the title is blank.
    pub fn display_title(&self) -> String {
        display_title(&self.title, &self.prompt)
    }
}

/// Longest prompt prefix used as a stand-in title for a legacy (title-less)
/// cron row.
const LEGACY_TITLE_MAX_CHARS: usize = 40;

/// A job's display name: `title` when set, else a truncated `prompt` (legacy
/// rows predate the title field). Shared by every surface that names a job so
/// the fallback can't drift between the CLI, the admin page, and the fire's
/// conversation title.
pub fn display_title(title: &str, prompt: &str) -> String {
    let title = title.trim();
    if !title.is_empty() {
        return title.to_string();
    }
    let prompt = prompt.trim();
    let truncated: String = prompt.chars().take(LEGACY_TITLE_MAX_CHARS).collect();
    if prompt.chars().count() > LEGACY_TITLE_MAX_CHARS {
        format!("{truncated}…")
    } else {
        truncated
    }
}

// ── CronJobPatch ─────────────────────────────────────────────────────

/// An in-place edit of a [`CronJob`]: every field is optional, and one left
/// unset keeps the value the job already has.
///
/// Editing is what a user means by "move the reminder to 8am" or "make it say
/// something else". It is not delete-and-recreate: the job keeps its id, and
/// with it the executions it has run and the conversations they opened.
///
/// Only editable configuration is here. `status`, `next_trigger_at` and
/// `last_triggered_at` are the scheduler's, derived from the schedule — see
/// `CronScheduler::update_job`. Caller schemas decide which editable fields a
/// particular surface may populate.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CronJobPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(
        default,
        deserialize_with = "CronPreflight::deserialize_patch",
        skip_serializing_if = "Option::is_none"
    )]
    pub preflight: Option<Option<CronPreflight>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<CronSchedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
}

impl CronJobPatch {
    /// True when the patch sets nothing.
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.prompt.is_none()
            && self.preflight.is_none()
            && self.schedule.is_none()
            && self.timezone.is_none()
    }

    /// True when the patch moves the job's fire times, so `next_trigger_at` has
    /// to be recomputed. A timezone change does that on its own: the same cron
    /// expression names a different instant in a different zone.
    pub fn reschedules(&self) -> bool {
        self.schedule.is_some() || self.timezone.is_some()
    }

    /// Write the patch's fields onto `job`, leaving every unset one alone.
    pub fn apply_to(&self, job: &mut CronJob) {
        if let Some(title) = &self.title {
            job.title = title.clone();
        }
        if let Some(prompt) = &self.prompt {
            job.prompt = prompt.clone();
        }
        if let Some(preflight) = &self.preflight {
            job.preflight = preflight.clone();
        }
        if let Some(schedule) = &self.schedule {
            job.schedule = schedule.clone();
        }
        if let Some(timezone) = &self.timezone {
            job.timezone = timezone.clone();
        }
    }
}

// ── ExecutionStatus ──────────────────────────────────────────────────

/// Execution lifecycle status for crash recovery and idempotency.
///
/// `Pending` → execution recorded but trigger not yet dispatched.
/// `Dispatched` → sent to the actor channel or committed to the business
/// event log for Super Agent. Neither implies work completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStatus {
    Pending,
    Dispatched,
    /// Terminal. The preflight consumed this slot without dispatching a turn.
    Skipped,
}

// ── ExecutionOutcome ─────────────────────────────────────────────────

/// How a fire's turn ended, recorded on the execution when the fire reaches a
/// terminal job state. Drives the notification a one-shot delivers into its
/// origin conversation: every outcome notifies (a scheduled reminder that
/// silently evaporates is this feature's worst failure), only the framing
/// differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionOutcome {
    /// The turn completed with a reply — the notification carries it.
    Success,
    /// The turn completed but produced no text (tool-only or empty reply);
    /// the notification carries a fallback line instead.
    Blank,
    /// The turn failed or was cancelled; the notification says so.
    Failed,
}

impl ExecutionOutcome {
    /// Stable wire/db spelling, matching `serde(rename_all = "snake_case")`.
    pub fn as_str(&self) -> &'static str {
        match self {
            ExecutionOutcome::Success => "success",
            ExecutionOutcome::Blank => "blank",
            ExecutionOutcome::Failed => "failed",
        }
    }
}

// ── CronExecution ────────────────────────────────────────────────────

/// An immutable record of a single cron job execution — and, for one-shot
/// jobs, the durable ledger of its result's delivery into the origin
/// conversation. Preserved even after one-shot jobs are evicted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronExecution {
    pub id: String,
    pub job_id: String,
    pub user_id: String,
    pub channel: ChannelType,
    /// The job's title at fire time — snapshotted like `prompt`, so a fire's
    /// notification and conversation stay correctly named even after the job
    /// row is edited or deleted. Empty for rows predating the field (and for
    /// title-less legacy jobs); [`Self::display_title`] falls back to the
    /// prompt.
    #[serde(default)]
    pub title: String,
    /// The job's IANA timezone at fire time. Dates the conversation a recurring
    /// fire opens (`{title} · {M/d}`) in the zone the user scheduled it in.
    /// Empty for rows predating the field; consumers fall back to UTC.
    #[serde(default)]
    pub timezone: String,
    pub schedule: CronSchedule,
    pub target: CronTarget,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preflight: Option<CronPreflight>,
    /// The due slot for scheduled fires or the request time for manual fires.
    pub scheduled_fire_time: DateTime<Utc>,
    pub triggered_at: DateTime<Utc>,
    pub status: ExecutionStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preflight_result: Option<PreflightResult>,
    /// The session that originally registered the cron job (if any).
    /// Carried through to the dispatched `CronTriggerEvent` so the
    /// router can set `Lineage` / `TriggerSource` on the resulting
    /// turn — the symmetric counterpart to `create_spawned_session`'s
    /// lineage plumbing for subagents and maintenance.
    #[serde(default)]
    pub origin_session_id: Option<SessionId>,
    /// The board this fire files work on, snapshotted from the job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<crate::ProjectId>,

    // ── Delivery ledger (one-shot result → origin conversation) ──
    /// The isolated session this fire ran in. Stamped when the fire's turn
    /// reaches a terminal state; the notification's content is read from this
    /// session's reply row.
    #[serde(default)]
    pub fire_session_id: Option<SessionId>,
    /// When the fire's turn reached a terminal job state.
    #[serde(default)]
    pub completed_at: Option<DateTime<Utc>>,
    /// How the turn ended. `None` until the fire completes.
    #[serde(default)]
    pub outcome: Option<ExecutionOutcome>,
    /// `session_messages.ordinal` of the fire's reply row in
    /// `fire_session_id`, taken off the `Completed` lifecycle edge — the
    /// notification reads exactly that row (no read-after-write poll).
    #[serde(default)]
    pub reply_ordinal: Option<i64>,
    /// When this execution's delivery was **resolved**: either the result was
    /// appended to the origin conversation, or it was terminally dropped
    /// (no usable origin — see the router's fallbacks). Both are resolutions,
    /// so the boot re-drive scan (`completed_at` set, `notified_at` unset)
    /// converges instead of re-attempting a hopeless delivery on every boot.
    #[serde(default)]
    pub notified_at: Option<DateTime<Utc>>,

    /// The job's `last_triggered_at` **as of the instant before this fire
    /// advanced it** — i.e. when the previous fire happened, or `None` for
    /// a job's first ever fire.
    ///
    /// It is recorded here because it cannot be recovered later: the
    /// scheduler advances the job row *before* dispatching (so a crash can't
    /// re-fire the slot), which means anything downstream that reads
    /// `cron_jobs.last_triggered_at` sees *this* fire's stamp. Riding the
    /// execution also keeps the window correct on the boot re-dispatch path,
    /// which rebuilds the event from this row.
    ///
    /// The dream pass uses it as the "what happened since I last looked?"
    /// cursor, which is why no separate cursor is stored anywhere.
    #[serde(default)]
    pub previous_fire_at: Option<DateTime<Utc>>,
}

impl CronExecution {
    /// A freshly-recorded execution for `job`'s due slot, `Pending` (not yet
    /// dispatched) and with an empty delivery ledger — the ledger fields are
    /// stamped later, as the fire completes and its result is delivered.
    pub fn pending(
        job: &CronJob,
        scheduled_fire_time: DateTime<Utc>,
        triggered_at: DateTime<Utc>,
    ) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            job_id: job.id.clone(),
            user_id: job.user_id.clone(),
            channel: job.channel.clone(),
            title: job.title.clone(),
            timezone: job.timezone.clone(),
            project_id: job.project_id.clone(),
            schedule: job.schedule.clone(),
            target: job.target,
            prompt: job.prompt.clone(),
            preflight: job.preflight.clone(),
            preflight_result: None,
            scheduled_fire_time,
            triggered_at,
            status: ExecutionStatus::Pending,
            origin_session_id: job.origin_session_id.clone(),
            // Snapshotted as the execution is recorded, because advancing
            // the job row is about to overwrite its copy with `triggered_at`.
            previous_fire_at: job.last_triggered_at,
            fire_session_id: None,
            completed_at: None,
            outcome: None,
            reply_ordinal: None,
            notified_at: None,
        }
    }

    /// Insertion itself hands an event-only fire to its durable consumer.
    pub fn into_recorded(mut self) -> Self {
        if !self.target.uses_inference() {
            self.status = ExecutionStatus::Dispatched;
        }
        self
    }

    /// True once the fire's turn reached a terminal state but its result has
    /// not yet been delivered to (or terminally dropped by) the origin
    /// conversation — the boot re-drive's scan predicate.
    pub fn awaits_delivery(&self) -> bool {
        self.target.uses_inference() && self.completed_at.is_some() && self.notified_at.is_none()
    }

    /// True when this execution ran a one-shot job, i.e. its result belongs in
    /// the origin conversation rather than in its own.
    pub fn is_one_shot(&self) -> bool {
        self.schedule.is_one_shot()
    }

    /// Display name for the fire: the snapshotted [`Self::title`], falling
    /// back to a truncated prompt for legacy rows.
    pub fn display_title(&self) -> String {
        display_title(&self.title, &self.prompt)
    }
}

// ── PendingCronResult ────────────────────────────────────────────────

/// A finished one-shot fire, handed to the **origin** conversation's actor
/// (`AgentMessage::CronResultReady`) for zero-inference delivery: the actor
/// appends the framed result as an assistant row, dispatches it, and stamps
/// the execution's `notified_at`.
///
/// Built by the cron waiter from the fire's terminal lifecycle event, and
/// rebuilt verbatim by the boot re-drive from the persisted [`CronExecution`]
/// — so both paths deliver identical content. `execution_id` is the
/// source of the transcript row's durable idempotency key.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingCronResult {
    pub execution_id: String,
    pub cron_job_id: String,
    /// The job's display title, used in the notification header.
    pub job_title: String,
    /// Session the fire ran in; its reply row at `reply_ordinal` carries the
    /// content to deliver.
    pub fire_session_id: SessionId,
    pub reply_ordinal: Option<i64>,
    pub outcome: ExecutionOutcome,
    /// Why the fire failed, when `outcome` is [`ExecutionOutcome::Failed`].
    pub failure_reason: Option<String>,
    pub completed_at: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job_with_tz(tz: &str) -> CronJob {
        CronJob {
            target: CronTarget::Agent,
            preflight: None,
            id: "cj-fmt".to_string(),
            user_id: "u-1".to_string(),
            channel: ChannelType::tui(),
            title: "fmt job".to_string(),
            schedule: CronSchedule::cron("0 9 * * *"),
            prompt: "fmt".to_string(),
            timezone: tz.to_string(),
            status: CronStatus::Enabled,
            last_triggered_at: None,
            next_trigger_at: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            project_id: None,
            origin_session_id: None,
            deleted_at: None,
            pinned: false,
            builtin: false,
        }
    }

    #[test]
    fn format_time_renders_with_offset() {
        let dt: DateTime<Utc> = "2026-05-05T09:30:00Z".parse().unwrap();
        assert_eq!(
            job_with_tz("Asia/Shanghai").format_time(dt),
            "2026-05-05T17:30:00+08:00"
        );
    }

    #[test]
    fn format_time_falls_back_to_utc_on_bad_zone() {
        let dt: DateTime<Utc> = "2026-05-05T09:30:00Z".parse().unwrap();
        assert_eq!(
            job_with_tz("Mars/Olympus").format_time(dt),
            "2026-05-05T09:30:00+00:00"
        );
    }

    #[test]
    fn format_time_opt_passes_through_none() {
        assert!(job_with_tz("UTC").format_time_opt(None).is_none());
    }

    #[test]
    fn serde_round_trip_cron() {
        let job = CronJob {
            target: CronTarget::Agent,
            preflight: None,
            id: "cj-1".to_string(),
            user_id: "u-1".to_string(),
            channel: ChannelType::tui(),
            title: "morning news".to_string(),
            schedule: CronSchedule::cron("0 9 * * *"),
            prompt: "push news".to_string(),
            timezone: "Asia/Shanghai".to_string(),
            project_id: None,
            status: CronStatus::Enabled,
            last_triggered_at: None,
            next_trigger_at: Some(Utc::now()),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            origin_session_id: Some(SessionId::from("sess-1")),
            deleted_at: None,
            pinned: false,
            builtin: false,
        };
        let json = serde_json::to_string(&job).unwrap();
        let restored: CronJob = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.id, "cj-1");
        assert_eq!(restored.status, CronStatus::Enabled);
        assert_eq!(restored.timezone, "Asia/Shanghai");
        assert!(!restored.is_one_shot());
        assert!(restored.is_enabled());
        assert!(!restored.is_deleted());
        assert_eq!(
            restored.origin_session_id.as_ref().map(|s| s.as_str()),
            Some("sess-1"),
        );
    }

    #[test]
    fn serde_round_trip_at() {
        let fire_at = Utc::now();
        let job = CronJob {
            target: CronTarget::Agent,
            preflight: None,
            id: "cj-at".to_string(),
            user_id: "u-1".to_string(),
            channel: ChannelType::tui(),
            title: "one shot".to_string(),
            schedule: CronSchedule::at(fire_at),
            prompt: "one shot".to_string(),
            timezone: "UTC".to_string(),
            status: CronStatus::Enabled,
            last_triggered_at: None,
            next_trigger_at: Some(fire_at),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            project_id: None,
            origin_session_id: None,
            deleted_at: None,
            pinned: false,
            builtin: false,
        };
        let json = serde_json::to_string(&job).unwrap();
        let restored: CronJob = serde_json::from_str(&json).unwrap();
        assert!(restored.is_one_shot());
        match restored.schedule {
            CronSchedule::At { time } => assert_eq!(time, fire_at),
            other => panic!("expected At, got {other:?}"),
        }
    }

    #[test]
    fn deleted_at_round_trips_and_is_orthogonal_to_status() {
        let deleted_at: DateTime<Utc> = "2026-07-01T08:00:00Z".parse().unwrap();
        let mut job = job_with_tz("UTC");
        job.status = CronStatus::Executed;
        job.deleted_at = Some(deleted_at);

        let restored: CronJob =
            serde_json::from_str(&serde_json::to_string(&job).unwrap()).unwrap();
        assert!(restored.is_deleted());
        assert_eq!(restored.deleted_at, Some(deleted_at));
        assert_eq!(
            restored.status,
            CronStatus::Executed,
            "a fired one-shot keeps its status in the recycle bin"
        );
    }

    #[test]
    fn snapshots_require_an_explicit_versioned_target() {
        let mut job = job_with_tz("UTC");
        let ordinary = CronExecution::pending(&job, Utc::now(), Utc::now());
        let mut definition = serde_json::to_value(&job).unwrap();
        let mut snapshot = serde_json::to_value(&ordinary).unwrap();
        assert_eq!(definition["target"], serde_json::json!({"kind":"agent_v1"}));
        assert_eq!(snapshot["target"], definition["target"]);
        definition.as_object_mut().unwrap().remove("target");
        snapshot.as_object_mut().unwrap().remove("target");
        assert!(serde_json::from_value::<CronJob>(definition).is_err());
        assert!(serde_json::from_value::<CronExecution>(snapshot).is_err());

        let work_id = WorkId::new();
        job.target = CronTarget::SuperAgent {
            work_id,
            schedule_revision: 3,
        };
        let exec = CronExecution::pending(&job, Utc::now(), Utc::now());
        let mut snapshot = serde_json::to_value(&exec).unwrap();
        assert_eq!(
            snapshot["target"],
            serde_json::json!({
                "kind": "super_agent_v1", "work_id": work_id, "schedule_revision": 3
            })
        );
        let mut definition = serde_json::to_value(&job).unwrap();
        assert_eq!(definition["target"], snapshot["target"]);
        for invalid in [
            serde_json::Value::Null,
            serde_json::json!({"kind":"unknown"}),
            serde_json::json!({"kind":"super_agent_v1","work_id":work_id}),
            serde_json::json!({"kind":"super_agent_v2","work_id":work_id,"schedule_revision":3}),
        ] {
            definition["target"] = invalid.clone();
            snapshot["target"] = invalid;
            assert!(serde_json::from_value::<CronJob>(definition.clone()).is_err());
            assert!(serde_json::from_value::<CronExecution>(snapshot.clone()).is_err());
        }
    }

    #[test]
    fn status_serde() {
        assert_eq!(
            serde_json::to_string(&CronStatus::Enabled).unwrap(),
            "\"enabled\""
        );
        assert_eq!(
            serde_json::to_string(&CronStatus::Disabled).unwrap(),
            "\"disabled\""
        );
        assert_eq!(
            serde_json::to_string(&CronStatus::Executed).unwrap(),
            "\"executed\""
        );
    }

    #[test]
    fn schedule_display() {
        assert_eq!(CronSchedule::cron("0 9 * * *").display(), "0 9 * * *");
        let ts: DateTime<Utc> = "2026-04-17T14:25:00Z".parse().unwrap();
        assert_eq!(CronSchedule::at(ts).display(), "2026-04-17T14:25:00+00:00");
    }

    #[test]
    fn execution_serde_round_trip() {
        let mut exec = CronExecution::pending(&job_with_tz("UTC"), Utc::now(), Utc::now());
        exec.origin_session_id = Some("sess-cron".into());
        exec.fire_session_id = Some("cron-abc".into());
        exec.completed_at = Some(Utc::now());
        exec.outcome = Some(ExecutionOutcome::Success);
        exec.reply_ordinal = Some(7);

        let json = serde_json::to_string(&exec).unwrap();
        let restored: CronExecution = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.job_id, "cj-fmt");
        assert_eq!(restored.status, ExecutionStatus::Pending);
        assert_eq!(restored.outcome, Some(ExecutionOutcome::Success));
        assert_eq!(restored.reply_ordinal, Some(7));
        assert_eq!(
            restored.fire_session_id.as_ref().map(|s| s.as_str()),
            Some("cron-abc")
        );
        // Completed but never notified — the boot re-drive's scan predicate.
        assert!(restored.awaits_delivery());
    }

    #[test]
    fn execution_without_a_delivery_ledger_is_not_awaiting_delivery() {
        let json = r#"{
            "id":"ce-old","job_id":"cj-old","user_id":"u-1","channel":"tui",
            "target":{"kind":"agent_v1"},
            "schedule":{"kind":"at","time":"2025-01-01T00:00:00Z"},
            "prompt":"x",
            "scheduled_fire_time":"2025-01-01T00:00:00Z",
            "triggered_at":"2025-01-01T00:00:00Z",
            "status":"dispatched"
        }"#;
        let restored: CronExecution = serde_json::from_str(json).unwrap();
        assert!(restored.fire_session_id.is_none());
        assert!(restored.outcome.is_none());
        assert!(restored.notified_at.is_none());
        assert!(!restored.awaits_delivery());
    }

    #[test]
    fn execution_status_serde() {
        assert_eq!(
            serde_json::to_string(&ExecutionStatus::Pending).unwrap(),
            "\"pending\""
        );
        assert_eq!(
            serde_json::to_string(&ExecutionStatus::Dispatched).unwrap(),
            "\"dispatched\""
        );
        assert_eq!(
            serde_json::to_string(&ExecutionOutcome::Blank).unwrap(),
            "\"blank\""
        );
    }

    #[test]
    fn an_empty_patch_sets_nothing_and_reschedules_nothing() {
        let patch = CronJobPatch::default();
        assert!(patch.is_empty());
        assert!(!patch.reschedules());

        let mut job = job_with_tz("UTC");
        patch.apply_to(&mut job);
        assert_eq!(job.title, "fmt job");
        assert_eq!(job.prompt, "fmt");
    }

    /// A patch writes exactly the fields it carries: the rest of the job — down
    /// to its id and the schedule state the scheduler owns — is left alone.
    #[test]
    fn a_patch_leaves_every_field_it_does_not_set() {
        let mut job = job_with_tz("UTC");
        job.next_trigger_at = Some("2026-05-05T09:30:00Z".parse().unwrap());

        let patch = CronJobPatch {
            prompt: Some("summarise the standup".to_string()),
            ..Default::default()
        };
        assert!(!patch.is_empty());
        assert!(
            !patch.reschedules(),
            "a prompt edit does not move the fire times"
        );

        patch.apply_to(&mut job);
        assert_eq!(job.prompt, "summarise the standup");
        assert_eq!(job.id, "cj-fmt");
        assert_eq!(job.title, "fmt job");
        assert_eq!(job.schedule.display(), "0 9 * * *");
        assert_eq!(job.timezone, "UTC");
        assert_eq!(job.status, CronStatus::Enabled);
        assert_eq!(
            job.next_trigger_at,
            Some("2026-05-05T09:30:00Z".parse().unwrap()),
            "applying a patch is not rescheduling; that is the scheduler's call",
        );
    }

    /// A timezone change reschedules on its own — `0 9 * * *` is a different
    /// instant in Shanghai than in UTC.
    #[test]
    fn a_timezone_or_schedule_change_reschedules() {
        assert!(
            CronJobPatch {
                timezone: Some("Asia/Shanghai".to_string()),
                ..Default::default()
            }
            .reschedules()
        );
        assert!(
            CronJobPatch {
                schedule: Some(CronSchedule::cron("0 8 * * *")),
                ..Default::default()
            }
            .reschedules()
        );
    }

    /// A patch is what a client sends back over the wire, so it has to survive
    /// the trip: every field it set comes out the far side, and the fields it
    /// left alone are not serialized at all — an explicit `null` for `prompt`
    /// and an absent `prompt` both mean "leave it", but only one of them is
    /// what the type means to say.
    #[test]
    fn a_patch_round_trips_through_json() {
        let patch = CronJobPatch {
            preflight: None,
            title: Some("Evening digest".to_string()),
            prompt: Some("summarise the standup".to_string()),
            schedule: Some(CronSchedule::at("2026-07-15T08:00:00Z".parse().unwrap())),
            timezone: Some("Asia/Shanghai".to_string()),
        };

        let wire = serde_json::to_value(&patch).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({
                "title": "Evening digest",
                "prompt": "summarise the standup",
                "schedule": { "kind": "at", "time": "2026-07-15T08:00:00Z" },
                "timezone": "Asia/Shanghai",
            }),
        );

        let back: CronJobPatch = serde_json::from_value(wire).unwrap();
        assert_eq!(back.title.as_deref(), Some("Evening digest"));
        assert_eq!(back.prompt.as_deref(), Some("summarise the standup"));
        assert_eq!(back.timezone.as_deref(), Some("Asia/Shanghai"));
        assert_eq!(
            back.schedule,
            Some(CronSchedule::at("2026-07-15T08:00:00Z".parse().unwrap())),
        );
        assert!(back.reschedules());
    }

    #[test]
    fn an_unset_field_is_not_serialized() {
        let wire = serde_json::to_value(CronJobPatch {
            prompt: Some("just the prompt".to_string()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(wire, serde_json::json!({ "prompt": "just the prompt" }));
        assert_eq!(
            serde_json::to_value(CronJobPatch::default()).unwrap(),
            serde_json::json!({}),
        );
    }

    /// A body that names one field patches that one field. Reading the absent
    /// ones as `Some(default)` would blank the job's title and rewrite its
    /// schedule with an empty cron expression — a partial edit that wipes what
    /// it did not mention.
    #[test]
    fn a_body_that_names_one_field_does_not_null_out_the_others() {
        let patch: CronJobPatch = serde_json::from_str(r#"{"prompt": "new prompt"}"#).unwrap();
        assert_eq!(patch.prompt.as_deref(), Some("new prompt"));
        assert!(patch.title.is_none());
        assert!(patch.schedule.is_none());
        assert!(patch.timezone.is_none());
        assert!(!patch.is_empty());
        assert!(!patch.reschedules());

        let mut job = job_with_tz("Asia/Shanghai");
        patch.apply_to(&mut job);
        assert_eq!(job.prompt, "new prompt");
        assert_eq!(job.title, "fmt job");
        assert_eq!(job.schedule, CronSchedule::cron("0 9 * * *"));
        assert_eq!(job.timezone, "Asia/Shanghai");
    }

    /// An empty body deserializes — and is then refused by the scheduler, which
    /// is the layer that knows an edit setting nothing is a caller bug.
    #[test]
    fn an_empty_body_deserializes_to_an_empty_patch() {
        let patch: CronJobPatch = serde_json::from_str("{}").unwrap();
        assert!(patch.is_empty());
    }

    #[test]
    fn display_title_falls_back_to_truncated_prompt() {
        let mut job = job_with_tz("UTC");
        assert_eq!(job.display_title(), "fmt job");

        job.title = String::new();
        job.prompt = "short prompt".to_string();
        assert_eq!(job.display_title(), "short prompt");

        job.prompt = "x".repeat(60);
        let fallback = job.display_title();
        assert!(fallback.ends_with('…'), "{fallback}");
        assert_eq!(fallback.chars().count(), LEGACY_TITLE_MAX_CHARS + 1);
    }
}
