# Super Agent

[`SuperAgentManager`](../../crates/super-agent/src/lib.rs) in `baybo-super-agent`
tracks commitments across Turns. The [SQLite adapter](storage.md#super-agent-work)
persists each transition. Each owner has one **SuperAgentSession** per
instance. This is the owner's long-lived main Agent conversation. Its
current responsibilities are recording accepted inputs, questions, results
and public failures. Each Work has a separate Worker session for execution.

The [implementation plan](../todo/work.md#implementation-plan) covers
intake, Work, native execution and ordered delivery.
[Cron](cron.md#durable-handoff-to-super-agent) can commit a targeted alarm
to the log. Production activation still requires wiring the scheduler to
[owner intake](#explicit-owner-intake) and the [session inbox](#superagentsession-inbox). Project issues
retain their own lifecycle and [Task](task.md) remains a session checklist.

The [native Worker](agent.md#native-worker) runs the ordinary Agent loop.
Its [permission contract](../todo/super-agent.md#worker-permissions) combines
the authority at acceptance, extra Work restrictions and live authorization.

## Caller contract

Assembly supplies `Store::work`, an authenticated instance and owner encoded
as one `EventScope`, and a nonzero concurrency limit shared by callers in that
scope. Keep the store inside Super Agent. Use trusted time and current policy
from the runtime. A model cannot set them or classify its own retry safety.

- **Routing** calls `create` with a stable Work ID and a `WorkSpec`. The goal
  references a committed event in the same scope. The spec fixes the required
  summary or private draft, permission ceiling, attempt and retry limits,
  `super_agent_session_id` and completion notification choice. Reusing the same ID and
  spec returns success. A different spec conflicts. Receipt deduplication
  before a Work ID exists belongs to intake.
- **Targeted input** uses `assign` or `answer`. Both return the Work-local
  assignment number. The source must exist in scope. Routing must authorize
  it for this target. Shared sources can feed several items, once each.
  A targeted owner input is restricted to the specified Work. Explicit
  intake uses the same transition rules in its own transaction.
  A repeat returns the original number
  without waking the item. An answer supplies data only. It cannot approve
  a tool or modify the grant.
- **Scheduling** reads `candidates(now, after)` in pages of up to 128 IDs.
  Pass the last ID as the exclusive next key and restart scans periodically.
  Candidates include due queued items and outstanding claims. Check
  `snapshot` for current state. Scans never dispatch, settle or acknowledge.
- **Execution** uses `claim`, `redeliver` and `settle`. The immutable
  `ExecutionRequest` carries the Work and session IDs, attempt, goal reference,
  required deliverable, grant, per-attempt call limit and ordered source
  references. New Worker session IDs use the `super-agent-` prefix. Recovery
  reuses the persisted ID regardless of its prefix. Each new claim spends
  one local attempt and reserves one concurrent slot. Redelivery spends no
  additional attempts. Root, children and tool-side model calls share
  `calls_per_attempt`, including on free models.
- **Stopping** uses `SuperAgentManager::stop(id, owner, now)` and `confirm_exit`.
  The manager checks the authenticated owner against the stored grant before
  changing state or returning a cancellation target. An expired or revoked
  grant still permits its owner to stop the Work.

## Explicit owner intake

One receipt names one durable input. The [acceptance event](../../crates/store/src/work/intake.rs)
has producer `intake`, kind `SuperAgentInputAccepted`, version 1, key
`accept:{client_event_id}` and subject `receipt`. The key uses the lowercase,
hyphenated UUID. The payload keeps the first accepted spelling for exact
Chat lookups. The event ID is `receipt_id`. It has no cause. A targeted
intent names the requested Work and, for an answer, its current question.
Only `WorkInputAssigned` facts establish actual associations.
Each has the receipt as both cause and
`source_event_id`, a Work subject, a Work-local sequence number and the
key `input:{work_id}:{receipt_id}`.

[Explicit requests](gateway.md#super-agent-owner-api) currently choose one
Work. `new` allocates its ID before the first policy lookup. `follow_up`
and `answer` use the authenticated target's ID. Intake stages sanitized
material and rechecks the frozen ceiling with `check_current` and that
same ID immediately before submitting the [SQLite write](storage.md#owner-inputs-and-blob-quota).
The transaction commits the acceptance followed by its assignment facts,
including any Work creation or wake. A stale version rolls back the whole
write and retries with the staged material. No model, Worker or Session
Actor participates. Only a winning commit sends a scheduler hint.

A retry compares the sanitized content digest and the entire typed intent,
including restrictions, target, question and evidence, against the first
committed event. It returns the same receipt even if the question closed
or execution authorization expired. `Intake::receipt` and replay resolve
all assignments in log order. The arrays can be empty during routing and
can grow as more Work is assigned. Automatic routing, clarification and
task decomposition are deferred to step 09.

### Runtime wiring for step 06

In the long-lived Gateway, use the result of `OwnerWork::prepare` under
the workspace lock. Its manager carries the scope for the persistent node
and authenticated owner. Pass `owner.manager.clone()`, `owner.owner`, the
absolute server workspace, `owner.current_grant.clone()`, the intake limits
and execution budgets to [`Intake::from_config`](../../crates/super-agent/src/intake.rs).
`Intake::scope()` exposes the manager scope. Only that scope determines
`super_agent_session_id`. Worker `session_id` values remain private.

Use the shared `CurrentGrant` callback for both admission and execution.
Temporary policy unavailability returns 503. Revocation, expiration or
attempted expansion returns 403. Accepted Work keeps its original grant
and expiry. `DEFAULT_LIMITS` allows 256 open items and 256 pending inputs
per item. A follow-up must also fit the remaining attempts, with up to
64 inputs per attempt. The running attempt has a frozen input range and
already counts against the budget. A matching verification answer can
still resume a full batch because the Worker reads its evidence separately.

The following assembly goes after [session binding](#session-consumer-for-step-07b).
Keep the running scheduler until shutdown. Install `Some(api)` in
`GatewayDeps.super_agent` only with a working consumer and scheduler.
The standalone intake branch leaves this dependency unset.

```rust
let reader = baybo_agent::runtime::intake::owner_material_reader(intake.clone());
let running = owner.start(&graph, &run_handle.cold, Some(reader), &shutdown).await;
if let Some(running) = &running {
    let wake = running.control.clone();
    let stop = running.control.clone();
    let api = SuperAgentApi {
        intake: intake.clone(),
        wake: Arc::new(move || wake.wake()),
        stop: Arc::new(move |owner, id, budget| {
            let control = stop.clone();
            Box::pin(async move { control.stop(owner, id, budget).await })
        }),
    };
    // Install api with the session consumer in the Gateway dependencies.
}
```

`Intake::accept` borrows a one-shot wake callback so the Worker reader
does not retain its own scheduler. A recovery scan can replace a lost hint.
Stop goes through the same `WorkControl` that owns the active execution.

The [material reader](../../crates/agent/src/runtime/worker.rs) resolves a
`Material::Input` only for the Work's goal or the running attempt's frozen
batch. It checks the exact assignment, owner, channel, session and live
authority. `Material::Verification` additionally requires a matching
`VerifyEffects` question, answer, conclusive owner evidence and the
manager's reconstructed proof. Authority is checked before and after
reading bytes. Missing, unsupported and unauthorized materials yield no text.

### Session consumer for step 07B

Call `sessions.get_or_create_super_agent_session(intake.super_agent_session_id(), intake.owner())`
and verify the binding before exposing the address. Subscribe to
`baybo_store::work::intake::SuperAgentInputAccepted` in `intake.scope()`.
The acceptance itself is the sole source of a user message, including
when routing is pending. Use its event ID for transcript idempotency and
the client UUID to reconcile a pending message. Never append per assignment.

The [restricted reader](../../crates/super-agent/src/intake/read.rs)
reloads the typed event and verifies the full reference, payload, key,
owner, destination and material. Reading one's own input needs no Work
or execution grant. A missing or inconsistent source cannot confirm
delivery. Keep the consumer cursor recoverable across write failures.

Pass `baybo_agent::runtime::intake::accepted_input_reader(intake.clone())` to the
[session inbox](#superagentsession-inbox). The [runtime adapter](../../crates/agent/src/runtime/intake.rs)
binds intake at assembly so the Actor receives only the operation that
returns the verified event and its sanitized text.

`NotificationRequested` remains an independent request for a Work result,
question or failure. Verify the current version, authority and destination
at delivery. Confirm a durable transcript append or its existing ordinal
before advancing the checkpoint.

[File-backed intake tests](../../crates/super-agent/tests/intake.rs)
cover reopening before any session append, concurrent keys, quota, zero
and multiple assignments, scope, expiry and evidence checks. The
[native Worker tests](../../crates/agent/tests/worker/owner.rs) trace
receipt, Work, claim, Turn and notification through cold settlement. Run
`cargo test -p baybo-agent --test worker owner:: -- --nocapture` for IDs.
The same suite reopens the database and delivers a committed owner input
through the inbox after execution permission expires.

## Authority at acceptance

Every Work requires `Grant.agent` of type `AgentGrant`. Record the
authenticated owner, native profile, source channel, absolute workspace root
and immutable policy reference in `basis`. The grant also carries the policy
revision, expiry and optional project and private-draft authority. The live
lookup must resolve that same principal and policy reference and invalidate
the revision when ordinary authority changes, including approval waivers,
available adapters and resource ownership. A missing or mismatched binding
fails closed. A wider live ceiling leaves the frozen restrictions in force.
Changing the accepted authority requires fresh owner authorization.

An omitted `AgentGrant.access` means `Inherit`. Choose `ReadOnly` for workspace
reads, `MaterialsOnly` for designated notes or a single granted run summary,
and `Deny` to withhold execution. A missing Agent binding fails to decode.
Model proposals and clarifications cannot upgrade a grant.
See [the adapter rules](agent.md#native-worker).

## Native execution and step 06 handoff

[Worker](../../crates/agent/src/runtime/worker.rs) runs one claim on demand.
The following operations share one scoped manager
and the **same** process-wide Turn lifecycle, including the cancellation registry.

1. Assemble `Worker::from_config(WorkerConfig { ... })` with that manager and
   lifecycle, the session manager, authenticated owner and security gateway.
   `build_agent_loop` constructs a normal cold AgentLoop for the supplied
   session with its profile pins, live billed model pool, registry,
   ToolExecutor, memory and workspace. `build_span_recorder` creates the
   recorder for that session. `current_grant` resolves live authorization by
   Work ID. The owner-scoped `read_material` callback must return text for
   the exact Work and event or granted run. A missing
   object aborts inference. The file-backed tests use a controlled reader.
   Explicit intake supplies owner materials. Project routing must resolve the exact
   authorized run before returning a summary.
2. Pass the unmodified `claim` result to `deliver`. Its `turn_spec()` freezes
   every field, including ordered input references. A forged request cannot
   reserve a fresh ID. Admission reconstructs the batch and verification
   reference from the event log. During execution `check_running` reads only the
   current row and compares the attempt, session, goal, deliverable, grant and
   call limit. Later assignments leave that attempt valid. This check assumes
   the original request already passed admission.
   `Executed` means the terminal write won. `Active` only
   identifies a nonterminal row. Never infer liveness or allocate another
   attempt from that answer. `Terminal` does no work. On error inspect the
   original Turn ID, since a write can outlive its response.
3. For Running work, `running_request(id)` reconstructs identity even after
   grant expiry. Use `Worker::settle(&request, timeout)` to reread the Turn,
   confirm local exit and apply the decision. Missing, active or unconfirmed
   returns `None`. Resolve interrupted Turns through startup recovery before
   retrying. Only a fresh claim can spend another attempt. Before an adapter
   can produce effects, `begin_effect` records the active Turn on the Work.
   A failed or interrupted Turn with this marker requires verification.
   The native Read adapter needs no marker. Unknown adapters are treated
   conservatively. Even an explicit RetrySafe settlement checks the marker.
   If a concurrent adapter marks the Turn after that read, the conditional
   settlement fails and the manager repeats the decision with fresh evidence.
   Reuse the same Worker for delivery, settlement and stop. It keeps the
   optional automatic memory write in process, keyed by Turn ID. Only
   `Applied(Completed)` runs it, subject to live policy and the remaining
   call budget. Superseded drafts, failures and stops discard it. A restart
   can lose that best-effort write. Recovery never replays it.
4. Call `result(id)` only for the winning Done result. It checks the current
   grant, decision, original claim, full spec and product again. No read calls
   the model. SuperAgentSession must independently verify the recipient and delivery version.
5. Call `Worker::stop(id, timeout)` for both initial stop and Stopping recovery.
   It passes the authenticated owner from `WorkerConfig` and
   commits the stop before fencing even an undelivered Turn. `None` means
   no targeted execution. Only `Some(Exited)` confirms exit for a target.
   Retry unconfirmed stops on the original lifecycle. This includes the
   native children and Jobs tracked by that delivery. At startup reconcile
   surviving processes and orphaned Turns before admitting new attempts.

This path assumes one Gateway. If another process already persisted a
cancellation, repeat the matching cancellation on the owning lifecycle to
signal the live scope. Confirm exit there before releasing the slot.

The model returns a single proposal such as
`{"outcome":"Ready","body":"Draft text"}`. A `NeedInput` proposal names
`Material` or `Clarification` in `question` and supplies a specific question
in the owner's language in `body`, for example
`{"outcome":"NeedInput","question":"Material","body":"Which invoice should I reconcile?"}`.
`Wait` refers to the single granted project run. `Blocked` requires the
same question text when it identifies a `missing` input. Unknown
fields, including model-supplied IDs or revisions, invalidate the proposal.

`WorkerOutput::from_proposal` binds the admitted claim and requested
deliverable. `TurnOutput::Structured.value` stores the attempt's `WorkerOutput`.
Its `report` is a strict version 1 `WorkerReport` and its sibling `body` contains
nonblank sanitized text for a proposed answer or question. Other proposals
cannot carry a body. Only a winning Ready result is eligible for the
automatic memory hook. The attempted Work, session,
range, grant revision, result Turn and requested type must agree. A malformed
final proposal leaves a null structured value and settles as InvalidReport.
A denied operation produces a trusted Blocked outcome. A follow-up can
supersede a valid result before settlement. [Administrative traces](query.md#worker-visibility)
show each attempt, including superseded drafts. The scheduler owns access
to the winning result. Business events carry only
references. See the [restart and isolation tests](../../crates/agent/tests/worker.rs).

## Decisions and recovery

| Current state | Operation and durable outcome |
| --- | --- |
| Queued | At or after the due time, the winning claim enters Running. A lost race or full pool returns no request. Stop cancels immediately. |
| Running | Additions leave the claim unchanged. Only the matching attempt can settle. Stop enters Stopping. |
| WaitingUser | Only an answer for the current question queues work. One question per attempt lets its attempt ID serve as the question ID. Stop cancels immediately. |
| WaitingEvent | A scoped `IssueRunSettled` for the exact granted run queues work. Stop cancels immediately. Subscription registration and routing are future work. |
| Stopping | Redelivery is forbidden and ordinary results are suppressed. Only confirmed exit of the matching attempt commits Cancelled and releases capacity. |
| Done, Failed, Cancelled | No automatic reopening. Continuing requires a new ID and authorization. |

The [work row](storage.md#super-agent-work) holds the current commitment in
typed columns. While an attempt is active, `consumed_seq` is its exclusive
lower bound (`after_seq`). It stays fixed until settlement, including during
stopping and recovery. Only the upper bound needs a separate `through_seq`.

Work orders events by assignment. If source 11 arrives before 10, their input
numbers are 1 and 2. Each claim freezes at most 64 inputs in
`(after_seq, through_seq]`. Missing or inconsistent ranges fail closed.
A valid result consumes only the frozen range. If more input exists, the
item queues again without a completion or notification for the stale draft.
A concurrent write forces a reread and reevaluation against the winning row.

**Verification before execution.** `Execution::UncertainEffects` leaves
`consumed_seq` in place and asks `VerifyEffects`. Pending additions cannot
wake this question. Only a new assignment through `answer` for its attempt ID
does so. The first resumed request carries `verification: Some(Verification {
question_id, answer })` even if the answer is beyond `through_seq`. The Worker
freezes this reference in the Turn and authorizes `Material::Verification`
before reading the goal or batch. The trusted reader returns `None` for
missing or inconclusive evidence. This or a blank response ends the Turn
without inference. The versioned `unresolved_verification` marker carries
the question ID outside the model report schema, so reconciliation can
request verification again after restart. An answer supplies evidence only. It
cannot grant a capability or classify an interrupted operation as safe to retry.

The reference points to the same assignment retained in the ordered stream.
Use its sequence to recognize it when it also appears in `inputs`. Only the
contiguous batch advances the watermark. Redelivery, stop reconstruction and
safe retries retain the reference until that batch is consumed. A later
verification question supersedes the previous one. Ordinary questions consume
their range, so their answers need no separate reference.

Use `redeliver` only after checking liveness of the exact
[preallocated Turn](turn.md#delivery-and-ownership). It reconstructs the same
request across restarts. Recheck eligibility before inference and permissions
on each capability call. A changed revision, expired grant or loss of required
access blocks execution. Current policy can never add capabilities to the
original request. The native Worker checks each material and validates the persisted Turn output.

Pass the trusted claim identity separately from the persisted structured
[report](../../crates/super-agent/src/decision.rs). A foreign identity or range
cannot settle the active claim. Version 1 supports four proposals.

| Proposal | Decision |
| --- | --- |
| Ready | Require the active Turn as the result reference and the agreed deliverable. With all input consumed, enter Done and optionally request delivery. |
| NeedInput | Store a typed question and request delivery. |
| Wait | Require the granted project run and enter WaitingEvent. |
| Blocked | Ask for specified missing material or fail with a blocker. |

Malformed reports, unknown versions and invalid results fail the attempt.
A confirmed safe failure preserves pending inputs and backs off from one
second, doubling up to 256 seconds within the retry and attempt limits.
A true retry allocates fresh attempt and Turn IDs. Uncertain effects require
verification. Failure and questions request delivery. SuperAgentSession must recheck
the recipient, current version and access before reading or sending anything.

On restart, settle terminal Turns from their durable results. A duplicate
returns the original decision from the log, even after a later claim. For
Stopping, follow the [stop protocol](../todo/work.md#recovery-and-stopping).
Use `cancel_or_create` and then `wait_until_idle` on the same Turn lifecycle.
Timeout, unknown liveness and lost notifications leave the slot reserved.
Only `TurnIdle::Exited` allows release. Work never removes a session or transcript.

Run `cargo nextest run -p baybo-agent --test worker` for native delivery,
permission changes, private results, cancellation and cold recovery.
Run `cargo nextest run -p baybo-super-agent -p baybo-store -p baybo-storage`
for the pure rules, [file-backed races and recovery](../../crates/super-agent/tests/work.rs)
and shared log contracts.

## SuperAgentSession inbox

[SuperAgentSessionInbox](../../crates/agent/src/actor/super_agent_session.rs)
feeds two kinds of committed events to the same [Actor](agent.md#superagentsession-actor).
An accepted input supplies the user message. A `NotificationRequested` from
Work settlement supplies a question, result or public failure. The Actor
writes each directly to the transcript in log order without opening a Turn.

The Gateway shares the scheduler's domain manager and live grant resolver.
The inbox needs only the owner-checked result operation from its running
`WorkControl`. SessionManager owns creation and binding. Validate the
authenticated intake address before exposing it and subscribe to assistant
ordinals before starting the inbox.

The inbox and [intake](#explicit-owner-intake) share a single
[acceptance event](../../crates/store/src/work/intake.rs). Supply the intake
reader and the running scheduler’s result operation at assembly.

```rust
use std::sync::Arc;
use baybo_agent::actor::super_agent_session::{SuperAgentSessionConfig, SuperAgentSessionInbox};
use baybo_agent::runtime::intake::accepted_input_reader;
use baybo_gateway::push::SuperAgentSessionPush;

let super_agent_session_id = intake.super_agent_session_id().clone();
sessions.get_or_create_super_agent_session(&super_agent_session_id, owner).await?;
let control = running.control.clone();
let inbox = SuperAgentSessionInbox::subscribe(
    &stores.events,
    SuperAgentSessionConfig {
        super_agent_session_id,
        owner: owner.to_owned(),
        sessions,
        manager,
        current_grant,
        read_result: Arc::new(move |owner, id| {
            let control = control.clone();
            Box::pin(async move { control.result(owner, id).await })
        }),
        supervisor,
        spawn,
        channel,
    },
    accepted_input_reader(intake.clone()),
)?;
let replies = SuperAgentSessionPush::subscribe(&inbox, quiet_hours);
task_tracker.track(baybo_gateway::push::spawn(
    dispatcher, turn_lifecycle, ask_stream, Some(replies), push_shutdown,
));
inbox.run(&wake, poll_interval, shutdown).await;
```

- **Intake (07A)** uses the same opaque `SessionId` for the inbox
  and `WorkSpec.super_agent_session_id`. Settlement records this destination
  in `NotificationRequested.super_agent_session_id`. Validate the binding
  before exposing the address. The inbox decodes only
  `SuperAgentInputAccepted` for echoes. Intake validates the stored receipt and reads
  its owner-scoped material through `read_accepted_input`. The Actor checks
  `receipt_id == reference.id`, the owner, destination and client key.
  An accepted input can precede any Work assignment. Recording it requires
  no execution grant. A failed read leaves the event pending. One acceptance
  yields one row regardless of how many assignments follow.
- **Scheduler (06)** starts the consumer as its own cancellable task, with
  a dedicated `Notify` after intake and settlement commits and a positive
  periodic scan interval. It scans immediately on startup. A full page
  continues without waiting. Stop the task on pause or shutdown, then
  drain the Actors. Restart on the same scope to resume. Share the
  `CurrentGrant` resolver. `GrantError::Unavailable` leaves the event pending.
  A frozen grant can expire even while live policy is unavailable.
  Keep the quiet-hours watch sender alive for the push task.
- **Client (08)** uses the [read-only SuperAgentSession sync contract](../sync-protocol.md#read-only-superagentsession).
  Keep Work status and receipt state in their own queries.
- **Routing (09)** will reuse the main session's ordinary AgentLoop after
  the Actor has appended the input. Track decisions independently by receipt ID.
  A user row confirms the append only. A restart between append and decision
  must resume routing without appending again. Work notices never start a route.

The subscription uses the manager's scope, consumer `super-agent-session`
and version 1. It walks `pending(limit)` in log order. Unrelated producers
and kinds can advance the checkpoint. An unknown version, mismatched subject,
invalid payload, conflicting destination or failed read blocks this consumer
at that row. Each acknowledgement compares the previous checkpoint with
the actual next position, including across scope gaps. A lost comparison
discards the remaining page and reads again. Replay is read-only.

[SuperAgentManager::super_agent_session_notice](../../crates/super-agent/src/super_agent_session.rs)
checks the original notification, Work version, destination, owner, channel
and live authority. Only a winning Done result with notifications enabled
reaches `WorkControl::result(owner, work_id)`. For WaitingUser,
[`SuperAgentManager::question_body`](../../crates/super-agent/src/worker.rs)
checks the current question ID, resolves its original claim and verifies the
settled Turn against the frozen input range and the WaitingUser decision.
It returns only the validated question body. VerifyEffects uses a trusted
request to check external changes, even when the interrupted Turn produced
no answer. The model cannot request this classification. Failed yields a
public reason from the failure enum.

The Actor supplies its AgentLoop security gateway and the scheduler's
result reader to `SessionNotification::resolve`. The domain checks eligibility
before access and after sanitization. Both `SuperAgentError::Denied` and a
typed grant denial during the read cause durable suppression. A temporary
policy or material failure leaves the request pending. SQLite checks the
binding and Work version inside the append. Stopped, superseded and unauthorized
requests get a [durable suppression fact](storage.md#superagentsession-delivery-evidence).
A restored grant cannot revive one. Worker drafts, tools and Trace content
are excluded.

Worker reports use `proposed_state` for validation, settlement and reading
a winning body. Both `NeedInput` and `Blocked` with a missing item require
a question body. Only the executor can request `VerifyEffects`. A settled
body must reproduce the current Work state and match the recorded decision.

The Actor replies after a new row, the original ordinal or confirmed
suppression. Retrying a committed source skips material reads, broadcasts
and push. The [file-backed tests](../../crates/agent/tests/worker/super_agent_session.rs)
use real native Worker settlement and a test publisher for Intake.
They cover local restart and faults. The two-slot intake, cancellation,
recovery and Gateway restart demonstration needs both upstream components.
