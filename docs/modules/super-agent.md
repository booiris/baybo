# Super Agent

[`SuperAgentManager`](../../crates/super-agent/src/lib.rs) in `baybo-super-agent`
tracks commitments across Turns. The [SQLite adapter](storage.md#super-agent-work) persists each
transition. This is step 03 of the [implementation plan](../todo/work.md#implementation-plan).
Only tests drive it today. No Gateway service, Worker, Home writer, subscription,
Cron target or public API starts here. Project issues retain their own lifecycle
and [Task](task.md) remains a session checklist.

## Caller contract

Assembly supplies `Store::work`, an authenticated instance and owner encoded
as one `EventScope`, and a nonzero concurrency limit shared by callers in that
scope. Keep the store inside Super Agent. Use trusted time and current policy
from the runtime. A model cannot set them or classify its own retry safety.

- **Routing** calls `create` with a stable Work ID and a `WorkSpec`. The goal
  references a committed event in the same scope. The spec fixes the required
  summary or private draft, permission ceiling, attempt and retry limits,
  Home session and completion notification choice. Reusing the same ID and
  spec returns success. A different spec conflicts. Receipt deduplication
  before a Work ID exists belongs to intake.
- **Targeted input** uses `assign` or `answer`. Both return the Work-local
  assignment number. The source must exist in scope. Routing must authorize
  it for this target. A source can feed several items, once each. A repeat
  returns the original number without waking the item. An answer supplies
  data only. It cannot approve a tool or modify the grant.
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
  additional attempts. Step 05 must enforce the
  call limit and use CostManager to account for actual spend.
- **Stopping** uses `stop` and `confirm_exit`. The returned request from
  `stop` is for reconstructing the original cancellation target only.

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
question_id, answer })` even if the answer is beyond `through_seq`. Step 05
must include this reference in the immutable Turn input, authorize and resolve
it before any potentially repeated action, and stop for verification if the
evidence is missing or inconclusive. An answer supplies evidence only. It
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
original request. Authorized material reads and validating actual Turn output
belong to step 05.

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
verification. Failure and questions request delivery. Home must recheck
the recipient, current version and access before reading or sending anything.

On restart, settle terminal Turns from their durable results. A duplicate
returns the original decision from the log, even after a later claim. For
Stopping, follow the [stop protocol](../todo/work.md#recovery-and-stopping).
Use `cancel_or_create` and then `wait_until_idle` on the same Turn lifecycle.
Timeout, unknown liveness and lost notifications leave the slot reserved.
Only `TurnIdle::Exited` allows release. Work never removes a session or transcript.

Run `cargo nextest run -p baybo-super-agent -p baybo-store -p baybo-storage`
for the pure rules, [file-backed races and recovery](../../crates/super-agent/tests/work.rs)
and shared log contracts.
