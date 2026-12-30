//! Turn lifecycle types and orchestration — see `docs/modules/turn.md`
//! for the design.
//!
//! Domain types (`Turn`, `TurnStatus`, `TurnInputKind`, `CancelReason`,
//! `TurnError`) and the `TurnLifecycle` orchestrator both live here; the
//! orchestrator wraps a `TurnStore` with the cancel state machine,
//! lifecycle-event bus, and `TurnId → CancellationToken` registry that the
//! in-flight execution path subscribes to.

mod cancel;
mod cancellation_registry;
mod error;
mod kind;
mod lifecycle;
mod store;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

use baybo_model::{SessionId, SpanId, TriggerKind, TurnId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub use baybo_store::{TurnRow, TurnStore};
pub use cancel::CancelReason;
pub use cancellation_registry::{TurnCancellationGuard, TurnIdle};
pub use error::TurnError;
pub use kind::{
    ContentInput, CronInput, IssueRunInput, ResumeInput, SpawnedInput, SuperAgentRunInput,
    TurnInput, TurnInputKind, TurnOutput, Verification,
};
pub use lifecycle::{TurnLifecycle, TurnLifecycleEvent, TurnPhase, TurnStart};

pub type Result<T> = std::result::Result<T, TurnError>;

// ── TurnStatus ──────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnReason {
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancellationDetails {
    pub reason: CancelReason,
    /// Spans that completed (or partially completed) before the
    /// cancel. Reserved for a future prompt-assembly preamble that
    /// surfaces them to the next turn's LLM; no consumer reads this
    /// field today.
    pub partial_artifacts: Vec<SpanId>,
}

/// Turn lifecycle status.
///
/// ```text
/// Pending → InProgress → Completed
///                    \→ Stuck { reason } → InProgress
///                                       \→ Failed { reason }
///                                       \→ Cancelled { reason, partial_artifacts }
///                    \→ Failed { reason }
///                    \→ Cancelled { reason, partial_artifacts }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TurnStatus {
    Pending,
    InProgress,
    Stuck(TurnReason),
    Cancelled(CancellationDetails),
    Failed(TurnReason),
    Completed,
}

/// Pure discriminator for `TurnStatus`. Used to express the state
/// machine without having to construct concrete variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatusKind {
    Pending,
    InProgress,
    Stuck,
    Cancelled,
    Failed,
    Completed,
}

impl TurnStatus {
    pub fn kind(&self) -> TurnStatusKind {
        match self {
            TurnStatus::Pending => TurnStatusKind::Pending,
            TurnStatus::InProgress => TurnStatusKind::InProgress,
            TurnStatus::Stuck(_) => TurnStatusKind::Stuck,
            TurnStatus::Cancelled(_) => TurnStatusKind::Cancelled,
            TurnStatus::Failed(_) => TurnStatusKind::Failed,
            TurnStatus::Completed => TurnStatusKind::Completed,
        }
    }

    pub fn is_terminal(&self) -> bool {
        self.kind().is_terminal()
    }

    pub fn needs_recovery(&self) -> bool {
        self.kind().needs_recovery()
    }
}

struct TransitionTimes {
    started_at: Option<DateTime<Utc>>,
    ended_at: Option<DateTime<Utc>>,
}

impl TurnStatusKind {
    fn require(self, expected: Self, id: TurnId) -> Result<()> {
        if self != expected {
            return Err(TurnError::InvalidTransition(format!(
                "expected {expected}, got {self} (turn {id})"
            )));
        }
        Ok(())
    }

    fn transition_times(
        self,
        id: TurnId,
        target: Self,
        has_output: bool,
        started: Option<DateTime<Utc>>,
        at: DateTime<Utc>,
    ) -> Result<TransitionTimes> {
        if !self.can_transition_to(target) {
            return Err(TurnError::InvalidTransition(format!(
                "{self} -> {target} (turn {id})"
            )));
        }
        if (target == Self::Completed) != has_output {
            return Err(TurnError::InvalidTransition(format!(
                "exactly Completed requires a final_result (turn {id})"
            )));
        }
        Ok(TransitionTimes {
            started_at: started.or((target == Self::InProgress).then_some(at)),
            ended_at: target.is_terminal().then_some(at),
        })
    }

