//! Scope-guard combinators for trace lifecycles.
//!
//! `begin_*` / `end_*` pairs that are written imperatively are
//! exception-unsafe in the `?`-propagation sense: any `?` between the
//! `begin` and the `end` short-circuits the close and leaves a
//! half-open row in storage. These helpers wrap each pair in a
//! `match`, so the body can use `?` freely while the close still runs
//! on both arms.
//!
//! ## Cancellation
//!
//! `LifecycleOutcome::Cancelled { reason }` and `Failed { reason }`
//! are distinct terminal states with distinct downstream semantics
//! (replay / cost-attribution UIs treat them differently — see
//! `baybo_trace::outcome` and `baybo_turn::CancelReason`). Callers that
//! run inside a cancellable scope pass `Some((token, reason))`; on
//! `Err` the helper checks `token.is_cancelled()` and records the
//! body's exit as `Cancelled { reason }` instead of `Failed`. Callers
//! without a token pass `None` and every `Err` is `Failed`.
//!
//! Steps and spans retain a successful body outcome even if cancellation
//! arrives during close. A turn returns its value only after completion
//! wins the durable write. Cancellation suppresses a late body result.
//! Dropped tool futures close their spans; boot recovery handles missing runtimes.

use std::future::Future;
use std::sync::Arc;

use baybo_model::{ParallelGroup, TurnId};
use baybo_trace::{
    LifecycleOutcome, LlmCallBegin, LlmCallResult, SpanFinalize, SpanHandle, SpanKind,
    SpanRecorder, StepHandle, StepKind,
};
use baybo_turn::{CancelReason, Turn, TurnLifecycle, TurnOutput, TurnSpec, TurnStart};
use tokio_util::sync::CancellationToken;
use tracing::warn;

/// Optional cancel context. When the body returns `Err` and the token
/// is tripped, the resource closes as `Cancelled { reason }` rather
/// than `Failed`.
pub(crate) type CancelContext<'a> = Option<(&'a CancellationToken, CancelReason)>;

/// Map a body `Err` to its terminal trace outcome: `Cancelled` if the
/// scope's cancel token has been tripped, `Failed { reason: e.to_string() }`
/// otherwise. Body `Ok` is handled directly by callers (which now carry
/// the explicit `LifecycleOutcome`), so this only fires on the error
/// path.
fn outcome_on_err<E: std::fmt::Display>(e: &E, cancel: CancelContext<'_>) -> LifecycleOutcome {
    match cancel {
        Some((token, reason)) if token.is_cancelled() => LifecycleOutcome::Cancelled { reason },
        _ => LifecycleOutcome::Failed {
            reason: e.to_string(),
        },
    }
}

/// Open a `Step`, run `body`, close the step.
///
/// Body returns `(LifecycleOutcome, T)` so the success path can record
/// a non-`Ok` outcome too — a subagent stub that returned successfully
/// but with a `Cancelled` status maps that into the step's terminal
/// state without faking an `Err`. For the common case `(Ok, value)`
/// just write `Ok((LifecycleOutcome::Ok, value))`.
///
/// On body `Err` the helper closes as `Cancelled { reason }` when
/// `cancel` is `Some` and the token has been tripped, otherwise
/// `Failed { reason: e.to_string() }`.
pub(crate) async fn with_step<F, Fut, T>(
    rec: &SpanRecorder,
    turn_id: TurnId,
    kind: StepKind,
    cancel: CancelContext<'_>,
    body: F,
) -> anyhow::Result<T>
where
    F: FnOnce(StepHandle) -> Fut,
    Fut: Future<Output = anyhow::Result<(LifecycleOutcome, T)>>,
{
    let step = rec.begin_step(turn_id, kind).await?;
    let result = body(step.clone()).await;
    let outcome = match &result {
        Ok((o, _)) => o.clone(),
        Err(e) => outcome_on_err(e, cancel),
    };
    if let Err(close_err) = rec.end_step(step, outcome).await {
        match &result {
            Ok(_) => warn!(error = %close_err, "end_step failed on success path"),
            Err(orig) => {
                warn!(error = %close_err, original = %orig, "end_step failed on error path")
            }
        }
    }
    result.map(|(_, v)| v)
}

