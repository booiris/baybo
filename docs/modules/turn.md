# turn - Turn Types, Store, and State Machine

## Overview

The `turn` crate (`baybo-turn`, `crates/turn`) owns the `Turn` state machine
and its persistence conversions. `Turn` validates each transition and
manages timestamps and final output. `TurnLifecycle` coordinates
[execution ownership](#delivery-and-ownership), conditional writes,
lifecycle notifications, [cancellation and exit confirmation](#cancellation-and-exit-confirmation).

The `TurnStore` trait and `TurnRow` live in `baybo-store`. This crate owns
`Turn::to_row` and `Turn::from_row`. The SQLite implementation in
`baybo-storage` treats the JSON payload as opaque and depends on
`baybo-turn` only in tests.

Turn answers **"what step is this operation at"**, not "what exactly did it do." Detailed input/output is recorded by `trace`. Each turn carries its own `final_result` for the final contractual value, but progress messages emitted mid-turn live in the trace tree — `Turn.emitted_span_ids` is an index, not a copy. Spans completed before a cancel are tracked separately on `TurnStatus::Cancelled(CancellationDetails)`, not as a top-level `Turn` field.

## Design Decisions

### Row format

`TurnRow` separates the fields needed to run the state machine from the
payloads needed to reconstruct a full `Turn`. Both the SQLite row and the
public JSON representation require an explicit `origin`.

| SQLite columns | Contents and use |
| --- | --- |
| `id`, `session_id`, `parent_turn_id`, `origin`, `kind` | Immutable identity, session trigger and input variant |
| `created_at`, `started_at`, `ended_at` and their nanosecond remainders | Lifecycle timestamps |
| `data`, `data_payload_hash` | Immutable input fields, exposed as `TurnRow.input`. A compaction stores `{}`. |
| `status_kind`, `status_detail` | Conditional write guard and optional JSON fields such as cancellation reason and partial artifacts |
| `final_result`, `result_payload_hash` | Output on completion, including any reply ordinal |
| `emitted_span_ids` | Optional progress index preserved across transitions |

The row codec in `store/fields.rs` borrows the domain payload on write and
uses the header tag to decode it directly on read. User chat, cron notifications
and subagent notifications share `ContentInput`. Stuck and failed turns share
`TurnReason`. Each variant keeps its own tag, even when the payloads have
identical fields. Round-trip tests compare the stored fields with the public
Serde representation after removing its tag. Nested tags in cron payloads survive.

`IssueRunInput` requires `briefed_at`, the instant the dispatcher
read the card. This lets [Project settlement](project.md#the-run-ledger)
recover the original comment window after a restart.

Input and output use [independent compression and deduplication](storage.md#large-json-payloads-use-online-zstd-storage).
Changing status or completing a turn leaves its input untouched.
`TurnHeader` reads skip both payloads. The active-time projection and
`active_chat_turn_ids` filter these headers with `TurnInputKind::is_chat_turn`.
`active_child_ids` selects only live descendants one level at a time.
`wait_until_idle` combines the header with the local execution registry.
`is_execution_tracked` covers contenders before insert and cleanup guards
after a terminal write. Absence by itself cannot prove an execution exited.
Duplicate delivery still loads the full row to check the original input.

### A Turn is the row; a chat turn is the subset the user sees

These are two different things, and the docs use the two names deliberately:

- A **Turn** is an execution with a row in `turns`, a state machine and a
  trace subtree. This includes `/compact` and cron-result delivery.
  The [SuperAgentSession Actor](agent.md#superagentsession-actor) appends
  committed inputs, decision replies and Work notifications directly to its transcript.
- A **chat turn** is the subset that drives the `TurnState` projection and
  determines which replies `/stop` can interrupt. Full turns and lightweight
  queries both use `TurnInputKind::is_chat_turn()` for that decision.

Chat classification, transcript writes and push eligibility are independent.

| `TurnInputKind`        | chat turn (`is_chat_turn`) | appends a reply row                 | drives push |
| ---------------------- | -------------------------- | ----------------------------------- | ----------- |
| `UserChat`             | yes                        | yes                                 | yes         |
| `Resume`               | yes                        | yes                                 | yes         |
| `Cron`                 | yes                        | yes                                 | yes (recurring only — confirmed against the session's `conversation` marker) |
| `Spawned`              | yes                        | yes (in the subagent's own session) | no          |
| `SubagentNotification` | yes                        | yes                                 | no          |
| `CronNotification`     | no                         | yes                                 | yes         |
| `Compact`              | no                         | no                                  | no          |
| `AskSettlement`        | yes                        | no                                  | no          |
| `SuperAgentRoute`      | yes                        | no                                  | no          |
| `SuperAgentRun`        | yes                        | private validated answer or question | no          |
| `IssueRun`             | yes                        | yes                                 | no (issue runs report on their card) |

A cron notification carries a reply produced earlier and can trigger push
after an assistant append. A spawned Turn can run inference and never pushes
directly. SuperAgentSession pushes use the [committed assistant ordinal](gateway.md#read-only-superagentsession)
independently of the Turn lifecycle bus.

`Turn::is_chat_turn` delegates to `TurnInputKind::is_chat_turn`.
The Web mirror in `app/web/src/types/trace.ts` uses the same classification.
The trace tree labels every Turn in storage order, including maintenance
and cron notifications. `crates/trace/tests/web_trace_types_sync.rs` checks the
wire kinds and non-chat set.

### State machine

```
Pending → InProgress → Completed
      |            \→ Stuck { reason } → InProgress
      |                               \→ Failed { reason }
      |                               \→ Cancelled { reason, partial_artifacts }
      |            \→ Failed { reason }
      |            \→ Cancelled { reason, partial_artifacts }
      \→ Failed { reason }
      \→ Cancelled { reason, partial_artifacts }
```

- **Pending**: created, waiting to execute
- **InProgress**: currently executing
- **Stuck { reason }**: hung or unknown state, awaiting recovery decision (non-terminal)
- **Cancelled { reason, partial_artifacts }**: stopped before completion (terminal)
- **Failed { reason }**: errored (terminal)
- **Completed**: agent finished its work (terminal)

Every transition is validated strictly. Illegal transitions return errors, never silently overwrite.

### Cancelled is independent of Failed

`Cancelled` carries a `reason: CancelReason` (`UserPreempt`, `SystemCrash`, `SubagentTimeout`, `ParentCancelled`, `ParentDeleted`, `OperatorCancel`, `BudgetExhausted`, `UserStopped`) and `partial_artifacts: Vec<SpanId>` — the spans that completed (or partially completed) before the cancel. Both fields are nested **inside** the `TurnStatus::Cancelled(CancellationDetails)` variant; the top-level `Turn` exposes `emitted_span_ids` for general progress indexing. The field is reserved for a future prompt-assembly preamble that would surface those spans to the next turn's LLM; no consumer reads it today, and every production cancel path currently passes an empty list. Content lives only in the trace; the field is indices.

`SystemCrash` is used when Baybo owns the cleanup after execution disappeared:
the boot recovery sweep rolls turns left non-terminal by a prior process death to
`Cancelled { SystemCrash }`, and the in-process actor panic runner does the same
for every open turn of the panicked session.

### Two orthogonal descriptors: input kind and origin

A turn is described along two independent axes, each with one source of truth — replacing a single overloaded `kind` that conflated "what payload" with "which trigger":

```rust
// input kind — what payload fed the turn; a projection of TurnInput.
// The wire tag of TurnInput lives in `turns.kind`.
pub enum TurnInputKind { UserChat, Cron, CronNotification, Compact, Spawned, SubagentNotification, IssueRun, SuperAgentRoute, SuperAgentRun, Resume, AskSettlement }
```

- **Input kind** comes from `Turn::input_kind()`. The payload variants
  correspond one-to-one with `TurnInputKind`. The non-chat kinds are
  `Compact` and `CronNotification`. A
  `Resume(ResumeInput { resumed_turn_id })` continues a Turn whose asks
  were answered after its Actor exited. The payload links the original
  Turn. `AskSettlement` applies outstanding ask results before the
  next Turn. See [resuming a Turn](human-ask.md#answering-a-dead-ask-the-resume-turn).
- **origin** (`baybo_model::TriggerKind`, stored on `Turn.origin`) — the owning session's root trigger, recorded **as-is** at creation. It is *not* asserted against the payload: `/compact` can run inside a `User`-trigger session while carrying a `Compact` input. Subagent turns record their session's inherited root (`TriggerSource` has no spawned variant, so `session.trigger.kind()` never yields `TriggerKind::Spawned`).

### Kind-level predicates

Three predicates live on `TurnInputKind`, each the one home for its question:

| `TurnInputKind`        | `is_chat_turn` | `is_attended` | `is_user_facing` |
| ---------------------- | -------------- | ------------- | ---------------- |
| `UserChat`             | yes            | yes           | yes              |
| `Resume`               | yes            | yes           | yes              |
| `AskSettlement`        | yes            | yes           | no               |
| `SubagentNotification` | yes            | yes           | no               |
| `SuperAgentRoute`      | yes            | no            | no               |
| `SuperAgentRun`        | yes            | no            | no               |
| `IssueRun`             | yes            | yes           | no               |
| `Compact`              | no             | yes           | no               |
| `Cron`                 | yes            | no            | no               |
| `CronNotification`     | no             | no            | no               |
| `Spawned`              | yes            | no            | no               |

- `is_attended` — a human can see and answer asks raised by the turn. See
  [`human-ask.md`](human-ask.md#attendedness) for why each kind sits where it
  does.
- `is_user_facing` — the user is directly in the conversation, so a turn
  failure surfaces as a terminal error notice (`AgentActor::run_agent_loop`).
  Title generation is narrower and stays `UserChat`-only: a `Resume` turn's
  session already has a title.

`TurnOutput` does not split this way — it has only `Message` and `Structured`, the two shapes any turn can produce.

### Turn owns its behavior

`Turn` is not a passive data struct — it encapsulates the state machine:

- `Turn::new(session_id, origin, input, parent_turn_id)` — constructor with ULID, `Pending` status, timestamps. `origin` is supplied by the caller; `input_kind` is projected from `input`.
- `Turn::transition(target, ...)` validates the edge and final output before changing any fields. Recovery uses `cancel_at` to set the end time to the last observed activity or actor crash time.
- Convenience methods: `start()`, `complete(output)`, `fail(reason)`, `cancel(reason, partial_artifacts)`, `stuck(reason)`, `recover(reason)`
- `Turn::is_terminal()` — true for `Completed | Cancelled | Failed`
- `Turn::is_chat_turn()` — the chat-turn subset predicate (see above)
- `TurnStatus::needs_recovery()` — true for `Pending | InProgress | Stuck` (consumed by admin queries that surface in-flight turns)

Both in-memory and persisted transitions use `TurnStatusKind::transition_times`.
- `started_at` is set on first entry to `InProgress` (not on recovery re-entry)
- `ended_at` is set on entry to any terminal state (`Completed`, `Cancelled`, `Failed`)

This keeps the state machine invariants co-located with the type and makes them testable without any storage dependency.

### Delivery and ownership

`TurnLifecycle::begin_fresh(spec, &token)` allocates a ULID for an ordinary
execution. `begin_turn(id, spec, &token)` accepts a preallocated ID. Both
use the primary key of `turns` to elect one owner across concurrent calls
and restarts. `TurnSpec` carries the owning session, root trigger, parent
Turn ID and complete typed input. Redelivery must reproduce all four,
including the same sanitized payload. A mismatch returns
`TurnError::IdentityConflict` without exposing the existing input or output.

| Result of `begin_turn` | Caller action |
| --- | --- |
| `TurnStart::Started(guard)` | Hold the guard through execution and settlement. Only this caller may run the body. |
| `TurnStart::Active(turn)` | Reconcile the existing pending, in-progress or stuck row. It may belong to an interrupted execution. |
| `TurnStart::Terminal(turn)` | Read the winning status, timestamps and `final_result`. Redelivery emits no events. |

`get(&id)` reads a snapshot without claiming execution. The fixture helper
`start_turn` creates a pending row without an execution scope and is
available only in tests and with `test-support`.
Agent code uses the [scope helpers](agent.md#turn-execution-and-redelivery).
Once inserted, even a pending row blocks a second execution. Recovery
settles orphan rows and never hands their IDs to a new owner.

The [owner dispatcher](super-agent.md#foreground-routing) creates a
`super_agent_route` Turn with origin `SuperAgentSession` and no parent.
`SuperAgentRouteInput` identifies the accepted event, its position, user
ordinal, attempt number and digest of the bounded snapshot including local
candidate bindings. The structured terminal output repeats this input and
stores the validated plan. The decision can recover this output before
another call. Trace queries omit the private plan. Receipt, echo and
assistant delivery use no extra Turns.

The [native Worker](agent.md#native-worker) uses
`SuperAgentRunInput`, also exported as `baybo_super_agent::ExecutionRequest`.
Its `turn_spec()` pairs the frozen claim with `SuperAgentWork` and no
parent. Storage uses `super_agent_run` and the existing typed payload
codec. The stored input requires the complete Agent binding.
`Turn::redacted_for_trace` omits the Agent binding from the frozen
request so a trace export cannot serve as a dispatch request. Status
details, spawned child prompts and final results remain available for
inspection. The scheduler's result operation resolves the deliverable for
SuperAgentSession. A question's sanitized text lives in the same structured
output and is read separately through the Super Agent domain.
`retain_execution` keeps the parent registration
live until the last owned actor or Job has finished cleanup.

### Conditional writes and notifications

`TurnLifecycle` starts a newly inserted turn from its known pending state.
Other transitions read the header. `TurnStore::transition` checks the ID and
expected status before applying a `TurnUpdate`.
Only the successful writer publishes.
A loser rereads the winner. A competing cancellation retries against a
new non-terminal state and succeeds without writing against a terminal
state. Other lost transitions return `InvalidTransition`. Only `start`
from `Pending` publishes `Started`. Returning from `Stuck` uses `recover`
and preserves the first start time. A completion requires a final output.

The `tokio::sync::broadcast` bus carries the turn ID, session, parent,
input kind and phase for each start and terminal edge. A completion also
carries the persisted reply ordinal when available. Subagent waiters
watch terminal edges, the TurnState projector recomputes on each edge,
and the push dispatcher filters completed replies. Subscribers that lag
reconcile using durable reads such as `get` or `active_turn_started_at`.

### Cancellation and exit confirmation

Use one shared `TurnLifecycle` for the gateway, including its stop and
recovery paths. Each delivery acquires a scope guard before the insert.
Only the winner registers its execution token. A cancellation arriving
after insertion but before registration is retained with its reason and
partial artifacts. Registration trips the token immediately in that case.
A cancelled token at admission prevents entry, and the agent checks again
immediately before invoking the body. After entry, stopping is cooperative.

For an existing ID, `cancel(&id, reason, artifacts)` signals the owner and
attempts the conditional transition. For a delivery that might still be
queued, call `cancel_or_create(id, spec, reason)` with its original spec.
If the ID is absent, it inserts a cancelled row with no start timestamp
and publishes `Cancelled` without a `Started` event. That row blocks late
delivery even after a restart. An ordinary `cancel` returning `NotFound`
gives no such guarantee. If a row exists, `cancel_or_create` checks the
original request before signalling the owner. Any existing terminal
result stands, including a completion that won the race.

Cancellation tokens belong to the lifecycle that registered them. A separate
process can persist `Cancelled` without signalling a live scope. Repeating
`cancel` or a matching `cancel_or_create` on the owner signals that scope,
including the window before registration. The original reason, artifacts
and end time stand. Only the writer publishes the terminal edge. A conflicting
spec, a completed or failed row, and recovery via `cancel_at` never signal
a token on this path. The [operator command](cli.md#turn-cancellation) reaches
the owner's lifecycle through the Gateway when online.

After a successful stop request, call `wait_until_idle(&id, timeout)` on
the same lifecycle. The timeout covers both the durable lookup and the
wait for the last guard to drop, including error and panic unwinds.

| Result | Meaning |
| --- | --- |
| `Ok(TurnIdle::Exited)` | The tracked scope drained, or a terminal row has no tracked scope. Tracking precedes insertion and the same ID cannot start again. |
| `Ok(TurnIdle::TimedOut)` | The lookup or the wait exceeded its budget. The scope may still be running even if the row is terminal. |
| `Ok(TurnIdle::Unconfirmed)` | The row is missing, or the row is open and no scope was observed. |
| `Err(error)` | The durable lookup failed. |

Only `Exited` confirms local exit. Keep reservations and reconcile on all
other outcomes. A timeout grants no right to rerun. Detached jobs and
other processes have independent lifetimes.

The [Work scheduler](super-agent.md#gateway-scheduling) also needs evidence
after a partial boot repair. `wait_until_tree_idle` drains the root and
visits every descendant under one deadline, including children of terminal
parents. An open child or a remaining cleanup guard prevents release.
The Worker holds its root reservation through owned Job and process
cleanup. During live recovery it checks the persisted child trees first.
Only a matching local admission with a drained reservation and verified
claim can use `TurnRecovery` to close the original root and its trace.
Elapsed time grants no right to execute another attempt.

For an active Work execution, `TurnCancellationGuard::request_cancel`
signals the local token and latches the first cause. The owning scope
still writes the terminal state through its lifecycle. A denied claim
that has yet to start uses `cancel_or_create` on the original ID and spec.
Both paths preserve `WorkGrantRevoked` or `WorkGrantExpired` for recovery,
so a later grant cannot turn an interrupted denial into a safe retry.
The scheduler still requires terminal evidence and a drained tree before
releasing capacity.

These Work-only cancellation reasons use the existing serialized Turn
status. Deploy readers that recognize `work_grant_revoked` and
`work_grant_expired` before enabling intake. Older readers cannot decode
Turns with those reasons.

### Recovery

`TurnLifecycle::latest_issue_run(session, run_id)` reads the session with
the [complete recovery query](storage.md#transaction-boundaries), newest
first by creation time and Turn ID. It matches the typed `IssueRun` input
and returns the Turn and original brief timestamp together. An active or
interrupted match takes precedence over an older terminal match. Errors
propagate to [Project](project.md#the-run-ledger) and the live waiter.

The state-machine and storage shape support recovery of non-terminal turns
(`Pending` / `InProgress` / `Stuck`). `baybo_agent::recovery` owns the cross-table
repair because it has both turn and trace stores:

- Boot recovery scans all non-terminal turns from the prior process, closes any
  half-open trace rows at the last observed activity time, and calls
  `TurnLifecycle::cancel_at(..., SystemCrash, ...)`.
- Actor panic recovery scans all open turns of the panicked session,
  closes their half-open trace rows at the actor crash time, and cancels them as
  `SystemCrash`.

`cancel_at` returns `true` only when recovery wrote the cancellation.
If a competing terminal write won, recovery leaves it intact, sends no
second event and excludes it from `RecoverySummary::turns_cancelled`.

`CancellationDetails::partial_artifacts` remains the resume hook for spans that
completed before cancellation; content itself lives in trace.

### Turn hierarchy

Turns support parent-child relationships via `parent_turn_id`. Child success/failure does not auto-rewrite parent state — that's upper-layer business logic. `list_children()` returns only direct children.

### Per-trigger queue / preempt policy

The turn state machine itself is trigger-agnostic, but the actor that drives it follows per-trigger policy. The actor is a serial loop over a priority mailbox, so nothing a *trigger* carries preempts a running turn — only the subagent token tree does:

| Session trigger | New trigger arriving while a turn is `InProgress`                |
| --------------- | ---------------------------------------------------------------- |
| `User`          | Queue / inject: lands in the actor mailbox at `Trigger` priority (see below) |
| `Cron`          | Queue: actor mailbox holds it until the current turn is terminal  |
| Subagent (any)  | Preempt: parent's cancellation token tree propagates downward     |

A running turn drains leading non-slash user inputs at each tool boundary.
Inputs still queued at the end become the next turn. New messages never
preempt an LLM call. Users can explicitly interrupt a reply with `/stop`.

`/stop` requests `UserStopped` for the in-flight chat turn and its active
descendants. The first committed terminal status stands. Draining the
supervisor's background-job registry separately suppresses delivery of
stopped jobs. See [background notifications](../background-notifications.md).

### Collaboration with Trace

| Dimension      | Turn                                                 | Trace                                                       |
| -------------- | ---------------------------------------------------- | ----------------------------------------------------------- |
| Focus          | State                                                | Content                                                     |
| Key fields     | `status`, timestamps, hierarchy, `final_result`      | `step_id`, `span_id`, kind-specific input/output/provenance |
| Sensitive data | Sanitized JSON only                                  | Sanitized payloads/summaries only                           |

`TurnLifecycle` lives in this crate; `SpanRecorder` (in `baybo-trace`) is its peer facade. They do not share a transaction; cross-table consistency is reconciled by the recovery scan (per-table transactions, eventually consistent).

## Constraints

- `input` / `final_result` / `CancellationDetails::partial_artifacts` store sanitized JSON / span-id lists only — sensitive values must already be placeholders
- `Turn.origin` is supplied by the caller via `TurnSpec.origin`; it is not validated against the payload. Only `input_kind` is projected from `input`
- Does not depend on `trace`, `llm`, `tools`, or `agent`. Depends only on `baybo-model` (IDs) and `baybo-store` (the `TurnStore` trait + its row DTO).
- The in-memory `TurnStore` fake in `test_support` is gated behind the `test-support` feature so it never ships in release builds. Downstream test crates pull it in via `baybo-turn = { workspace = true, features = ["test-support"] }`.

## Collaboration

| Module    | Role                                                                                                      |
| --------- | --------------------------------------------------------------------------------------------------------- |
| `agent`   | Consumes `TurnLifecycle` to drive turns through the agent loop; holds the scope guard through settlement |
| `trace`   | Provides `SpanId`; `CancellationDetails::partial_artifacts` references trace spans; recovery coordinates with the trace scan    |
| `store`   | Owns the `TurnStore` trait + its `TurnRow` DTO and `StorageError`; this crate converts `Turn` ↔ rows |
| `storage` | Provides the sqlite implementation of `TurnStore` (from `baybo-store`) over the `turns` table, shuttling rows; depends on `baybo-turn` only as a dev-dependency |
| `session` | `Session.trigger.kind()` is recorded as `Turn.origin`; `Lineage` consumes `parent_turn_id`                       |