    /// Set of statuses reachable from `self` via `Turn::transition`.
    pub fn allowed_transitions(self) -> &'static [TurnStatusKind] {
        use TurnStatusKind::*;
        match self {
            Pending => &[InProgress, Cancelled, Failed],
            InProgress => &[Completed, Stuck, Failed, Cancelled],
            Stuck => &[InProgress, Failed, Cancelled],
            Completed | Failed | Cancelled => &[],
        }
    }

    pub fn can_transition_to(self, target: TurnStatusKind) -> bool {
        self.allowed_transitions().contains(&target)
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            TurnStatusKind::Completed | TurnStatusKind::Failed | TurnStatusKind::Cancelled
        )
    }

    pub fn needs_recovery(self) -> bool {
        !self.is_terminal()
    }

    /// Snake-case wire tag, matching the serde `rename_all` on
    /// `TurnStatus`. `Display` delegates here so formatted error
    /// messages and JSON wire payloads use the same identifier — no
    /// PascalCase-in-logs / snake_case-in-JSON mismatch.
    pub fn as_snake_case(self) -> &'static str {
        match self {
            TurnStatusKind::Pending => "pending",
            TurnStatusKind::InProgress => "in_progress",
            TurnStatusKind::Stuck => "stuck",
            TurnStatusKind::Cancelled => "cancelled",
            TurnStatusKind::Failed => "failed",
            TurnStatusKind::Completed => "completed",
        }
    }
}

impl std::fmt::Display for TurnStatusKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_snake_case())
    }
}

// ── Turn ─────────────────────────────────────────────────────────────

/// One externally-triggered unit of work. Lives within a `Session` and
/// owns a chain of `Step`s (in `baybo-trace`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Turn {
    pub id: TurnId,
    pub session_id: SessionId,
    pub parent_turn_id: Option<TurnId>,

    /// The owning session's root trigger, recorded as-is at creation.
    /// Not asserted against `input` — a `/compact` turn runs inside a
    /// `User`-trigger session and records `origin = User` honestly.
    pub origin: TriggerKind,
    pub input: TurnInput,
    pub status: TurnStatus,

    /// Final contractual output. Set when the turn enters `Completed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_result: Option<TurnOutput>,

    /// Index of trace spans during this turn that emitted user-visible
    /// messages. Content lives in the trace tree, not here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub emitted_span_ids: Vec<SpanId>,

    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
}

/// Immutable input used to identify a delivery across retries.
#[derive(Debug, Clone)]
pub struct TurnSpec {
    pub session_id: SessionId,
    pub origin: TriggerKind,
    pub input: TurnInput,
    pub parent_turn_id: Option<TurnId>,
}

impl Turn {
    fn is_worker(&self) -> bool {
        self.origin == TriggerKind::SuperAgentWork
            || self.input_kind() == TurnInputKind::SuperAgentRun
    }

    /// A provider error may quote a private prompt, including on a spawned Turn.
    pub fn public_status(&self) -> TurnStatus {
        match &self.status {
            TurnStatus::Failed(_) if self.is_worker() => TurnStatus::Failed(TurnReason {
                reason: "Worker execution failed".into(),
            }),
            TurnStatus::Stuck(_) if self.is_worker() => TurnStatus::Stuck(TurnReason {
                reason: "Worker execution stalled".into(),
            }),
            status => status.clone(),
        }
    }

    pub fn into_public(mut self) -> Self {
        if self.is_worker() {
            self.status = self.public_status();
            self.final_result = None;
            match &mut self.input {
                TurnInput::Spawned(child) => child.initial_prompt.clear(),
                TurnInput::SuperAgentRun(request) => {
                    request.grant.agent = baybo_store::work::AgentGrant::redacted()
                }
                _ => {}
            }
        }
        self
    }

    pub fn matches_spec(&self, spec: &TurnSpec) -> bool {
        self.matches_identity(
            &spec.session_id,
            spec.origin,
            spec.parent_turn_id,
            &spec.input,
        )
    }