/// Allocate a fresh turn. Both entry points hold the execution guard
/// through [`run_started`], including its terminal write.
pub(crate) async fn with_turn<F, Fut, T>(
    lifecycle: &TurnLifecycle,
    cancel_token: CancellationToken,
    spec: TurnSpec,
    body: F,
) -> anyhow::Result<T>
where
    F: FnOnce(TurnId) -> Fut,
    Fut: Future<Output = anyhow::Result<(TurnOutput, T)>>,
{
    with_turn_reporting_cancel(lifecycle, cancel_token, spec, body, std::convert::identity).await
}

/// A loop that distinguishes stop from release records its origin at the
/// same checkpoint that decides the turn's durable terminal state.
pub(crate) async fn with_turn_reporting_cancel<F, Fut, T>(
    lifecycle: &TurnLifecycle,
    cancel_token: CancellationToken,
    spec: TurnSpec,
    body: F,
    classify: impl Fn(anyhow::Error) -> anyhow::Error,
) -> anyhow::Result<T>
where
    F: FnOnce(TurnId) -> Fut,
    Fut: Future<Output = anyhow::Result<(TurnOutput, T)>>,
{
    let (id, _guard) = lifecycle
        .begin_fresh(spec, &cancel_token)
        .await
        .map_err(|e| classify(e.into()))?;
    run_started(lifecycle, id, cancel_token, body, classify).await
}

/// Result of delivering a stable ID. Only the insert winner can produce T.
pub enum TurnRun<T> {
    Executed(T),
    Active(Turn),
    Terminal(Turn),
}

/// Deliver an immutable request at most once. Active includes pending and
/// stuck rows. Use the stored terminal output to reconcile a redelivery.
pub async fn with_turn_id<F, Fut, T>(
    lifecycle: &TurnLifecycle,
    id: TurnId,
    cancel_token: CancellationToken,
    spec: TurnSpec,
    body: F,
) -> anyhow::Result<TurnRun<T>>
where
    F: FnOnce(TurnId) -> Fut,
    Fut: Future<Output = anyhow::Result<(TurnOutput, T)>>,
{
    let _guard = match lifecycle.begin_turn(id, spec, &cancel_token).await? {
        TurnStart::Active(turn) => return Ok(TurnRun::Active(turn)),
        TurnStart::Terminal(turn) => return Ok(TurnRun::Terminal(turn)),
        TurnStart::Started(guard) => guard,
    };
    run_started(lifecycle, id, cancel_token, body, std::convert::identity)
        .await
        .map(TurnRun::Executed)
}

async fn run_started<F, Fut, T>(
    lifecycle: &TurnLifecycle,
    turn_id: TurnId,
    cancel_token: CancellationToken,
    body: F,
    classify: impl Fn(anyhow::Error) -> anyhow::Error,
) -> anyhow::Result<T>
where
    F: FnOnce(TurnId) -> Fut,
    Fut: Future<Output = anyhow::Result<(TurnOutput, T)>>,
{
    let result = if cancel_token.is_cancelled() {
        Err(anyhow::anyhow!("turn cancelled before body"))
    } else {
        body(turn_id).await
    };
    let settlement = match (result, cancel_token.is_cancelled()) {
        (Ok((output, value)), false) => TurnSettlement::Complete(output, value),
        (Ok(_), true) => {
            warn!(turn_id = %turn_id, "cancel observed after body returned Ok; suppressing complete");
            TurnSettlement::Cancel(classify(anyhow::anyhow!("turn cancelled mid-flight")))
        }
        (Err(e), true) => TurnSettlement::Cancel(classify(e)),
        (Err(e), false) => TurnSettlement::Fail(e),
    };
    settle_turn(lifecycle, turn_id, settlement, classify).await
}

