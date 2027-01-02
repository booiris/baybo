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
to the log. The resident Gateway starts [owner intake](#explicit-owner-intake),
the [scheduler](#gateway-scheduling) and the [session inbox](#superagentsession-inbox)
together under its workspace lock. Project issues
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

The [Gateway assembly](../../crates/baybo/src/runtime/work.rs) calls
`OwnerWork::prepare` once under the workspace lock. The manager carries
the persistent node and owner scope. `Intake::from_config` receives the same
manager, owner, absolute workspace and live grant resolver as the Worker.
Only this scope determines `super_agent_session_id`. Worker sessions stay private.

An explicit Work has eight attempts, including follow-ups and answers.
At most two automatic retries are allowed for confirmed safe failures.
The call ceiling per attempt is the ordinary Agent's `max_iterations` at
acceptance. Cost, policy and execution checks still apply to each call.

Use the shared `CurrentGrant` callback for both admission and execution.
Temporary policy unavailability returns 503. Revocation, expiration or
attempted expansion returns 403. Accepted Work keeps its original grant
and expiry. `DEFAULT_LIMITS` allows 256 open items and 256 pending inputs
per item. A follow-up must also fit the remaining attempts, with up to
64 inputs per attempt. The running attempt has a frozen input range and
already counts against the budget. A matching verification answer can
still resume a full batch because the Worker reads its evidence separately.

`BoundOwnerWork::bind` supplies `owner_material_reader(intake.clone())` to
the scheduler. `WorkScheduler::bind` creates the private Worker and returns a
control handle before any claim. `BoundScheduler::subscribe_session` checks
the owner and scope, subscribes to the event log and validates the session
through SessionManager. The Gateway registers [reply pushes](gateway.md#read-only-superagentsession)
before starting the inbox and dispatcher. Only then does it install
`SuperAgentApi` in `GatewayDeps.super_agent`. A binding failure keeps these
endpoints unavailable and leaves unrelated Gateway services running.

`Intake::accept` borrows the API's one-shot wake callback. A newly committed
receipt wakes the dispatcher through `WorkControl::wake`. The manager also
signals the session consumer independently. Replays reuse the original
receipt. The API delegates cancellation to the same Worker's bounded
`WorkControl::stop`. No callback is retained by the intake reader.

The [material reader](../../crates/agent/src/runtime/worker.rs) resolves a
`Material::Input` only for the Work's goal or the running attempt's frozen
batch. It checks the exact assignment, owner, channel, session and live
authority. `Material::Verification` additionally requires a matching
`VerifyEffects` question, answer, conclusive owner evidence and the
manager's reconstructed proof. Authority is checked before and after
reading bytes. Missing or unsupported materials yield no text. The reader
propagates grant errors separately. A temporary pause retries the same read.
A denial latches its cause on the attempt before any further policy lookup.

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

The [Worker](../../crates/agent/src/runtime/worker.rs) is private to the Agent
runtime. The scheduler and every clone of `WorkControl` use that single Worker,
one scoped manager and the Gateway's Turn lifecycle and cancellation registry.
The [intake and session contract](#intake-and-session-integration) describes the
public operations. Internally the scheduler follows these steps.

1. `BoundOwnerWork::bind` constructs `WorkScheduler::new(WorkerConfig { ... })`
   with that manager and lifecycle, session manager, owner and security gateway.
   `build_agent_loop` constructs a normal cold AgentLoop for the supplied
   session with its profile pins, live billed model pool, registry,
   ToolExecutor, memory and workspace. `build_span_recorder` creates the
   recorder for that session. `current_grant` resolves live authorization by
   Work ID. The Gateway injects its reader into `read_material`. The owner-scoped
   callback must return text for the exact Work and event or granted run.
   A missing object aborts inference. With no reader, `deliver` fails before
   reserving a Turn. The file-backed tests use a controlled reader.
   Explicit intake supplies owner materials. Project routing must resolve the exact
   authorized run before returning a summary.
2. The scheduler passes the original claim to `deliver`. Its `turn_spec()` freezes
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
   grant expiry. The Worker rereads the Turn, confirms local exit and applies
   the decision. A missing or active Turn, unconfirmed exit or temporarily
   unavailable policy returns `None`. Recover interrupted Turns before
   retrying. Only a fresh claim can spend another attempt. Before an adapter
   can produce effects, `begin_effect` records the active Turn on the Work.
   A failed or interrupted Turn with this marker requires verification.
   The native Read adapter needs no marker. Unknown adapters are treated
   conservatively. Even an explicit RetrySafe settlement checks the marker.
   If a concurrent adapter marks the Turn after that read, the conditional
   settlement fails and the manager repeats the decision with fresh evidence.
   The Worker keeps the optional automatic memory write in process, keyed
   by Turn ID. Only
   `Applied(Completed)` runs it, subject to live policy and the remaining
   call budget. Superseded drafts, failures and stops discard it. A restart
   can lose that best-effort write. Recovery never replays it.
4. `WorkControl::result(owner, id)` checks authorization before loading the
   winning Done Turn and again after reconstructing the decision, original
   claim and full spec. No read calls the model. The inbox must independently
   verify the recipient and delivery version.
5. Initial stop and Stopping recovery use the same Worker. It passes the
   authenticated owner from `WorkerConfig` and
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
show each attempt, including superseded drafts. The inbox must obtain the
winning result through `WorkControl::result`. Business events carry only
references. See the [restart and isolation tests](../../crates/agent/tests/worker.rs).

## Gateway scheduling

[OwnerWork](../../crates/baybo/src/runtime/work.rs) is prepared only in the
[locked Gateway](bootstrap.md#owner-work). `OwnerWork::prepare` supplies the
trusted `owner`, `scope`, `manager` and synchronous `current_grant` lookup.
The instance is the existing
persistent node UUID. The scope is `super-agent/<uuid>/<OWNER_USER_ID>`.
This path accepts the local authenticated owner on the subscribed owner
channel with the built-in native profile and its unpinned model selection.
The profile store protects those properties. Preparation rereads them on
restart. Supporting editable profiles would require live invalidation too.

The server binds the policy basis to the scope, profile, Work ID and policy
format version. It uses the absolute workspace root. The ordinary permission
mode, sandbox backend, memory and leak-detection settings, subagent depth
and fan-out limits, skill risk checks, applied model
and search bindings and [tool policy](tools.md#unified-abstraction-across-execution-surfaces)
determine a nonzero revision. Each lookup reads live handles in memory.
Only a successful reload commit
changes the live binding digest. A pending restart edit cannot change it.
The acceptance ceiling permits a private draft, inherits ordinary permissions
and grants no Project run. A 24-hour grant bounds the current execution.
Live checks never extend a frozen expiry. Waiting items keep their question
or event target. A future Watch must persist its commitment and deadline
independently. Restricted operations pause until the owner renews access or
an explicit longer-lived read grant covers them. A model cannot renew a grant.

### Authorization lifecycle

`CurrentGrant` maps a Work ID to `GrantResult<Grant>`. For an existing item,
`check_current` also compares the frozen grant and checks its expiry even
when live policy is unavailable.

| Authorization | Scheduler and Worker behavior |
| --- | --- |
| `Ok` | Enforce the original restrictions on the live ceiling. |
| `GrantError::Unavailable` | Defer admission, redelivery and terminal settlement. A live attempt waits at capability boundaries and before model calls without spending a call or starting a new Turn. Stop remains available. Recheck on readiness, wake or a subsequent scan. |
| `GrantError::Denied(GrantDenial::Revoked)` | An invalid binding, changed revision or loss of required authority prevents further execution, including after a policy expansion changes the revision. |
| `GrantError::Denied(GrantDenial::Expired)` | The frozen or live deadline has passed. The original authorization cannot be revived by resolving a new ceiling. |

Incomplete [MCP policy](tools.md#unified-abstraction-across-execution-surfaces)
and an in-progress binding commit are temporary. A validated but disconnected
MCP source leaves intake and delivery available. Only an inherited call
that addresses it waits, retaining its current claim and call budget while
the Worker checks cancellation, revocation and expiry. On explicit denial, a due
queued item fails without spending an attempt. A live Worker cancels its
execution with the [typed Turn reason](turn.md#cancellation-and-exit-confirmation).
If a claim never reached Turn insertion, the scheduler fences its original
ID with `cancel_or_create`. This retains the denial across a crash between
the terminal Turn write and Work settlement, even if policy is later restored
or the frozen deadline passes before restart. Settlement checks live authority
after reading the row. On a write conflict it reloads the evidence and
preserves any denial already observed for this attempt.
Running reservations release only after the original Turn and descendants
have exited. Unknown liveness still requires reconciliation. A committed
owner stop has priority over settlement.

The resulting `Failed(Permission)` row leaves the scan. Its safe
`WorkSnapshot.denial` holds the [durable reason](storage.md#super-agent-work)
and the attempt ID requiring effect verification, if any. A recorded denial
keeps receipt, list and item views unauthorized after a policy restoration.
The inbox suppresses outstanding notices for that version. A completed item
keeps its decision when read authority changes. Its private text remains
subject to the live check.

[WorkScheduler](../../crates/agent/src/runtime/scheduler.rs) owns one Worker per
scope. It subscribes to Turn edges before its first pass, scans outstanding
attempts before new claims and starts each scan at the beginning. It fixes
the due time for that pass, visits every page, reloads each snapshot and
isolates item errors. A wake after commit, a terminal Work Turn, broadcast
lag or local progress can advance the next pass. A five-second interval
covers missed edges. Scanning an empty queue calls no model.

| Evidence | Action |
| --- | --- |
| Due and queued | Resolve the current grant and deliver only a successful atomic claim. |
| Running with a local owner | Keep the slot until the reservation drains, including owned tasks and managed processes. |
| Open Turn without a local owner | Match the original insert winner, Turn spec, logged claim and drained child trees. Recover that Turn and its trace through `TurnRecovery`, then settle normally. If evidence is incomplete, retain the slot and report the Work ID in `pending_exits`. |
| Running without a Turn | Verify absence of pending delivery, local tracking and child rows. Match the stored claim to the original event. Retain the slot on mismatch. A matching effect marker requires fencing and effect verification. Otherwise reauthorize and redeliver the original IDs, defer or fence a denial. |
| Terminal Turn | Reconstruct with `running_request`, even after expiry. Settle through the same Worker once the execution tree drains. Never replay inference or an automatic memory write from a previous process. |
| Stopping | Repeat the same stop and exit check. Missing evidence, timeouts and unreadable descendants keep the reservation. |

The Gateway allows up to 42 active Work items per owner. SQLite enforces
this limit on each claim, counting Running and Stopping together. Queued
and waiting items take no slots. When one slot opens, the scheduler can
admit another eligible item without a new submission. Separate
bounded tasks handle delivery, settlement and stop retries. A blocked model
cannot block scanning or an owner stop. Process-local tracking prevents a
second delivery for the same Work. A failed delivery still checks the exact
Turn because the write may have committed. Recovery uses the domain's
existing effect marker, verification question and retry limits. Diagnostics
include overdue Work ID and age, scan duration, unconfirmed exit and
settlement failures. They omit materials and result bodies.

The winning completion hands its optional memory hook to a separate queue.
The owner limit bounds both running writes and queued writes independently.
Each write runs under the original authorization and remaining call budget
for at most 15 minutes. A full queue drops the best-effort write with a
warning. The scheduler drains pending writes within its shutdown deadline.

### Intake and session integration

- **07A** uses the [owner intake adapter](#runtime-wiring-for-step-06) and
  the same trusted owner, manager and grant resolver. With no material
  reader the scheduler can settle, stop and read authorized results. Claims
  and redelivery require a reader and a ready policy. Call `wake()` after
  commit. Use `control.snapshot(owner, id).await` for safe status and
  `control.stop(owner, id, budget).await` for a bounded stop and a fresh
  `WorkSnapshot`. Both verify the original owner even after revocation.
  Stopping is still pending. If the read times out, query again.
- **07B** uses the [SuperAgentSession inbox](#superagentsession-inbox).
  `control.authorization(owner, id).await` checks access without reading
  content. Supply `control.result(owner, id).await` for winning results.
  The inbox verifies the recipient, version and authority independently.
  Scheduler scans never acknowledge events.
- `control.set_dispatch_enabled(false)` pauses new claims and redelivery.
  The [owner API](gateway.md#super-agent-owner-api) exposes the live switch
  and pending exit checks. Query, stop and settlement continue. Gateway shutdown cancels admission
  and drains tasks to a deadline. Unfinished work retains its user intent.

Both `authorization` and `result` return typed `SuperAgentError` errors.

| 07B outcome | Consumer action |
| --- | --- |
| Success | Advance the independent checkpoint after durable delivery or confirmation of the original message. |
| `Grant(GrantError::Unavailable)` | Retain the notification and cursor. Retry when policy recovers. |
| `Grant(GrantError::Denied(reason))` | Withhold protected content. Record the reason against this delivery version before acknowledging suppression. Preserve any longer-lived intent. |
| `Denied` | The caller is outside the authenticated owner binding. Refuse access. |
| Other read or validation error | Keep the cursor until the read succeeds or a durable suppression decision is established. |

The [file-backed scheduler tests](../../crates/agent/tests/worker/scheduler.rs)
use controlled event references and materials. They cover recovery without
intake, automatic dispatch with a reader, concurrent progress,
queued cancellation, follow-ups, late stops, isolated failure across pages,
lost delivery responses, missing Turn redelivery, missed broadcasts,
unavailable policy, expiry, revocation, restart after a denial and authority
changes during result reads. The [native tool cases](../../crates/agent/tests/worker.rs) also
reopen the file after a native Read failure, a failed write attempt and a
process interruption after an actual append. The [owner tests](../../crates/agent/tests/worker/owner.rs)
cover committed receipts and the scoped material reader.

## Decisions and recovery

| Current state | Operation and durable outcome |
| --- | --- |
| Queued | At or after the due time, the winning claim enters Running. A lost race or full pool returns no request. Stop cancels immediately. |
| Running | Additions leave the claim unchanged. Only the matching attempt can settle. Stop enters Stopping. |
| WaitingUser | With attempts remaining, only an answer for the current question queues work. Its attempt ID serves as the question ID. Stop cancels immediately. |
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
`consumed_seq` in place and asks `VerifyEffects`. A failed or malformed
attempt with an effect marker also requires verification. This question
survives the last attempt. At zero remaining, `answer` returns
`BudgetExhausted` without consuming the answer, clearing the question or
requeuing. If execution authority also ended, `denial.verify_effects`
preserves the attempt to investigate. No automatic retry is permitted.

With attempts left, only a fresh `answer` for the question can wake this
item. The first resumed request carries `verification: Some(Verification {
question_id, answer })` even if the answer is beyond `through_seq`. The Worker
freezes this reference in the Turn and authorizes `Material::Verification`
before reading the goal or batch. The trusted reader returns `None` for
missing or inconclusive evidence. This or a blank response ends the Turn
without inference. The versioned `unresolved_verification` marker carries
the question ID outside the model report schema, so reconciliation can
request verification again after restart. An answer supplies evidence only. It
cannot grant a capability or classify an interrupted operation as safe to retry.

An authenticated `ConfirmedApplied` answer narrows `Inherit` to `ReadOnly`
in the same commit as the wake. The resumed Worker can check the destination
with native Read and summarize it. Attempts, follow-ups and restarts retain
the narrower grant. Further writes require a new Work. `ConfirmedNotApplied`
retains the existing ceiling. Neither answer expands `MaterialsOnly`.
Stopping with an unresolved marker keeps `needs_effect_verification` visible
even if the original execution permission has expired.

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
Use `cancel_or_create` and then `wait_until_tree_idle` on the same Turn lifecycle.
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

The [runtime binding](#runtime-wiring-for-step-06) supplies
`accepted_input_reader`, the scheduler's manager and live policy,
`WorkControl::result` and the router's Actor spawner and supervisor.
The Gateway subscribes to new assistant ordinals before the initial
scan so a result recovered at boot can trigger a push.

Each manager clone shares the session consumer's dedicated `Notify`.
A successful input commit, a settlement that requests delivery or a
queued denial signals it. A policy readiness transition also wakes a
paused inbox. Its independent five-second scan recovers a lost hint.
`RunningScheduler` owns both tasks. They share a shutdown token and
drain before the Gateway stops Actors.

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
- **Scheduler (06)** starts the consumer as an independent cancellable task.
  It reads immediately at boot and after each full page. Reopening the same
  scope resumes from the last committed checkpoint. `GrantError::Unavailable`
  leaves a live notification pending. A frozen grant can expire even while
  live policy is unavailable.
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
cover replay and failure at the Actor boundary. The
[two-slot test](../../crates/agent/tests/worker/scheduler.rs) connects real
intake, execution, cancellation and session delivery. Run
`cargo nextest run -p baybo --test owner_work` for the
[CLI test](../../crates/baybo/tests/owner_work.rs). It boots the Gateway
three times on one temporary database with a local model. It interrupts
settlement after Turn completion and acknowledgement after append,
then checks that receipt, response ordinal and model call count stay stable.