    fn matches_identity(
        &self,
        session_id: &SessionId,
        origin: TriggerKind,
        parent: Option<TurnId>,
        input: &TurnInput,
    ) -> bool {
        &self.session_id == session_id
            && self.parent_turn_id == parent
            && self.origin == origin
            && &self.input == input
    }

    pub fn issue_run_briefed_at(&self, run: &baybo_model::IssueRunId) -> Option<DateTime<Utc>> {
        match &self.input {
            TurnInput::IssueRun(input) if &input.run_id == run => Some(input.briefed_at),
            _ => None,
        }
    }

    /// Construct a fresh turn in `Pending` status. `origin` is the owning
    /// session's root trigger.
    pub fn new(
        session_id: SessionId,
        origin: TriggerKind,
        input: TurnInput,
        parent_turn_id: Option<TurnId>,
    ) -> Self {
        Self::with_id(
            TurnId::new(),
            TurnSpec {
                session_id,
                origin,
                input,
                parent_turn_id,
            },
        )
    }

    fn with_id(id: TurnId, spec: TurnSpec) -> Self {
        Self {
            id,
            session_id: spec.session_id,
            parent_turn_id: spec.parent_turn_id,
            origin: spec.origin,
            input: spec.input,
            status: TurnStatus::Pending,
            final_result: None,
            emitted_span_ids: Vec::new(),
            created_at: Utc::now(),
            started_at: None,
            ended_at: None,
        }
    }

    pub fn is_terminal(&self) -> bool {
        self.status.is_terminal()
    }

    /// Whether this turn represents a reply being produced — work a user waits
    /// on, and `/stop` can interrupt. `/compact` runs a real turn (to record
    /// compression trace/cost) but produces no reply; a cron-result delivery
    /// appends a reply the fire *already* produced, with no inference of its
    /// own, so there is nothing in flight to wait on or stop.
    ///
    /// Delegates to [`TurnInputKind::is_chat_turn`] rather than re-matching on
    /// `input`: display surfaces only ever see the projected kind, and one
    /// definition means the viewer's numbering can't disagree with `/stop`.
    pub fn is_chat_turn(&self) -> bool {
        self.input_kind().is_chat_turn()
    }

    /// What payload fed this turn — projected from `input`. Display only.
    pub fn input_kind(&self) -> TurnInputKind {
        self.input.input_kind()
    }

    /// Apply a state transition. Validates against the state machine,
    /// mutates status / timestamps / final_result, and returns the
    /// audit record.
    pub fn transition(
        &mut self,
        target: TurnStatus,
        final_result: Option<TurnOutput>,
        reason: Option<String>,
    ) -> Result<TurnTransition> {
        self.transition_at(target, final_result, reason, Utc::now())
    }

    /// Apply a state transition at an explicit point in time. Used by
    /// the boot-time recovery sweep to roll an orphaned `InProgress`
    /// turn to `Cancelled { SystemCrash }` with `ended_at` set to the
    /// last observed activity (`max(child_step.ended_at)`) rather than
    /// the boot wall-clock — the process may have crashed hours or days
    /// before the next start, and using `Utc::now()` here would make
    /// duration metrics meaningless.
    ///
    /// Live callers should keep using [`Self::transition`]; only
    /// recovery code should reach for this variant.
    pub fn transition_at(
        &mut self,
        target: TurnStatus,
        final_result: Option<TurnOutput>,
        reason: Option<String>,
        at: DateTime<Utc>,
    ) -> Result<TurnTransition> {
        let from = self.status.clone();
        let times = from.kind().transition_times(
            self.id,
            target.kind(),
            final_result.is_some(),
            self.started_at,
            at,
        )?;
        self.started_at = times.started_at;
        self.ended_at = times.ended_at;
        self.final_result = final_result;
        let to = target.clone();
        self.status = target;

        Ok(TurnTransition {
            turn_id: self.id,
            from,
            to,
            reason,
            timestamp: at,
        })
    }

    // -- Convenience transition methods --