/// How a finished body settles its turn row. Every exit from
/// [`with_turn`] past `start()` is one of these, so "which terminal
/// state" is decided in one place and written in one place.
enum TurnSettlement<T> {
    Complete(TurnOutput, T),
    /// The row settles as `Cancelled`, and the caller gets this error
    /// instead of a value.
    Cancel(anyhow::Error),
    Fail(anyhow::Error),
}

/// The single terminal write for a turn.
async fn settle_turn<T>(
    lifecycle: &TurnLifecycle,
    turn_id: TurnId,
    settlement: TurnSettlement<T>,
    classify: impl FnOnce(anyhow::Error) -> anyhow::Error,
) -> anyhow::Result<T> {
    match settlement {
        TurnSettlement::Complete(output, value) => match lifecycle.complete(&turn_id, output).await
        {
            Ok(()) => Ok(value),
            Err(e) => {
                warn!(error = %e, turn_id = %turn_id, "complete() rejected; treating as cancelled");
                let error = classify(e.into());
                cancel_row(lifecycle, turn_id).await;
                Err(error)
            }
        },
        TurnSettlement::Cancel(e) => {
            cancel_row(lifecycle, turn_id).await;
            Err(e)
        }
        TurnSettlement::Fail(e) => {
            if let Err(fe) = lifecycle.fail(&turn_id, e.to_string()).await {
                warn!(error = %fe, turn_id = %turn_id, "failed to mark turn failed");
            }
            Err(e)
        }
    }
}

/// Flip the row to `Cancelled`, tolerating a row that is already
/// terminal.
///
/// `cancel` is the right verb even when the row might still be
/// `InProgress`: it is idempotent on a terminal row (preserving the
/// original canceller's reason) and flips a running one, whereas `fail`
/// would be rejected as an invalid transition on the terminal case and
/// log noise for it.
async fn cancel_row(lifecycle: &TurnLifecycle, turn_id: TurnId) {
    if let Err(e) = lifecycle
        .cancel(&turn_id, CancelReason::ParentCancelled, Vec::new())
        .await
    {
        warn!(error = %e, turn_id = %turn_id, "failed to settle turn as cancelled");
    }
}

/// Open a `Span`, run `body`, close the span.
///
/// Body returns `(SpanFinalize, LifecycleOutcome, T)` so the success
/// path can record a non-`Ok` outcome too — a tool whose
/// [`baybo_tools::ToolOutput::Error`] arm should land as
/// `Failed { reason }` in the trace, or a subagent stub that mapped a
/// `Cancelled` status, both ride this single shape. For the common
/// case `(Ok, value)` just write `Ok((finalize, LifecycleOutcome::Ok, value))`.
///
/// On body `Err` the helper closes via `end_span` with
/// `SpanFinalize::Empty` (no end-time payload available) and
/// `Cancelled { reason }` / `Failed { reason: e.to_string() }` per the
/// same rules as `with_step`.
/// Dropping this future also closes its span.
pub(crate) async fn with_span<F, Fut, T>(
    rec: &Arc<SpanRecorder>,
    step: &StepHandle,
    turn_id: TurnId,
    kind: SpanKind,
    parallel_group: Option<ParallelGroup>,
    cancel: CancelContext<'_>,
    body: F,
) -> anyhow::Result<T>
where
    F: FnOnce(SpanHandle) -> Fut,
    Fut: Future<Output = anyhow::Result<(SpanFinalize, LifecycleOutcome, T)>>,
{
    let span = rec.begin_span(step, kind, parallel_group).await?;
    let abandoned = SpanCloseOnDrop::arm(rec, span.clone(), turn_id, cancel_reason(cancel));
    let result = body(span.clone()).await;
    let (finalize, outcome, value_result): (SpanFinalize, LifecycleOutcome, anyhow::Result<T>) =
        match result {
            Ok((f, o, v)) => (f, o, Ok(v)),
            Err(e) => {
                let outcome = outcome_on_err(&e, cancel);
                (SpanFinalize::Empty, outcome, Err(e))
            }
        };
    if let Err(close_err) = rec.end_span(span, turn_id, finalize, outcome).await {
        match &value_result {
            Ok(_) => warn!(error = %close_err, "end_span failed on success path"),
            Err(orig) => {
                warn!(error = %close_err, original = %orig, "end_span failed on error path")
            }
        }
    }
    abandoned.disarm();
    value_result
}

