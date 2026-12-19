# Shared business Event Log

**Status.** The [SQLite log and scoped readers](../modules/storage.md#business-event-log)
are implemented. Domain adoption remains planned. This
proposal applies the [persistence decision rule](../architecture.md#business-events-and-current-state)
to a single workspace's SQLite database. [Personal Agent](personal-agent.md)
is the first planned consumer. The [Work proposal](work.md#execution-protocol) describes
how that consumer claims input and reconciles a worker Turn. All event names
and schema names below are proposals.

## One run, two readers

Suppose a board run fails while the user is offline. Personal Agent is watching
that run. A weekly report also counts failed runs. The board settles the run
once. Each reader can process the same fact at its own pace.

| Log position | Fact | What becomes durable in the same commit |
| --- | --- | --- |
| 41 | `IssueRunSettled` for run R, outcome failed | Project settles R once, even if two callers race. |
| 42 | `WorkInputAssigned` for work W, caused by 41 | Personal records the input once and makes W runnable. |
| 43 | `AttemptClaimed` for W, attempt A | W reserves a Turn ID and records its active attempt and input range. |
| 44 | `AttemptEnded` for A | W releases the claim and records the reference to the completed Turn. |
| 45 | `WorkCompleted` for W | W records the final result reference. |
| 46 | `NotificationRequested` for W | Personal records the decision to tell the owner. A silent completion omits this event. |

Events 44–46 share a transaction. The report counts 41 even if Personal is
paused. If the gateway crashes after the owner's Home conversation saves the
result but before the notification reader acknowledges 46, that reader retries
the same request. The [session actor](../modules/session.md) finds the original
row by `source_event_id`. The worker stays finished. Reading 41–46 to rebuild
a report has no effect on either consumer's position.

## What goes into the log

Publish a fact when another operation needs to find it after a restart, another
domain needs the transition, or a useful history would otherwise be lost.
Each event states exactly what committed. `CronExecutionRecorded` means a
schedule slot was recorded. It says nothing about a worker having started.
`NotificationRequested` records a durable decision to deliver. Evidence of
delivery comes from the destination.

Keep token deltas, transient progress and tool internals in their existing
[streaming](../turn-progress-events.md) and [trace](../modules/trace.md)
paths. The [chat sync cursor](../sync-protocol.md), business event position,
and a worker's input sequence measure different orders.

| Proposed record | Contract |
| --- | --- |
| `event_log` | Append-only, with a monotonically increasing `seq` for committed order, stable `event_id`, event kind and schema version, source instance and deduplication key, subject type and ID, occurrence time, optional cause ID and typed payload. |
| Consumer progress | One durable checkpoint per consumer, scope and subscription version. A new independent reader gets its own position. A domain that already commits equivalent progress may use that record. |

Index the log by position and by subject plus position. Enforce uniqueness of
the producer's scoped key for each logical fact. The same key and input return
the original event. Conflicting data under that key fails. One request can
produce several events, each with its own stable key. Wall clocks can disagree
and positions can have gaps.

Store the minimum facts a projection needs, such as the outcome at settlement.
Use scoped references for transcripts, results and attachments. Keep credentials,
blob read tokens, raw prompts and tool output out of the log. Check access on
read and again at the operation that acts. An event cannot grant authority.
If a projection depends on a mutable or expiring reference, specify which
historical fields must survive independently.

## Write and consumption contracts

1. **Commit the transition once.** The owning domain validates the operation
   and defines its event. Extend the relevant store operation so the
   [SQLite adapter](../modules/storage.md#transaction-boundaries) writes both
   within one transaction. A lost conditional update emits nothing. If the
   append fails, roll back the transition. Give callers a domain operation
   and consumers a scoped reader. Keep raw store handles inside their owners.
2. **Wake after commit.** A broadcast can reduce latency. On boot, lag or a
   missed wake, read bounded pages after the durable position in ascending
   order. Idle recovery must work without a live subscriber at write time.
3. **Acknowledge a contiguous prefix.** Advance from the expected checkpoint
   only after every record through that position has been handled or deliberately
   filtered. Commit local effects with progress where possible. Otherwise
   make effects idempotent before acknowledging. A stale reader cannot move
   another reader's checkpoint. A failed or undecodable required event stops
   that consumer and exposes the position for repair. Other consumers proceed.
4. **Keep slow work off the reader.** A handler may acknowledge after it
   durably schedules work. A mailbox send alone is insufficient. For parallel
   execution, delayed delivery or independent retries, persist the pending
   obligations before advancing past them. A single cursor cannot encode holes.
5. **Separate replay from recovery.** Historical reads and projection rebuilds
   run without production acknowledgements, model calls, tool execution or
   notification sends. Live recovery resumes at the last acknowledged position
   with at-least-once delivery. Deduplicate by stable effect and destination.
   If a remote send has an unknown outcome and the receiver lacks idempotency,
   reconcile it before retrying.

## Adoption and verification

Start at the existing [Project settlement](../../crates/storage/src/sqlite/project.rs)
and [Cron execution](../../crates/storage/src/sqlite/cron.rs) writes. Project
still owns its timeline and invalidations. Cron still owns ordinary dispatch
and the one-shot delivery ledger. Only explicitly targeted schedules and
authorized subscriptions qualify for automatic follow-up in the first version.
Keep a single executor for each scheduled action.

Record the first covered position for each producer. A new live subscription
starts at its activation boundary and checks current state for races. Historical
reports must disclose partial coverage or query the earlier authoritative
records. Keep the existing recovery path until the replacement covers all
outstanding work. Session rows and conversation history are always preserved.

Verify rollback on append failure, racing producers, duplicate input, consumer
restart on both sides of acknowledgement, slow and fast readers, schema
compatibility, and replay with side effects disabled. For any new projection,
compare a clean rebuild against incremental processing of the same bounded range.