    pub fn start(&mut self) -> Result<TurnTransition> {
        self.status
            .kind()
            .require(TurnStatusKind::Pending, self.id)?;
        self.transition(TurnStatus::InProgress, None, None)
    }

    /// Move from `InProgress` to `Completed` with the final contractual
    /// output.
    pub fn complete(&mut self, output: TurnOutput) -> Result<TurnTransition> {
        self.transition(TurnStatus::Completed, Some(output), None)
    }

    pub fn fail(&mut self, reason: impl Into<String>) -> Result<TurnTransition> {
        let reason = reason.into();
        self.transition(
            TurnStatus::Failed(TurnReason {
                reason: reason.clone(),
            }),
            None,
            Some(reason),
        )
    }

    pub fn cancel(
        &mut self,
        reason: CancelReason,
        partial_artifacts: Vec<SpanId>,
    ) -> Result<TurnTransition> {
        self.transition(
            TurnStatus::Cancelled(CancellationDetails {
                reason,
                partial_artifacts,
            }),
            None,
            None,
        )
    }

    /// Cancel at an explicit point in time. Used only by the boot-time
    /// recovery sweep — live cancels go through [`Self::cancel`].
    pub fn cancel_at(
        &mut self,
        reason: CancelReason,
        partial_artifacts: Vec<SpanId>,
        at: DateTime<Utc>,
    ) -> Result<TurnTransition> {
        self.transition_at(
            TurnStatus::Cancelled(CancellationDetails {
                reason,
                partial_artifacts,
            }),
            None,
            None,
            at,
        )
    }

    pub fn stuck(&mut self, reason: impl Into<String>) -> Result<TurnTransition> {
        let reason = reason.into();
        self.transition(
            TurnStatus::Stuck(TurnReason {
                reason: reason.clone(),
            }),
            None,
            Some(reason),
        )
    }

    /// `Stuck → InProgress` only. Reaching `InProgress` from `Pending` is
    /// the turn of `start()`, which records the transition without a recovery
    /// reason; conflating the two would let `recover()` masquerade as a
    /// regular start and corrupt the recovery audit trail.
    pub fn recover(&mut self, reason: impl Into<String>) -> Result<TurnTransition> {
        self.status.kind().require(TurnStatusKind::Stuck, self.id)?;
        self.transition(TurnStatus::InProgress, None, Some(reason.into()))
    }
}

/// Legality receipt for a single state transition: `Turn`'s edge methods
/// only produce one when the move was valid, so an illegal edge errors
/// before any state changes. The receipt itself is no longer persisted
/// (the `turn_transitions` audit table was retired in the 2026-07
/// unused-column audit — its read API had no reachable surface). Stored
/// transitions use the same validation and timestamps through `TurnStatusKind`.
#[must_use = "a TurnTransition proves the edge was legal; route state changes through TurnLifecycle rather than discarding the receipt ad hoc"]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnTransition {
    pub turn_id: TurnId,
    pub from: TurnStatus,
    pub to: TurnStatus,
    pub reason: Option<String>,
    pub timestamp: DateTime<Utc>,
}

#[cfg(test)]
#[allow(unused_must_use)] // tests assert on `j.status` directly; the TurnTransition audit record isn't relevant here
mod tests {
    use super::*;
    use baybo_model::ContentBlock;

    fn user_chat_input() -> TurnInput {
        TurnInput::UserChat(ContentInput {
            content: vec![ContentBlock::Text("hi".into())],
        })
    }

    fn fresh_turn() -> Turn {
        Turn::new(
            SessionId::from("cli-test"),
            TriggerKind::User,
            user_chat_input(),
            None,
        )
    }

    fn dummy_output() -> TurnOutput {
        TurnOutput::Message {
            content: vec![ContentBlock::Text("ok".into())],
            ordinal: None,
        }
    }

    #[test]
    fn public_turns_keep_status_but_hide_worker_diagnostics() {
        let check = |turn: &Turn| {
            assert_eq!(turn.clone().into_public().status, turn.status);
            let mut worker = turn.clone();
            worker.origin = TriggerKind::SuperAgentWork;
            let visible = worker.into_public().status;
            assert_eq!(visible.kind(), turn.status.kind());
            assert_ne!(visible, turn.status);
        };
        let mut turn = fresh_turn();
        turn.start().unwrap();
        turn.stuck("provider detail").unwrap();
        check(&turn);
        turn.fail("provider detail").unwrap();
        check(&turn);
    }