fn cancel_reason(cancel: CancelContext<'_>) -> CancelReason {
    cancel.map_or(CancelReason::ParentCancelled, |(_, reason)| reason)
}

/// Closes a half-open span from `Drop`; boot recovery covers missing runtimes.
struct SpanCloseOnDrop {
    rec: Arc<SpanRecorder>,
    turn_id: TurnId,
    reason: CancelReason,
    handle: Option<SpanHandle>,
}

impl SpanCloseOnDrop {
    fn arm(
        rec: &Arc<SpanRecorder>,
        handle: SpanHandle,
        turn_id: TurnId,
        reason: CancelReason,
    ) -> Self {
        Self {
            rec: Arc::clone(rec),
            turn_id,
            reason,
            handle: Some(handle),
        }
    }

    fn disarm(mut self) {
        self.handle = None;
    }
}

impl Drop for SpanCloseOnDrop {
    fn drop(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        let span_id = handle.span_id;
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            warn!(%span_id, "span abandoned outside a runtime; left for boot recovery");
            return;
        };
        let rec = Arc::clone(&self.rec);
        let turn_id = self.turn_id;
        let outcome = LifecycleOutcome::Cancelled {
            reason: self.reason,
        };
        runtime.spawn(async move {
            if let Err(e) = rec.cancel_span(handle, turn_id, outcome).await {
                warn!(error = %e, %span_id, "failed to close an abandoned span");
            }
        });
    }
}

/// LLM-call span guard: the body must always
/// produce an [`LlmCallResult`] alongside the success-or-error result,
/// so the resulting `LlmSpanEnded` event fires on **every** terminal
/// path — including provider errors, sanitize failures, mid-stream
/// drops, and cancellations.
///
/// A generic "Err → SpanFinalize::Empty" rule would silently drop billing
/// for an LLM attempt that already
/// consumed input tokens or streamed partial output. This helper
/// closes that hole: callers compute a best-effort [`LlmCallResult`]
/// (zero tokens when nothing was observed, partial counts when the
/// stream got some way through) and the helper guarantees the
/// `cost_records` row lands.
///
/// Cancel semantics mirror [`with_span`].
pub(crate) async fn with_llm_span<F, Fut, T>(
    rec: &SpanRecorder,
    step: &StepHandle,
    turn_id: TurnId,
    begin: LlmCallBegin,
    cancel: CancelContext<'_>,
    body: F,
) -> anyhow::Result<T>
where
    F: FnOnce(SpanHandle) -> Fut,
    Fut: Future<Output = (LlmCallResult, anyhow::Result<T>)>,
{
    let span = rec
        .begin_span(
            step,
            SpanKind::LlmCall {
                begin,
                result: None,
            },
            None,
        )
        .await?;
    let (call_result, value_result) = body(span.clone()).await;
    let outcome = match &value_result {
        Ok(_) => LifecycleOutcome::Ok,
        Err(e) => outcome_on_err(e, cancel),
    };
    let finalize = SpanFinalize::LlmCall(call_result);
    if let Err(close_err) = rec.end_span(span, turn_id, finalize, outcome).await {
        match &value_result {
            Ok(_) => warn!(error = %close_err, "end_llm_span failed on success path"),
            Err(orig) => {
                warn!(error = %close_err, original = %orig, "end_llm_span failed on error path")
            }
        }
    }
    value_result
}

