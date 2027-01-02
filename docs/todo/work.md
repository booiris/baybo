# Baybo Work design and implementation plan

**Status.** Step 03 implements [Super Agent work](../modules/super-agent.md)
on the [shared log](event-log.md). Step 04 has delivered the
[shared Turn lifecycle](../modules/turn.md#delivery-and-ownership). Step 05 runs the
[native Worker](../modules/super-agent.md#native-execution-and-step-06-handoff)
on demand through the ordinary Agent loop with
[per-item restrictions](super-agent.md#worker-permissions).
Step 06 starts [scheduling and recovery](../modules/super-agent.md#gateway-scheduling)
automatically in the resident Gateway. Step 07 supplies owner queries and the
session inbox. [09A](../modules/super-agent.md#owner-intake) accepts natural
language messages and recovers pending decisions. [09B](../modules/super-agent.md#foreground-routing)
runs the Dispatcher independently of the Web interface.

This plan covers work that spans turns, the first Super Agent execution contract
and the order of delivery for one workspace, one long-running Gateway and SQLite.
[Super Agent](super-agent.md) describes user interactions and permissions.
The [Event Log](event-log.md) defines shared events, consumer progress and replay.

Start with a common vocabulary and implement the first complete path in Super Agent.
To decide whether a feature needs Work, ask what Baybo still owes the user after
every Turn and background job has ended. If an existing domain object owns that
obligation, use it. The first release needs no global `baybo-work` crate, shared
task queue or cross-domain work table.

- For ownership decisions, see [Concepts and boundaries](#concepts-and-boundaries).
- For Rust and SQLite, see [State and data](#state-and-data), the
  [execution protocol](#execution-protocol) and [recovery and stopping](#recovery-and-stopping).
- For delivery planning, see the [implementation plan](#implementation-plan)
  and [rollout and acceptance](#rollout-and-acceptance).

## Following a project run

The user asks, “Watch this run of Mobile #42. If it fails, find out why.
No need to tell me if it succeeds. Remind me at 18:00 if it’s still running.”

Super Agent confirms the exact `run_id` and permissions, then creates one work item.
If the Gateway restarts at 15:00, it must still know who is waiting, what they
are waiting for, when to check, what it may read and where to send the result.
All agents may be idle at that point.

```mermaid
sequenceDiagram
    participant U as User
    participant W as Super Agent
    participant S as Project and Cron
    participant A as Worker
    U->>W: Watch this run
    W->>S: Confirm the run and deadline
    W-->>U: Watch active
    Note over W,A: Waiting survives a restart and uses no Worker slot
    S-->>W: 18:00 deadline
    W->>S: Check the specified run
    S-->>W: Still running
    W-->>U: Send one reminder and keep watching
    S-->>W: Run failed
    W->>A: Analyze the authorized summary
    A-->>W: Test logs missing, end this Turn
    W-->>U: Request the logs
    U->>W: Reply to the question with the logs
    W->>A: Same work item, new attempt and Turn
    A-->>W: Report and evidence references
    W-->>U: Deliver the analysis
```

This example uses one work item and two Worker attempts. The reminder needs
no model call. A successful run could close the item silently without a single
Worker attempt. A routing decision can have its own Turn. Displaying an
accepted input or a result requires only a transcript append. Stopping the
watch leaves the project run alone.

## Concepts and boundaries

| Concept | Question | Who decides | Lifetime and evidence |
| --- | --- | --- | --- |
| Work | What result do we owe the user and who acts next? | Owning domain | From Work creation until completion, failure or cancellation, across wake-ups and restarts |
| [Task](../modules/task.md) | What steps are in this session’s plan? | Model via `Task*` tools | `session_tasks` persists across turns. Checking off or removing a step leaves Work unchanged. |
| [Background Job](../background-notifications.md) | Which command or subagent is still running? | Job manager and Supervisor | In-flight registration is local to the process. The session can persist result collection and delivery state. |
| [Turn](../modules/turn.md) | What happened during this session execution? | `TurnLifecycle` | Execution, cancellation and terminal state for one input. A Turn may make many model or tool calls or run without inference. |
| Attempt | Which inputs did this claim cover and which Turn may run? | Super Agent | From claim to settlement. At most one Worker Turn can start. Cancellation can precede startup. |
| [CronJob and CronExecution](../modules/cron.md) | When should a schedule fire and which slots have fired? | Cron | The definition and each fire persist separately. Successful dispatch confirms the agreed handoff only. |
| [Business event](event-log.md) | Which fact has committed? | Producing domain | Independent consumers can replay facts. Reading one again grants no new authority. |

### Choosing the right object

1. Use a Turn for ordinary questions, compaction and individual inference runs.
   Use Tasks for planning and Jobs for background commands.
2. Cron handles “Run this prompt at nine every morning.” Following an incident
   until resolution or cancellation needs durable state that the user can address.
3. Keep a goal on an existing Issue when it fits. Create separate Super Agent Work
   for “Watch this issue and report back” only if the follow-up has its own
   success criteria, permissions or stop action. Store a reference to the issue.
4. Split a request into two items when the user can cancel, wait for and receive
   each result independently. One report based on three sources usually needs
   one item. The Worker plans its own steps.

These objects have no fixed hierarchy. A Turn can stand alone and one item
can span multiple Turns. Authorized subagents and background Jobs retain
their own lifecycle. Track the owning item and attempt until the result or
stop is confirmed. Chat’s [`work_steps`](../turn-progress-events.md)
continues to display progress within a Turn with its existing sync semantics.

### Reusing domain capabilities

| Module | Retains ownership of | Handoff |
| --- | --- | --- |
| Super Agent | Goals, grants, open questions, subscriptions, current attempt and results | Commit events, send a bounded execution request and give SuperAgentSession a verifiable delivery request. |
| [Project](../modules/project.md#the-run-ledger) | `issues`, `issue_runs`, comments, concurrency, budgets and worktrees | Publish `IssueRunSettled` on first settlement and expose an authorized summary of the exact run. |
| Cron | Time zones, slot deduplication, execution snapshots and ordinary delivery recovery | Only alarms targeting Super Agent wake Work. The same fire cannot also open a normal Cron session. |
| [Skills](../modules/skills-assessor.md) | Risk verdict cache and assessments recovered by content version | Continue using the local queue. Create Work only for a goal requiring follow-up across domains. |
| Chat and Agent | Sessions, Tasks, Turns, Jobs, Trace and approvals | Execute, cancel and retrieve durable results by ID while preserving existing chat behavior. |

Project can requeue an interrupted `issue_run` and reuse its session after a
crash. Super Agent requires a new attempt for a retry once a Turn is terminal.
Keep the state machines separate and preserve the distinction between
`issue_runs` and Super Agent attempts.

## State and data

These states apply only to Super Agent. `SuperAgentManager` validates transitions.
SQLite conditional writes resolve races. Each work item has at most one active
attempt. The model can submit structured proposals only.

| State | Entry condition | Next action |
| --- | --- | --- |
| `Queued` | Pending input or a scheduled safe retry | Claim at `retry_at` after checking limits and permissions. Cancel directly before claim. |
| `Running` | Attempt and capacity reservation persisted | Look up the Turn and settle. The UI distinguishes claimed from started using the Turn. |
| `WaitingEvent` | Verifiable wake condition recorded | On a match, queue, close silently or remind once. Recurring work can wait for the next period. |
| `WaitingUser` | Missing material, clarification, renewed permission or verification | Accept only a valid answer to the current question. Recheck, then queue or close. |
| `Stopping` | Valid stop request during execution | Block new execution. Move to `Cancelled` on confirmed exit. Keep showing stopping after timeout. |
| `Done`, `Failed`, `Cancelled` | Result or silent decision committed, unrecoverable failure or confirmed stop | Automatic input cannot reopen the item. An explicit continuation requires a new linked ID and fresh authorization. |

Queued and waiting items use no root Worker slots. Release each root or
child reservation when that execution exits. Registering an alarm crosses domains.
Persist its target, revision and scheduled time first. Show it as pending until
registration succeeds, then confirm the watch. Track delivery independently
of the terminal state.

### Initial storage

Follow the [storage principles](../architecture.md#business-events-and-current-state).
The names below describe constraints. Implementation will settle the Rust types and migrations.

| Durable fact | Proposed location | Constraints and queries |
| --- | --- | --- |
| Current commitment | Super Agent’s `work_items` | Address by instance, owner and `work_id`. Store goal, completion criteria, source, Agent identity, recoverable grant and restrictions, limits, state, version, next condition and result reference. Fetch bounded batches by state and due time. |
| Active attempt | Same work row | Worker session ID, current `attempt_id`, preallocated `turn_id`, `through_seq`, reservation and retry details. Use conditional writes for claim and release. |
| Event routing | Super Agent’s `work_subscriptions` | Find active work by scope and `thread_key`. Allow one active subscription per topic and item. Record start position, expiry conditions and version. |
| Ordered input | `WorkInputAssigned` events and assignment and consumption positions on the item | Deduplicate by scope, `work_id` and source `event_id`. Read ranges in assignment order within each item and preserve source references. |
| Execution history | `AttemptClaimed`, `AttemptEnded` and [Turn](../modules/turn.md) | Join by `attempt_id`. Turn holds execution and report, Trace holds the steps. Avoid scanning all work for history. |
| Routing decision | `SuperAgentInputDecided`, `WorkInputAssigned` | One disposition per receipt and user ordinal. A reply or clarification closes the receipt without Work. Preserve the order of assigned items. |
| Session progress | `SuperAgentInputAccepted`, `NotificationRequested`, independent cursor and SuperAgentSession messages | Use the acceptance or notification event ID as `source_event_id`. Uniqueness within a session proves that the append succeeded. |

The platform supplies the shared log and consumer progress. Start with one
current-state table and add subscriptions when routing by topic. Defer separate
tables for attempts, inputs, outbox, rules and history. If notifications need
independent backoff without blocking one another, evaluate per-item delivery
state under the [consumer contract](event-log.md#write-and-consumption-contracts).
Retention must cover pending inputs, deduplication evidence and promised history.

**Three sequences serve different purposes.** Consumers advance by Event Log
`seq`. Work records assignment order in `input_seq`. SuperAgentSession displays messages in
`ordinal` order. While event 10 awaits interpretation, event 11 can go directly
to B as input 1. If event 10 later goes to B, it becomes input 2. Even if B
has already consumed input 1, its next Turn will see the addition.

## Execution protocol

### Operations by caller

Each caller gets the operations its role requires. The storage adapter supplies
transactions. The owning module defines each interface. The first release
does not require a shared `WorkStore` for all modules.

| Caller | Operations | Result and boundary |
| --- | --- | --- |
| Authenticated Gateway | Accept a message, look up by receipt or ID and stop a specific item | Return a receipt or filtered summary. Derive the owner from authentication. Reject caller-supplied identity. |
| Dispatcher | Submit routing proposal | Super Agent rechecks scope, versions and actions and returns the committed decision. |
| Event consumer | Process input, verify subscriptions and check deadlines | Super Agent deduplicates and advances state. External message content grants no authority. |
| Scheduler | Claim due work, reconcile and settle | Receive a bounded request with input range, permission limits, execution IDs and budget. |
| Agent runtime | Start or retrieve a Turn by ID, cancel it and confirm exit | Use the existing Actor and Turn lifecycle. Return the persisted result without writing Work tables. |
| SuperAgentSession consumer | Read the deliverable version by ID and request a transcript append | SuperAgentSession’s single writer appends idempotently and returns the existing or new ordinal. |

### From intake to delivery

End each database transaction before waiting on a model, network, Actor mailbox
or cross-module call. `baybo-super-agent` decides allowed transitions. `baybo-store`
defines persistence operations. `baybo-storage` commits conditional writes and
events on the same SQLite connection. Send wake-ups only after commit.

1. **Accept and echo.** Validate the UUID and text, sanitize and deduplicate
   by owner scope and UUID. Store [restricted material](super-agent.md#write-order).
   Commit `SuperAgentInputAccepted` before returning its event ID as the
   receipt. Reuse the receipt for identical content. Signal the session inbox,
   which appends a single user row. No Work, execution grant or Turn is needed.
2. **Decide and assign.** [Scan ready receipts](../modules/super-agent.md#recovering-and-deciding-an-input)
   by acceptance position independently of the inbox cursor. Require a verified
   user ordinal and check for a committed decision before inference. 09B uses
   `SuperAgentRoute` to resolve references or request clarification. Check
   target ownership, permissions, versions, questions and limits. Commit
   `SuperAgentInputDecided` together with any changes and `WorkInputAssigned`
   facts. Assign stable IDs and preserve action order. Wake the scheduler only
   for assigned Work. Track replies and their delivery independently.
3. **Claim.** The candidate query determines order only. Check scope, `work_id`,
   version, `Queued`, due time and absence of an active attempt in a conditional
   update. The winner fixes the Worker session ID, `attempt_id`, preallocated
   `turn_id`, `through_seq` and permissions, reserves local capacity and appends
   `AttemptClaimed` in one transaction. Other contenders take no slot and send
   no message. Read ordinary inputs in `(consumed_seq, through_seq]`. Check
   required verification evidence first, even beyond the batch boundary.
4. **Execute.** Subscribe to lifecycle events before sending the bounded request
   to the designated Worker. The Worker calls
   [`with_turn_id`](../modules/agent.md#turn-execution-and-redelivery). Only the
   caller that inserts the Turn may enter its body. Turn checks session, root
   trigger, parent Turn and complete input. Step 05 validates the work item,
   attempt and input range and reconstructs the same `TurnSpec` from the claim
   snapshot on redelivery. Halt and alert on identity conflicts. The winner
   enters the ordinary Agent loop once. Recheck claim and permissions before
   each model or tool call. One root Turn may contain many such calls.
5. **Settle.** Read and validate the structured report from the durable Turn.
   Match the current work item, active attempt, Turn and allowed state. Release
   the reservation, record `AttemptEnded`, advance the consumed position and set
   the next state together. Write `NotificationRequested` in that transaction
   when delivery is due. Return the original decision for duplicate reports.
   A stale attempt cannot release a newer attempt’s reservation.
6. **Report.** The SuperAgentSession Actor verifies recipient, result version, permission
   and suppression decisions. Use an [idempotent transcript append](../modules/storage.md#session-transcript-the-append-only-ordinal-log).
   Advance the contiguous cursor only after appending, finding the original row
   or durably recording suppression. Retry delivery alone on failure. Reporting
   uses read-only replay with no notifications, execution or live cursor updates.

**Redelivery and retry.** If a mailbox message disappears, resend the original
`attempt_id + turn_id`. Allocate two new IDs only after a confirmed failure when
a retry is safe. The claim already stores the association. Reconcile by Turn
primary key without guessing from the latest session Turn or adding a mapping table.

### Evaluating completion

The Worker writes a versioned report to
[`TurnOutput::Structured`](../../crates/turn/src/kind.rs). Check the format,
reference ownership, permissions and completeness. Keep intermediate tool
results in the Work session. Check required child outcomes and receipts before
declaring success. A broken report does not justify repeating a write.

| Outcome | Domain action |
| --- | --- |
| `Ready` | Commit only after the completion criteria hold and no valid input remains unprocessed. Recurring items wait for their next period. |
| `NeedInput` | Persist the question and `question_id`, end the Turn and enter `WaitingUser`. Stale answers cannot wake work or grant permission. |
| `Wait` | Accept only authorized, verifiable conditions. Register the subscription or scheduling intent and enter `WaitingEvent`. Recover failed registrations. |
| `Blocked` | Enter `WaitingUser` when the user can resolve the issue. Otherwise record a specific failure. |
| Execution failed or interrupted | Keep unprocessed input. Limit retries with backoff to safe operations. Ask a person to verify uncertain effects. Fail after exhausting retries. |

**When a follow-up races completion.** B claims through input 4. The user adds
input 5, “Remove client names.” The version changes. On a failed conditional
update, reread the item and check the active attempt. If it still matches,
settle through 4 and queue input 5. Keep the draft in Trace and withhold
it from SuperAgentSession and automatic memory writes. Settle and release capacity
exactly once. If stopping committed first, follow the stop protocol.
If completion committed first, new input requires explicit continuation.
Unrouted free text cannot prevent an earlier result from reaching the user.

### Concurrency and permissions

- **Capacity.** Rate-limit intake, foreground decisions, Workers and delivery
  separately. Reserve slots for user requests. Automatic work cannot fill the
  pool. Keep queries and stop actions available at capacity. One Actor writes
  each Worker session. Reap idle Actors while waiting and rebuild the waiting
  list from durable state.
- **Permissions.** Follow [Worker permissions](super-agent.md#worker-permissions).
  Persist the delegating identity, the original scope and any additional
  restrictions as a versioned snapshot or a reference to an immutable version.
  Reconstruct the same claim on redelivery. Check live policy before use.
- **Binding.** Require the accepted Agent identity and policy basis on every
  grant. Only the additional ceiling defaults to `Inherit`. Use explicit
  `MaterialsOnly` for private drafting from supplied notes. Reject a missing
  binding and require fresh authorization for an unrecoverable scope.
- **Limits.** Super Agent reserves concurrency and local call allowances during
  claim. [CostManager](../modules/cost.md) checks the model budget on each call
  and accounts for actual spend. Reconcile outstanding reservations on restart.
  Limit new inference when uncertain. Honor promised reminders that need no model.
- **Content.** Store only necessary sanitized facts and restricted references
  in events. Keep user text, attachment credentials and raw model output out of
  the shared log. Reauthorize each read. Report missing material on expiry
  without substituting content from another session.

## Recovery and stopping

Run the persistent service only while the [Gateway](../../crates/baybo/src/gateway_cmd.rs)
holds the workspace lock. Run existing [Turn recovery](../../crates/agent/src/recovery.rs)
and outstanding question recovery first. Reconcile work, reservations,
subscriptions, due schedules and consumer progress item by item. Preserve
in-flight state and alert on individual failures. Other reconciled items may
proceed. `baybo prompt` leaves the scheduler off.

| Interruption or race | Reconciliation | Prevent |
| --- | --- | --- |
| Accepted request, lost response | Recover receipt by key and resume pending input | A duplicate item |
| Echo committed, no decision | Scan by acceptance and verified user ordinal independently of inbox acknowledgement | Appending again or skipping a late echo |
| Decision committed, response lost | Load the disposition and any Work links, then resume outstanding delivery | Reapplying actions or inferring completion from empty arrays |
| Claimed attempt, missing Turn | Confirm execution never started or has exited, recheck authorization and resend the same attempt | A second concurrent Turn |
| Running Turn or missed broadcast | Check the exact Turn and execution liveness, then wait or request cancellation | Taking over on timeout |
| Turn recovered as `SystemCrash` | Evaluate cause, input, permissions and external effects before retrying | Repeating an operation with uncertain effects |
| Interrupted write | Query domain state or the original receipt. Verify uncertain effects before proceeding. | Inferring that a failed Turn never wrote |
| Child execution or Job still pending | Reconcile owned children by item and attempt. Recover waiting or cancellation. | Duplicate children or premature success |
| Completed Turn, running work item | Settle from the durable result. Suppress the report if stopping committed first. | Another model call |
| Live policy temporarily unavailable | Pause affected execution and delivery. Keep the original claim and SuperAgentSession cursor. | Discarding a valid notification during MCP initialization |
| Execution revoked or expired | Preserve the Turn cause and the Work denial. Release capacity after exit and retain any verification reference. | Replaying a forbidden attempt or ending a longer watch |
| Late alarm or report after stop | Record suppression against the schedule revision and attempt ID | Reopening terminal work |
| Message appended, cursor unconfirmed | Find the original row by notification event ID and acknowledge it | A duplicate message |

**Effect-aware retries.** Turn identity deduplicates admission. Across
attempts, reuse the same business operation key and check durable receipts.
The runtime can classify an authorized action as safe to repeat when it was
read-only, demonstrably never ran or supports idempotent replay. Failure,
cancellation and timeout alone cannot establish `RetrySafe`. Reconcile
confirmed effects and use `UncertainEffects` for unresolved ones. Keep
[`VerifyEffects`](../modules/super-agent.md#decisions-and-recovery) even
when the attempt budget reaches zero. A verification answer cannot add
attempts or extend the execution grant.

**Stopping and releasing capacity.** Block new calls and children, disable
subscriptions and invalidate schedules and unsent reports. Cancel directly
when no owned execution remains. Otherwise enter `Stopping` and reject stale starts.
Outside the transaction, use the same
[`TurnLifecycle`](../modules/turn.md#cancellation-and-exit-confirmation) for both operations.

1. Call `cancel_or_create(turn_id, spec, reason)` with the attempt’s original
   `turn_id` and `TurnSpec`. A missing Turn becomes a cancelled row that blocks
   late delivery. Preserve existing terminal results. Keep the attempt and alert
   on identity conflict or write failure.
2. Call `wait_until_idle(&turn_id, timeout)`. Only `TurnIdle::Exited` confirms
   local root exit. Release the root reservation only after that confirmation.
   On timeout, unknown liveness or lookup failure, keep the slot and reconcile.
3. Cancel owned subagents and Jobs by their domain IDs. Retain each remaining
   reservation until that execution exits. Commit `Cancelled` only after all
   owned executions have stopped. Leave observed external runs alone.

Use event wake-ups and periodic batch scans. At shutdown, stop claiming work,
wait a bounded time for active executions and leave unresolved items for recovery.
Shutdown preserves the user’s commitments. Preserve sessions, original
transcripts, summary cursors and bindings on every path.

## Implementation plan

Arrows show dependencies. Each change includes tests and module documentation.
Prioritize owner messages and decisions. Use an isolated Gateway and SQLite
for server integration before connecting the Web interface.

```mermaid
flowchart TB
    E["01 Shared Event Log"] --> P["02 Project settlement events"]
    E --> W["03 Work state and storage"]
    T["04 Idempotent Turn start and exit confirmation"] --> A["05 Reuse the native Agent loop"]
    W --> A
    A --> R["06 Scheduling and recovery"]
    R --> H["07 Intake and SuperAgentSession"]
    P --> S["10 Watch a project run"]
    H --> I["09A Message receipts and pending decisions"]
    I --> D["09B Natural language Dispatcher"]
    D --> L["09C History and continuation"]
    H --> V["08B Read-only Work panel"]
    V --> U["08A Main session and composer"]
    I --> U
    D --> S
    W --> C["11 Targeted Cron triggers"]
    S --> B["12 Deadlines and recurring briefs"]
    U --> B
    C --> B
```

### Phase 1 — Durable state and execution guarantees

**01 Shared Event Log and independent cursors** is implemented.

- Steps 02 and 03 reuse the [SQLite append operation](../modules/storage.md#publishing-inside-a-domain-write)
  in the transaction that changes domain state. The [log contract](../modules/storage.md#business-event-log)
  covers scoped readers, acknowledgements and read-only replay.
- The [file-backed tests](../../crates/storage/src/sqlite/event_log/tests.rs)
  cover concurrent append, key conflicts, rollback, upgrades, unknown versions,
  two independent readers across restarts and replay without moving their checkpoints.

**02 Project produces the first live event** depends on 01 and can run alongside 03.

- In [settlement](../../crates/project/src/settle.rs) and
  [storage](../../crates/storage/src/sqlite/project.rs), commit the first successful
  conditional update, the existing `RunSettled` timeline entry and the new
  `IssueRunSettled` event together. Preserve timeline readers. Include run and
  timeline references in the event. Send invalidations, cleanup hints and wake-ups
  after commit. [`finish_run`](../../crates/project/src/manager.rs) must distinguish
  success, prior settlement and write failure.
- Cover completion, operator cancellation, failure before startup and recovery.
  Roll back everything on event append failure. Retry settlement with the original
  result. Two contenders must produce one settlement event and one timeline entry.
  Provide an authorized summary by exact `project_id + issue_id + run_id`.

**03 Super Agent work state and SQLite transactions** is implemented in
[Super Agent](../modules/super-agent.md) with a test executor.

- `SuperAgentManager` owns decisions. The [SQLite adapter](../modules/storage.md#super-agent-work)
  commits changes to `work_items` with assignment, claim, settlement and stop
  events. Persistent services and user entry points remain pending.
- [File-backed tests](../../crates/super-agent/tests/work.rs) cover competing claims,
  assignment of input 11 before 10, additions during execution, stale answers,
  late reports, capacity release and rollback on event failure.

**04 Idempotent Turn start and exit confirmation** is implemented independently of 01.

- [`with_turn_id`](../../crates/agent/src/runtime/scope.rs) returns
  `TurnRun::Executed`, `Active` or `Terminal` on success. The latter two return
  existing snapshots only. `Active` includes pending and stuck rows, so it cannot
  prove execution liveness. Ordinary `with_turn` still generates IDs.
- [`TurnLifecycle`](../../crates/turn/src/lifecycle.rs) resolves completion,
  failure and cancellation races through [conditional writes](../modules/storage.md#transaction-boundaries).
  Only the winner broadcasts. Step 05 reuses the execution entry point.
  Step 06 follows [recovery and stopping](#recovery-and-stopping).
- Cover concurrent redelivery of one ID, identity conflicts, cancellation before
  and after registration, terminal races, Actor panic, startup recovery and
  timeouts. Check execution and cancellation for Chat, Cron and Subagents.

### Phase 2 — Accept requests while work runs

**05 Reuse the native Agent loop for Work** depends on 03 and 04.

- Route `SuperAgentRun` through the ordinary AgentLoop and ToolExecutor.
  Keep independent sessions, claim validation, structured output and controlled
  delivery. Replace the single-call limit, blanket tool denial and unconditional
  retry classification with [per-item policy](super-agent.md#worker-permissions)
  and reconciliation of actual effects.
- With identical identity and settings, compare against an ordinary Agent.
  Without additional restrictions, allow a permitted read, edit, test and
  revision within one Turn. Redelivery must never enter that loop twice.
- Repeat with a read-only restriction. Deny writes through direct tools, Bash,
  MCP and children. Cover missing approval, revocation, compaction, reload,
  missing bindings, cross-item reads, crashes after writes and Job cancellation.
  Preserve ordinary Chat approvals and delivery.

**06 Persistent scheduling, cancellation and recovery** depends on 05.

- Start the scheduler at [Gateway startup](../modules/bootstrap.md#owner-work).
  Require authenticated material access and live policy before dispatch.
  Implement bounded concurrency, reservations, stopping, backoff, startup
  reconciliation and occasional scans. Check owned executions and receipts.
  Settle from durable results. Broadcasts reduce latency only.
- Inject failures at every [recovery point](#recovery-and-stopping). Cover partial
  startup repair, missed broadcasts, B progressing while A never returns and
  pending work surviving shutdown. Verify zero model calls while idle.

**07 Owner queries and SuperAgentSession delivery** supplies restricted
materials, owner status, precise cancellation and the independent inbox.
The Actor appends owner inputs and authorized Work notifications idempotently.

**09A Natural language intake** uses the 07 services.

- Accept only `client_event_id` and `content`. Return a durable receipt without
  waiting for a model or Worker. Expose `pending`, `handled` and `assigned`
  progress. Preserve creation, supplementation and answers as domain actions.
- Exercise a full pool, offline model, races, missed signals and restarts
  on both sides of the user append. Recover late echoes and reuse committed
  decisions. Generate the OpenAPI contract and Web client types.

**09B Natural language Dispatcher** runs on 09A independently of 08.

- Run a bounded `SuperAgentRoute` on the main Actor for [structured decisions](super-agent.md#routing-rules-and-model-decisions).
  Support replies, clarification, one or more new items, additions, answers
  to current questions and confirmed targeted stops. Keep authorization,
  approval and external effect verification outside model control.
- Recover interrupted decisions and delivery. Test ambiguity, stale proposals,
  duplicate attempts, outages and notifications that cannot trigger routing.
  09C will extend long history, references and continuation after terminal states.

**08 Web interface** can proceed alongside the server work.

- 08B supplies the read-only Work panel against the 07 queries. 08A combines
  08B and 09A with the [Web](../webui.md) composer, receipt reconciliation,
  main session history and reconnect recovery. Selection only affects browsing.
- First verify independent messages and echoes through restart. The first user
  trial also requires 09B. Block A and submit B. B can finish first. Fill the
  pool and submit C. Verify C receives a receipt. Stopping A leaves B alone.

### Phase 3 — Proactive follow-up

**10 Watch a specific run** follows the owner trial and uses 02 and 09B.

- Add `work_subscriptions`, topic routing and start positions. Read back from
  Project immediately after registration to catch settlement around that time.
  Observe authorized targets only. Close silently on success and analyze failures
  as agreed.
- Test settlement before and during subscription, repeated signals, late events
  after revocation and two items consuming one event. Preserve board read state
  and leave retries to the user.

**11 Durable Cron handoff** depends on 03 and can run alongside 05 through 10.

- Add a versioned Super Agent target to schedule definitions and execution snapshots.
  Keep the existing path for legacy data. Append `CronExecutionRecorded` in the
  [execution transaction](../../crates/storage/src/sqlite/cron.rs) and mark durable
  handoff complete for Super Agent targets in that transaction. Cover
  [manual fire, recovery and ticks](../../crates/cron/src/scheduler.rs).
  Keep target creation disabled until the consumer is ready.
- Kill the process after recording execution and before advancing the schedule.
  A one-shot schedule should end and a recurring one should advance once. Verify
  slot deduplication, stale revisions, no ordinary Cron session for Super Agent and
  unchanged one-shot delivery and recurring sessions.

**12 Deadlines, recurring briefs and end-to-end acceptance** depends on 08, 09B,
10 and 11.

- Connect schedules and subscriptions under the
  [Super Agent timing policy](super-agent.md#project-events-and-schedules).
  Implement overdue checks, deduplication of failure analysis, coverage windows,
  muting and permission revocation. Use the main session to create, confirm and stop watches.
- Use a virtual clock to make failure and deadline coincide. Produce one analysis.
  Cover time zones, missed periods during downtime, unchanged inputs skipping
  inference, revoked permissions and late reports. Reproduce the opening example.

## Rollout and acceptance

Validate 09A and 09B through the Gateway independently of Web. Combine
08A, 08B, 09A and 09B for the first user trial. Project subscriptions and
Cron consumption follow separately.

| Checkpoint | Observe | Pause or rollback |
| --- | --- | --- |
| Log and execution | Coverage start per producer, append failures, consumer position and lag | Pause new consumers. Keep committed events and existing domain reads and writes. |
| Owner messages | Intake latency, oldest pending decision, queued items, active attempts, unconfirmed exits and pending deliveries | Pause claims. Keep intake, queries, stops, in-flight settlement and promised deliveries. |
| Proactive follow-up | Trigger latency, suppression reasons, duplicate analyses, spend and overdue reminders | Stop creating watches and list active commitments. Transfer existing alarms to a compatible consumer or mark them paused. |

The [Gateway](../modules/bootstrap.md#owner-work) starts owner
intake, the scheduler and the SuperAgentSession consumer together.
Test restarts with unfinished decisions and Work. Never fall
back to ordinary Cron inference for Super Agent schedules. Preserve sessions,
history and pending work on rollback. Log only scoped IDs, state and sanitized
reasons in logs and metrics.

Run module tests for each PR and follow [testing conventions](../testing.md)
for shared fixtures. Integration checks include `cargo nextest run --workspace`,
Clippy, Rustdoc, affected protocol generation checks and [web tests](../web-unit-tests.md).
See [product acceptance](super-agent.md#phases-and-acceptance) for performance
targets and measurements.

### When to share implementations

When a second real consumer appears, run the same concurrency, stop and recovery
tests in both domains. Extract shared behavior only where claims, attempt
identity, idempotent settlement and recovery agree. Keep authorization, budgets,
retries and user-visible states local. For common queries, combine read-only
domain summaries first. If Project needs to requeue the original run, keep
sharing events and Turn capabilities. A unified display can use existing records.