    // -- TurnStatusKind state machine --

    #[test]
    fn pending_can_start_or_be_cancelled_or_fail() {
        let s = TurnStatusKind::Pending;
        assert!(s.can_transition_to(TurnStatusKind::InProgress));
        assert!(s.can_transition_to(TurnStatusKind::Cancelled));
        assert!(s.can_transition_to(TurnStatusKind::Failed));
        assert!(!s.can_transition_to(TurnStatusKind::Completed));
        assert!(!s.can_transition_to(TurnStatusKind::Stuck));
    }

    #[test]
    fn in_progress_transitions() {
        let s = TurnStatusKind::InProgress;
        assert!(s.can_transition_to(TurnStatusKind::Completed));
        assert!(s.can_transition_to(TurnStatusKind::Stuck));
        assert!(s.can_transition_to(TurnStatusKind::Failed));
        assert!(s.can_transition_to(TurnStatusKind::Cancelled));
        assert!(!s.can_transition_to(TurnStatusKind::Pending));
    }

    #[test]
    fn terminal_kinds_have_no_transitions() {
        assert!(TurnStatusKind::Completed.allowed_transitions().is_empty());
        assert!(TurnStatusKind::Failed.allowed_transitions().is_empty());
        assert!(TurnStatusKind::Cancelled.allowed_transitions().is_empty());
    }

    #[test]
    fn is_terminal_and_needs_recovery_are_complementary() {
        for k in [
            TurnStatusKind::Pending,
            TurnStatusKind::InProgress,
            TurnStatusKind::Stuck,
            TurnStatusKind::Cancelled,
            TurnStatusKind::Failed,
            TurnStatusKind::Completed,
        ] {
            assert_ne!(k.is_terminal(), k.needs_recovery());
        }
    }

    // -- Turn::new --

    #[test]
    fn new_turn_is_pending() {
        let j = fresh_turn();
        assert!(matches!(j.status, TurnStatus::Pending));
        assert_eq!(j.input_kind(), TurnInputKind::UserChat);
        assert_eq!(j.origin, TriggerKind::User);
        assert!(j.is_chat_turn());
        assert!(j.started_at.is_none());
        assert!(j.ended_at.is_none());
        assert!(j.final_result.is_none());
        assert!(j.parent_turn_id.is_none());
    }

    #[test]
    fn new_turns_have_unique_ids() {
        let a = fresh_turn();
        let b = fresh_turn();
        assert_ne!(a.id, b.id);
    }

    #[test]
    fn origin_and_input_are_independent() {
        // A spawned-input turn inside a cron-trigger session keeps all
        // facts separately: input kind = Spawned, origin = Cron.
        let j = Turn::new(
            SessionId::from("s"),
            TriggerKind::Cron,
            TurnInput::Spawned(SpawnedInput {
                initial_prompt: vec![],
            }),
            None,
        );
        assert_eq!(j.input_kind(), TurnInputKind::Spawned);
        assert_eq!(j.origin, TriggerKind::Cron);
        assert!(j.is_chat_turn());
    }

    #[test]
    fn compact_input_is_not_a_turn() {
        let j = Turn::new(
            SessionId::from("s"),
            TriggerKind::User,
            TurnInput::Compact,
            None,
        );
        assert!(!j.is_chat_turn());
        assert_eq!(j.input_kind(), TurnInputKind::Compact);
        assert_eq!(j.origin, TriggerKind::User);
    }

    // -- Happy path --

    #[test]
    fn full_success_path() {
        let mut j = fresh_turn();
        let t = j.start().unwrap();
        assert_eq!(t.from, TurnStatus::Pending);
        assert!(matches!(t.to, TurnStatus::InProgress));
        assert!(j.started_at.is_some());

        let t = j.complete(dummy_output()).unwrap();
        assert!(matches!(t.from, TurnStatus::InProgress));
        assert!(matches!(j.status, TurnStatus::Completed));
        assert!(j.is_terminal());
        assert!(j.ended_at.is_some());
        assert!(j.final_result.is_some());
    }