#[cfg(test)]
mod tests {
    use super::*;
    use baybo_model::{SessionId, StepId, TriggerKind};
    use baybo_store::TurnStore;
    use baybo_trace::test_support::MemoryTraceStore;
    use baybo_trace::{LifecycleState, Span, ToolCallBegin, TraceEventStream, TraceStore};
    use baybo_turn::test_support::MemoryTurnStore;
    use baybo_turn::{ContentInput, TurnInput};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::oneshot;

    fn spec() -> TurnSpec {
        TurnSpec {
            session_id: SessionId::from("sess"),
            origin: TriggerKind::User,
            input: TurnInput::UserChat(ContentInput {
                content: Vec::new(),
            }),
            parent_turn_id: None,
        }
    }

    /// The row's status after the guard returns, whatever it returned.
    async fn settled_status(
        store: &Arc<MemoryTurnStore>,
        lifecycle: &TurnLifecycle,
        token: CancellationToken,
        body: anyhow::Result<TurnOutput>,
    ) -> String {
        let _ = with_turn(lifecycle, token, spec(), |_| async move {
            body.map(|output| (output, ()))
        })
        .await;
        let rows = store
            .list_by_session(&SessionId::from("sess"))
            .await
            .expect("list");
        rows.last().expect("a turn row").header.status_kind.clone()
    }

    #[tokio::test]
    async fn with_turn_id_redelivery_never_reenters_or_replaces_the_token() {
        use baybo_turn::{CancellationDetails, TurnIdle, TurnPhase, TurnStatus};
        let lifecycle = TurnLifecycle::new(Arc::new(MemoryTurnStore::new()));
        let mut events = lifecycle.subscribe_lifecycle_events();
        let id = TurnId::new();
        let token = CancellationToken::new();
        let duplicate = CancellationToken::new();
        let (release, hold) = oneshot::channel();
        let owner = with_turn_id(&lifecycle, id, token.clone(), spec(), |actual| async move {
            assert_eq!(actual, id);
            hold.await?;
            Ok((done(), ()))
        });
        let redeliver = || {
            with_turn_id(&lifecycle, id, duplicate.clone(), spec(), |_| async {
                Ok((done(), ()))
            })
        };
        let stop = async {
            assert_eq!(events.recv().await.unwrap().phase, TurnPhase::Started);
            assert!(matches!(redeliver().await.unwrap(), TurnRun::Active(_)));
            let wrong = TurnSpec {
                session_id: SessionId::from("other"),
                ..spec()
            };
            assert!(matches!(
                lifecycle
                    .cancel_or_create(id, wrong, CancelReason::OperatorCancel)
                    .await,
                Err(baybo_turn::TurnError::IdentityConflict(_))
            ));
            assert!(!token.is_cancelled());
            lifecycle
                .cancel(&id, CancelReason::UserStopped, vec![])
                .await
                .unwrap();
            assert!(token.is_cancelled());
            assert!(!duplicate.is_cancelled());
            assert_eq!(events.recv().await.unwrap().phase, TurnPhase::Cancelled);
            assert_eq!(
                lifecycle
                    .wait_until_idle(&id, Duration::from_millis(5))
                    .await
                    .unwrap(),
                TurnIdle::TimedOut
            );
            assert!(
                matches!(redeliver().await.unwrap(), TurnRun::Terminal(turn) if matches!(turn.status, TurnStatus::Cancelled(CancellationDetails { reason: CancelReason::UserStopped, .. })))
            );
            release.send(()).unwrap();
        };
        let (result, ()) = tokio::join!(biased; owner, stop);
        assert!(result.is_err());
        assert_eq!(
            lifecycle
                .wait_until_idle(&id, Duration::from_secs(1))
                .await
                .unwrap(),
            TurnIdle::Exited
        );
        assert!(events.is_empty());
    }