    #[test]
    fn invalid_output_leaves_status_and_timestamps_unchanged() {
        let mut turn = fresh_turn();
        assert!(
            turn.transition(TurnStatus::InProgress, Some(dummy_output()), None)
                .is_err()
        );
        assert!(turn.started_at.is_none());
        turn.start().unwrap();
        assert!(turn.transition(TurnStatus::Completed, None, None).is_err());
        assert!(turn.ended_at.is_none());
        assert!(matches!(turn.status, TurnStatus::InProgress));
    }

    #[test]
    fn fail_from_in_progress() {
        let mut j = fresh_turn();
        j.start().unwrap();
        let t = j.fail("timeout").unwrap();
        assert!(matches!(t.to, TurnStatus::Failed(_)));
        assert!(j.is_terminal());
        assert!(j.ended_at.is_some());
    }

    #[test]
    fn cancel_from_in_progress_keeps_partial() {
        let mut j = fresh_turn();
        j.start().unwrap();
        let span = SpanId::new();
        j.cancel(CancelReason::UserPreempt, vec![span]).unwrap();
        match &j.status {
            TurnStatus::Cancelled(CancellationDetails {
                reason,
                partial_artifacts,
            }) => {
                assert_eq!(*reason, CancelReason::UserPreempt);
                assert_eq!(partial_artifacts.as_slice(), &[span]);
            }
            _ => panic!("expected Cancelled"),
        }
        assert!(j.is_terminal());
    }

    #[test]
    fn cancel_from_pending() {
        let mut j = fresh_turn();
        j.cancel(CancelReason::ParentDeleted, vec![]).unwrap();
        assert!(matches!(j.status, TurnStatus::Cancelled(_)));
    }

    #[test]
    fn stuck_then_recover() {
        let mut j = fresh_turn();
        j.start().unwrap();
        j.stuck("hung").unwrap();
        assert!(matches!(j.status, TurnStatus::Stuck(_)));
        assert!(j.start().is_err());
        let t = j.recover("watchdog").unwrap();
        assert!(matches!(t.to, TurnStatus::InProgress));
        assert_eq!(t.reason.as_deref(), Some("watchdog"));
    }

    #[test]
    fn stuck_then_cancel() {
        let mut j = fresh_turn();
        j.start().unwrap();
        j.stuck("hung").unwrap();
        j.cancel(CancelReason::ParentCancelled, vec![]).unwrap();
        assert!(matches!(j.status, TurnStatus::Cancelled(_)));
    }

    #[test]
    fn cannot_complete_from_pending() {
        let mut j = fresh_turn();
        let err = j.complete(dummy_output()).unwrap_err();
        assert!(matches!(err, TurnError::InvalidTransition(_)));
    }

    #[test]
    fn recover_rejects_pending() {
        let mut j = fresh_turn();
        let err = j.recover("oops").unwrap_err();
        assert!(matches!(err, TurnError::InvalidTransition(_)));
        assert!(matches!(j.status, TurnStatus::Pending));
    }

    #[test]
    fn recover_rejects_in_progress() {
        let mut j = fresh_turn();
        j.start().unwrap();
        let err = j.recover("oops").unwrap_err();
        assert!(matches!(err, TurnError::InvalidTransition(_)));
        assert!(matches!(j.status, TurnStatus::InProgress));
    }

    #[test]
    fn cannot_transition_from_terminal() {
        let mut j = fresh_turn();
        j.start().unwrap();
        j.fail("done").unwrap();
        let err = j.start().unwrap_err();
        assert!(matches!(err, TurnError::InvalidTransition(_)));
    }

    // -- Serde --

    #[test]
    fn turn_round_trips_through_serde() {
        let mut j = fresh_turn();
        j.start().unwrap();
        j.complete(dummy_output()).unwrap();
        let s = serde_json::to_string(&j).unwrap();
        let back: Turn = serde_json::from_str(&s).unwrap();
        assert_eq!(back.id, j.id);
        assert_eq!(back.origin, j.origin);
        assert_eq!(back.input_kind(), j.input_kind());
        assert_eq!(back.session_id, j.session_id);
    }

    #[test]
    fn turn_json_requires_origin() {
        let mut json = serde_json::to_value(fresh_turn()).unwrap();
        json.as_object_mut().unwrap().remove("origin");
        assert!(serde_json::from_value::<Turn>(json).is_err());
    }

    #[test]
    fn row_stores_only_payload_fields_and_round_trips_all_statuses() {
        let mut turn = fresh_turn();
        turn.parent_turn_id = Some(TurnId::new());
        turn.emitted_span_ids.push(SpanId::new());
        let check = |turn: &Turn| {
            let row = turn.to_row().unwrap();
            assert_eq!(row.header.status_kind, turn.status.kind().as_snake_case());
            let data: serde_json::Value = serde_json::from_str(&row.input).unwrap();
            for key in [
                "id",
                "session_id",
                "parent_turn_id",
                "kind",
                "status_kind",
                "created_at",
                "started_at",
                "ended_at",
            ] {
                assert!(data.get(key).is_none(), "{key} duplicated in data");
            }
            assert!(data.get("content").is_some());
            let mut expected = serde_json::to_value(&turn.status).unwrap();
            let fields = expected.as_object_mut().unwrap();
            assert_eq!(fields.remove("status").unwrap(), row.header.status_kind);
            assert_eq!(row.status_detail.is_none(), fields.is_empty());
            if let Some(detail) = &row.status_detail {
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(detail).unwrap(),
                    expected
                );
            }
            let loaded = Turn::from_row(row).unwrap();
            assert_eq!(
                serde_json::to_value(loaded).unwrap(),
                serde_json::to_value(turn).unwrap()
            );
        };
        check(&turn);
        turn.start().unwrap();
        check(&turn);
        let mut cancelled = turn.clone();
        cancelled
            .cancel(CancelReason::UserStopped, vec![SpanId::new()])
            .unwrap();
        check(&cancelled);
        let mut failed = turn.clone();
        failed.stuck("hung").unwrap();
        check(&failed);
        failed.fail("timeout").unwrap();
        check(&failed);
        turn.complete(dummy_output()).unwrap();
        check(&turn);
    }

    #[test]
    fn row_rejects_conflicting_tags_and_positional_fields() {
        let turn = fresh_turn();
        for bad in [
            r#"{"kind":"compact","content":[]}"#,
            "[[]]",
            r#"{"content":[],"content":[]}"#,
        ] {
            let mut row = turn.to_row().unwrap();
            row.input = bad.into();
            assert!(Turn::from_row(row).is_err());
        }
        for bad in [r#"{"status":"pending"}"#, "[]"] {
            let mut row = turn.to_row().unwrap();
            row.status_detail = Some(bad.into());
            assert!(Turn::from_row(row).is_err());
        }
    }

    #[test]
    fn shared_payloads_keep_their_distinct_wire_tags() {
        for kind in ["user_chat", "cron_notification", "subagent_notification"] {
            let wire = serde_json::json!({"kind": kind, "content": []});
            let input: TurnInput = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(input.input_kind()).unwrap(), kind);
            assert_eq!(serde_json::to_value(input).unwrap(), wire);
        }
        for status in ["failed", "stuck"] {
            let wire = serde_json::json!({"status": status, "reason": "timeout"});
            let value: TurnStatus = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(value.kind().as_snake_case(), status);
            assert_eq!(serde_json::to_value(value).unwrap(), wire);
        }
    }

    #[test]
    fn turn_status_round_trips_through_serde() {
        let s = TurnStatus::Cancelled(CancellationDetails {
            reason: CancelReason::SystemCrash,
            partial_artifacts: vec![SpanId::new()],
        });
        let json = serde_json::to_string(&s).unwrap();
        let back: TurnStatus = serde_json::from_str(&json).unwrap();
        assert_eq!(back.kind(), s.kind());
    }
}