    #[tokio::test]
    async fn with_turn_id_validates_the_entire_request_before_returning_the_result() {
        use baybo_turn::TurnError;
        let lifecycle = TurnLifecycle::new(Arc::new(MemoryTurnStore::new()));
        let id = TurnId::new();
        let run = |spec| {
            with_turn_id(&lifecycle, id, CancellationToken::new(), spec, |_| async {
                Ok((done(), 42))
            })
        };
        assert!(matches!(run(spec()).await.unwrap(), TurnRun::Executed(42)));
        let original = lifecycle.get(&id).await.unwrap().unwrap();
        let mut events = lifecycle.subscribe_lifecycle_events();
        for other in [
            TurnSpec {
                session_id: SessionId::from("other"),
                ..spec()
            },
            TurnSpec {
                origin: TriggerKind::Cron,
                ..spec()
            },
            TurnSpec {
                parent_turn_id: Some(TurnId::new()),
                ..spec()
            },
            TurnSpec {
                input: TurnInput::Compact,
                ..spec()
            },
            TurnSpec {
                input: TurnInput::UserChat(ContentInput {
                    content: vec![baybo_model::ContentBlock::Text("different".into())],
                }),
                ..spec()
            },
        ] {
            let Err(error) = run(other).await else {
                panic!("accepted conflicting identity")
            };
            assert!(
                matches!(error.downcast_ref::<TurnError>(), Some(TurnError::IdentityConflict(actual)) if *actual == id)
            );
        }
        let TurnRun::Terminal(stored) = run(spec()).await.unwrap() else {
            panic!("missing result")
        };
        assert_eq!(
            serde_json::to_value(&stored).unwrap(),
            serde_json::to_value(&original).unwrap()
        );
        assert!(stored.final_result.is_some());
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn with_turn_id_stop_before_delivery_fences_late_arrivals() {
        use baybo_turn::{TurnIdle, TurnPhase};
        let lifecycle = TurnLifecycle::new(Arc::new(MemoryTurnStore::new()));
        let id = TurnId::new();
        let mut events = lifecycle.subscribe_lifecycle_events();
        let budget = Duration::from_secs(1);
        assert_eq!(
            lifecycle.wait_until_idle(&id, budget).await.unwrap(),
            TurnIdle::Unconfirmed
        );
        for _ in 0..2 {
            lifecycle
                .cancel_or_create(id, spec(), CancelReason::UserStopped)
                .await
                .unwrap();
        }
        assert_eq!(
            lifecycle.wait_until_idle(&id, budget).await.unwrap(),
            TurnIdle::Exited
        );
        let late = with_turn_id(
            &lifecycle,
            id,
            CancellationToken::new(),
            spec(),
            |_| async { Ok((done(), ())) },
        )
        .await
        .unwrap();
        assert!(matches!(late, TurnRun::Terminal(turn) if turn.started_at.is_none()));
        assert_eq!(events.try_recv().unwrap().phase, TurnPhase::Cancelled);
        assert!(events.is_empty());
    }

    #[tokio::test]
    async fn with_turn_id_cancel_after_registration_skips_the_body() {
        let lifecycle = TurnLifecycle::new(Arc::new(MemoryTurnStore::new()));
        let token = CancellationToken::new();
        let (id, _guard) = lifecycle.begin_fresh(spec(), &token).await.unwrap();
        lifecycle
            .cancel(&id, CancelReason::OperatorCancel, vec![])
            .await
            .unwrap();
        let mut entered = false;
        let result = run_started(
            &lifecycle,
            id,
            token,
            |_| {
                entered = true;
                async { Ok((done(), ())) }
            },
            std::convert::identity,
        )
        .await;
        assert!(result.is_err());
        assert!(!entered);
    }

    #[tokio::test]
    async fn with_turn_id_panic_releases_guard_and_recovery_prevents_restart() {
        use baybo_turn::{CancellationDetails, TurnIdle, TurnStatus};
        let lifecycle = Arc::new(TurnLifecycle::new(Arc::new(MemoryTurnStore::new())));
        let id = TurnId::new();
        let actor = lifecycle.clone();
        let crash = tokio::spawn(async move {
            with_turn_id::<_, _, ()>(&actor, id, CancellationToken::new(), spec(), |_| async {
                panic!("actor crashed")
            })
            .await
        })
        .await;
        assert!(matches!(crash, Err(e) if e.is_panic()));
        let deliver = || {
            with_turn_id(
                &lifecycle,
                id,
                CancellationToken::new(),
                spec(),
                |_| async { Ok((done(), ())) },
            )
        };
        assert!(matches!(deliver().await.unwrap(), TurnRun::Active(_)));
        let crash_at = chrono::Utc::now();
        let recovery = crate::recovery::TurnRecovery::new(
            Arc::new(MemoryTraceStore::new()),
            lifecycle.clone(),
        );
        assert_eq!(
            recovery
                .on_actor_panic(&spec().session_id, crash_at)
                .await
                .turns_cancelled,
            1
        );
        assert_eq!(recovery.on_startup().await.turns_cancelled, 0);
        let TurnRun::Terminal(stored) = deliver().await.unwrap() else {
            panic!("restarted after crash")
        };
        assert_eq!(stored.ended_at, Some(crash_at));
        assert!(matches!(
            stored.status,
            TurnStatus::Cancelled(CancellationDetails {
                reason: CancelReason::SystemCrash,
                ..
            })
        ));
        assert_eq!(
            lifecycle
                .wait_until_idle(&id, Duration::from_secs(1))
                .await
                .unwrap(),
            TurnIdle::Exited
        );
    }

    fn done() -> TurnOutput {
        TurnOutput::Structured {
            value: serde_json::Value::Null,
        }
    }

    /// The regression this shape exists for. A token tripped by something
    /// that never touches this row — shutdown's parent token, `/stop`
    /// reaching a child — used to make the guard return early with no
    /// terminal write at all, leaving the row `in_progress` for the rest of
    /// the process. `/stop`, shutdown and the dream pass all read that
    /// column to answer "is this session mid-turn?", so the row is not
    /// bookkeeping — a leak silently freezes each of them on that session.
    #[tokio::test]
    async fn a_body_that_succeeds_under_an_externally_tripped_token_still_settles() {
        let store = Arc::new(MemoryTurnStore::new());
        let lifecycle = TurnLifecycle::new(Arc::clone(&store) as Arc<dyn TurnStore>);
        // Tripped without going through `TurnLifecycle::cancel`, so nothing
        // else is going to flip the row on our behalf.
        let token = CancellationToken::new();
        let status = with_turn(&lifecycle, token.clone(), spec(), |id| async move {
            token.cancel();
            Ok((done(), id))
        })
        .await;
        assert!(status.is_err());
        let status = store
            .list_all()
            .await
            .unwrap()
            .pop()
            .unwrap()
            .header
            .status_kind;
        assert_eq!(status, "cancelled", "the row must not be left running");
    }

    #[tokio::test]
    async fn every_other_exit_settles_too() {
        for (body, cancelled, expected) in [
            (Ok(done()), false, "completed"),
            (Err(anyhow::anyhow!("boom")), false, "failed"),
            (Err(anyhow::anyhow!("boom")), true, "cancelled"),
        ] {
            let store = Arc::new(MemoryTurnStore::new());
            let lifecycle = TurnLifecycle::new(Arc::clone(&store) as Arc<dyn TurnStore>);
            let token = CancellationToken::new();
            if cancelled {
                token.cancel();
            }
            let status = settled_status(&store, &lifecycle, token, body).await;
            assert_eq!(status, expected, "cancelled={cancelled}");
        }
    }

    /// The value only survives the path where the turn actually completed —
    /// a suppressed result must not reach the caller as success.
    #[tokio::test]
    async fn only_a_completed_turn_hands_its_value_back() {
        let store = Arc::new(MemoryTurnStore::new());
        let lifecycle = TurnLifecycle::new(Arc::clone(&store) as Arc<dyn TurnStore>);
        let token = CancellationToken::new();
        let ok = with_turn(&lifecycle, token.clone(), spec(), |_| async {
            Ok((done(), 42u8))
        })
        .await;
        assert_eq!(ok.expect("completed"), 42);

        token.cancel();
        let mut entered = false;
        let suppressed = with_turn(&lifecycle, token, spec(), |_| {
            entered = true;
            async { Ok((done(), 42u8)) }
        })
        .await;
        assert!(!entered);
        assert!(suppressed.is_err(), "a cancelled turn hands back no value");
    }

    fn tool_span_kind() -> SpanKind {
        SpanKind::ToolCall {
            begin: ToolCallBegin {
                tool_name: "Bash".into(),
                triggered_by: None,
                params: serde_json::Value::Null,
            },
            result: None,
        }
    }

    async fn settled_span(store: &Arc<MemoryTraceStore>, step_id: &StepId) -> Span {
        for _ in 0..256 {
            let rows = store.list_spans_by_step(step_id).await.expect("list spans");
            if let Some(row) = rows.into_iter().next() {
                let span = Span::from_row(row).expect("decode span");
                if span.ended_at.is_some() {
                    return span;
                }
            }
            tokio::task::yield_now().await;
        }
        panic!("the abandoned span never closed");
    }

    #[tokio::test]
    async fn a_dropped_span_future_still_closes_its_row() {
        let store = Arc::new(MemoryTraceStore::new());
        let rec = Arc::new(SpanRecorder::new(
            SessionId::from("sess"),
            "user".to_string(),
            Arc::clone(&store) as Arc<dyn TraceStore>,
            TraceEventStream::new(),
        ));
        let turn_id = TurnId::new();
        let step = rec
            .begin_step(turn_id, StepKind::LlmIteration)
            .await
            .expect("begin step");
        let token = CancellationToken::new();

        let mut guarded = Box::pin(with_span(
            &rec,
            &step,
            turn_id,
            tool_span_kind(),
            None,
            Some((&token, CancelReason::UserStopped)),
            |_| async {
                std::future::pending::<()>().await;
                Ok((SpanFinalize::Empty, LifecycleOutcome::Ok, ()))
            },
        ));
        tokio::select! {
            _ = &mut guarded => panic!("the body parks forever; it cannot complete"),
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
        token.cancel();
        drop(guarded);

        let span = settled_span(&store, &step.step_id).await;
        assert_eq!(
            span.outcome,
            LifecycleState::Done(LifecycleOutcome::Cancelled {
                reason: CancelReason::UserStopped
            }),
            "the abandoned span closes with the scope's own cancel reason"
        );
    }

    #[tokio::test]
    async fn a_span_that_closes_normally_is_not_reclosed() {
        let store = Arc::new(MemoryTraceStore::new());
        let rec = Arc::new(SpanRecorder::new(
            SessionId::from("sess"),
            "user".to_string(),
            Arc::clone(&store) as Arc<dyn TraceStore>,
            TraceEventStream::new(),
        ));
        let turn_id = TurnId::new();
        let step = rec
            .begin_step(turn_id, StepKind::LlmIteration)
            .await
            .expect("begin step");

        with_span(
            &rec,
            &step,
            turn_id,
            tool_span_kind(),
            None,
            None,
            |_| async { Ok((SpanFinalize::Empty, LifecycleOutcome::Ok, ())) },
        )
        .await
        .expect("body completed");

        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
        let span = settled_span(&store, &step.step_id).await;
        assert_eq!(span.outcome, LifecycleState::Done(LifecycleOutcome::Ok));
    }
}
