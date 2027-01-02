# Super Agent design proposal

**Status.** [Super Agent work](../modules/super-agent.md) implements state and
storage with a test executor. The service and user interfaces below remain
proposals.

**Run Super Agent as a persistent dispatch service in the Gateway.**
The user interacts with one assistant. It remembers commitments, acts on agreed
conditions without prompting and keeps accepting requests while other work
runs. Intake, scheduling and recovery stay available. Idle periods cost no
model calls and execution Actors can still be reaped.

**A Worker reuses the full native Agent loop.** Each Work can
[narrow the Agent’s permissions](#worker-permissions) for its own task.
A coding task can edit and run tests while a watch reads one run summary.

Super Agent is the first planned consumer of Baybo’s [business Event Log](event-log.md).
Following the [storage principles](../architecture.md#business-events-and-current-state),
the scheduler reads current work and subscriptions directly, history comes
from events and a separate consumer delivers notifications. See the
[Work design](work.md) for states, execution and recovery and the
[implementation plan](work.md#implementation-plan) for dependencies and PR acceptance criteria.

- [Continuous intake](#continuous-intake) uses an independent durable entry
  point that no execution can monopolize.
- [Proactive follow-up](#proactive-follow-up) uses revocable rules and
  subscriptions. Known targets bypass model routing.
- [Restart recovery](#startup-failures-and-shutdown) relies on work records,
  execution evidence and pending deliveries. Past conversation supplies context.

## What the user sees

An owner opens Super Agent on the web, makes a request and closes the browser.
The owner has confirmed the `Asia/Shanghai` time zone.

| Time | Event | Assistant behavior |
| --- | --- | --- |
| 09:00 | “Watch this run of Mobile #42. If it fails, find out why. No need to tell me if it succeeds. Remind me at 18:00 if it’s still running.” | Show “Received,” resolve the board and exact `run_id` and create item A. Confirm “Watching this run” only when both the subscription and deadline reminder are active. |
| 09:01 | “Also turn the three notes I attached into a draft weekly report.” | Create independent item B. A waits for an event without occupying a Worker slot. |
| 09:02 | The owner replies to B with “Remove client names,” then asks “What are you working on?” | Send the addition only to B. Read A’s wake condition and B’s progress directly from work records. |
| 09:10 | The watched run of Mobile #42 fails while the owner is offline. | A reads the authorized summary and produces an analysis with evidence links. A has no permission to retry the project run. B continues. |
| 09:12 | The owner returns. | Show one conclusion for A and one draft for B. Either can be expanded to inspect evidence or ask a follow-up. |
| 18:00 | The original deadline arrives. | Suppress the reminder because the run ended. If it were still running, remind once and keep watching. Success would close the watch silently. |

Ordinary Chat remains available for a conversation in one context. Super Agent
always accepts the next message. It offers **New work**, **Reference work**
and **Stop** alongside natural language. Above the chronological conversation,
show only **Needs my decision**, **In progress** and **Waiting for a condition**.
Each result includes a title, source and reply reference. The owner never needs
to choose an executor or switch execution sessions.

For example, A might report, “Run 3 of Mobile #42 failed. The log shows that
the test process timed out. It doesn’t identify which test hung. I cancelled
the 18:00 reminder.” Offer **View run** and **Continue investigating**. When
the owner continues, explain which materials are missing and proceed within
the approved scope.

## Design rationale and scope

The [DSH design article](https://x.com/DeepSeekHarness/status/2116857257245987236)
([bilingual edition](https://moonquake2004.github.io/deepseek-v41-flash-zh/Super-agent-%E8%AE%BE%E8%AE%A1%E6%8E%A2%E7%B4%A2-%E4%B8%AD%E8%8B%B1%E5%AF%B9%E7%85%A7.html))
describes a Router that maintains continuity while Workers run in parallel.
Subscribed topics can go directly to Workers. The
[public prototype](https://github.com/deepseek-ai/dsh-superagent-prototype)
targets a single repository. Its
[domain model](https://github.com/deepseek-ai/dsh-superagent-prototype/blob/main/docs/001-domain.md)
and [execution design](https://github.com/deepseek-ai/dsh-superagent-prototype/blob/main/docs/003-execution.md)
distinguish triggers, authority, work and dispatch. Baybo adapts these roles
in four ways.

| Question | Baybo choice | Rationale |
| --- | --- | --- |
| Who maintains continuity? | Start with one owner per workspace and one stable primary session, SuperAgentSession. | [Identity](user-identity.md) cannot equate matching names across platforms. Ordinary Chat stays separate. |
| Who dispatches? | A new Super Agent domain service makes business decisions. The existing [`Router`](../../crates/agent/src/actor/router/mod.rs) transports runtime messages. | Decisions can require inference and must leave the global message loop free. This document calls the decision layer the Dispatcher. |
| Who handles long operations? | Each independently resumable or cancellable work item gets its own Worker session. | [Ordinary sessions](../modules/agent.md) serialize work and can fold interjections into a running Turn. [`spawn_subagent`](../modules/subagent.md) initially waits, and in-process background jobs have [restart limits](../background-notifications.md). |
| What counts as proactive? | Filter, follow up and prepare drafts within subscriptions and grants. Interrupt the owner only when necessary. | Start with project run changes and time. Email, calendars and GitHub are possible later sources. |

The first release uses one Gateway, SQLite and local native Baybo execution.
Closing the browser leaves it running. While the Gateway host sleeps it cannot
handle live signals. Reconcile on wake. Defer cross-host scheduling, remote
executors, multitenancy, arbitrary group monitoring and new delivery channels.
Existing outbound tools follow normal Agent policy and Work restrictions.

## Runtime structure

```mermaid
flowchart TB
    U["Owner request"] --> T["Authenticated intake"]
    T -->|Accepted input and receipt| I["Business Event Log"]
    C["Cron deadline"] --> I
    P["Project run change"] --> I
    I -->|External events| G{"Match subscriptions"}
    G -->|Known target| M["SuperAgentManager"]
    T -->|Explicit action| M
    I -->|Accepted inputs and Work notices in order| H["SuperAgentSession Actor"]
    H -->|After appending ambiguous owner input| D["Brief Dispatcher decision"]
    D -->|Structured proposal| M
    M -->|Start or continue| Q["Ordered inputs per item"]
    Q --> A["Worker A"]
    Q --> B["Worker B"]
    A -->|Structured report| M
    B -->|Structured report| M
    M -->|Record decisions and notification requests| I
    H --> R["Owner receives a conclusion, question or draft"]
```

- **Intake** authenticates, sanitizes and deduplicates. Return a receipt once
  SQLite commits, then wake the scheduler. Network, model, approval and Worker
  waits happen after commit. A scan picks up missed signals when the in-memory
  channel fills. The Actor appends accepted inputs and authorized notifications
  directly. Only owner inputs can require a routing decision.
- **Dispatcher** reads bounded SuperAgentSession context and current work summaries for a
  time-limited structured decision. It can answer short questions, clarify,
  start or continue work and propose subscriptions. It has no shell, general
  file access, MCP or tools to wait for Workers. Workers handle investigation,
  long-form writing and tool execution.
- **`SuperAgentManager`** owns dispatch rules. It checks decisions, permissions,
  versions and budgets and atomically records work changes and pending actions.
  Executors claim one approved attempt at a time. They cannot grant permissions,
  subscribe to new sources or add recipients.
- **SuperAgentSession** keeps user-visible history and delivers results. Workers return
  structured reports. Raw tool output, call records and retry details stay in
  execution sessions. Render reports from templates by default. Use another
  model call only for synthesis across items.

### Continuous intake

```mermaid
sequenceDiagram
    participant U as User
    participant I as Intake
    participant D as Dispatcher
    participant A as Worker A
    participant B as Worker B
    U->>I: Request A
    I-->>U: Commit and return receipt A
    I-->>D: Wake
    D-->>A: Start A
    U->>I: Request B
    I-->>U: Commit and return receipt B
    I-->>D: Wake
    D-->>B: Start B
    U->>I: Stop A
    I-->>U: Cancellation recorded
    I-->>D: Wake cancellation handler
    D-->>A: Cancel the targeted execution
    B-->>D: Submit draft
    D-->>U: Draft from B
    A-->>D: Execution exited
    D-->>U: A stopped
```

“Received” guarantees that the receipt can recover the input. “Queued,”
“Started” and “Watching” each require separate evidence. Users can submit,
inspect and cancel even when models are unavailable, all Workers are busy or
a question has been waiting two days. Substantive answers remain subject to
model and queue latency.

The Gateway allows up to 42 concurrent Work items per owner. Plan for one
foreground decision slot. When automatic work is introduced, let it occupy
at most one Worker, leaving capacity for owner requests. Control
operations bypass inference and act directly on domain state. Prioritize
owner input in the foreground and decide in arrival order within each topic.
Rotate automatic candidates across sources and raise priority with age. Limit
input size, queue depth, Turn duration and retries. Report rate limits or the
reason for blocking. End database transactions before model calls or mailbox
sends. Reserve owner intake capacity and keep queries and stops available at
full load.

## From signal to decision

### Triggers and routing

| Input | Stable deduplication key including source instance | Permitted effect |
| --- | --- | --- |
| Owner message | Client-generated `client_event_id` reused on resend | Ask, create, follow up or act within a grant. Resolve references to specific work. |
| One-shot or recurring schedule | `CronExecution.id` | Check a work condition only for schedules explicitly targeting Super Agent. Time grants no authority. |
| Watched project run | First settlement of `run_id` | Update subscribers to that exact run and wake existing work under agreed conditions. |
| Worker report | `(attempt_id, report_seq)` | Advance the matching item only. Prevent redispatch as a fresh user request. |

`ThreadKey` identifies a topic within a source, such as a project run, email
thread or reply referencing an item. **Never subscribe a Worker to all of
SuperAgentSession.** One item may follow multiple topics and one topic may inform multiple
items. Each `(event_id, work_id)` pair yields at most one input. Related links
help locate context without forwarding it or expanding access.

### Routing rules and model decisions

1. Verify source, owner binding and visibility. Limit size, sanitize and remove
   self-generated echoes. Save source time, arrival sequence, references and a
   payload digest for new events. Record reasons for drops and suppression.
   Keep sensitive bodies out of logs.
2. Route stops, queries, answers with IDs and explicit new work deterministically.
   Queue complete new requests immediately. Replay returns the original result.
   Reject different content under the same idempotency key.
3. Route explicit references and subscription matches directly to the item’s
   queue. Running work consumes additions at a safe boundary, initially the
   next Turn. A matching condition can wake waiting work. Ordinary context
   updates leave execution and permissions unchanged. Refer replies spanning
   multiple items or seeking broader access back to the Dispatcher at most once.
4. Send unassigned owner text for a short decision. Initially, external events
   can reach only authorized subscriptions. Skip unmatched events. Batch
   automatic events on one topic while retaining member IDs. Keep independent
   owner requests separate. Allow only
   `Reply | Clarify | Start | Continue | Watch | ProposeStop | Ignore`.
   `ProposeStop` requires the user to confirm a specific target. Only automatic
   candidates may be silently ignored. On invalid output, timeout or ambiguity,
   preserve the request and offer retry or target selection. Never guess what
   to cancel.
5. Reread affected work, subscriptions and grant versions before commit.
   Stops, policy changes and concurrent additions invalidate stale proposals.
   Decide again from current state. Persist actions by `(event_id, action_index)`
   for direct replay. A single message can create multiple independent items,
   each traceable to its source.

For example, “Stop that one for now” offers A and B when both are running.
Choosing A submits a precise stop directly. “Also write my weekly report”
can create B even after a discussion about A. Similar titles only suggest
candidates.

### Proactive follow-up

Keep watch conditions, scope, budget, delivery preferences and the owner's
chosen watch lifetime independent of the execution grant. The current
[24-hour grant](../modules/super-agent.md#authorization-lifecycle) can expire
while the owner still wants a watch. Preserve that intent and obtain fresh
authority before another execution. Subscriptions route events to existing work. Cron
determines timing. Show scope, time zone, next trigger and the stop action
at creation. Require owner confirmation for long-lived watches and wider
permissions. The model can suggest watching again but cannot enable permanent
monitoring. The last scenario below needs an independent automation rule that
can create new items repeatedly and belongs to a later release.

| Scenario | Condition and action | Reporting policy |
| --- | --- | --- |
| One-time reminder | Deliver the owner’s text at the due time without inference. | Honor explicit reminders. Write to SuperAgentSession while offline and show the scheduled time if late. |
| Recurring brief | At 09:00 on weekdays, read authorized project changes since the last successful pass. Skip inference when unchanged. | Report changes only. Combine periods missed during downtime and label the coverage window. |
| Conditional follow-up | Watch a run. Analyze failure, close on success and remind once if still running at the deadline. | Check current facts on each change. Continue watching after the reminder. |
| Proactive preparation (later) | With a project failure rule enabled, create a read-only diagnostic item for each new failure without another request. | Combine the same fault by rule and object. Report actionable findings and decisions that require the owner. |

Stopping a watch prevents further wake-ups. Revoking permission blocks new
restricted actions and cancels executions outside the remaining grant. Allow
per-item muting, quiet hours and digest windows in the owner’s time zone.
Ordinary progress updates the work card only. Keep results during quiet hours,
delay push and recheck stale questions before sending. Use the confirmed
notification method for explicit timed reminders. Pause follow-up and combine
alerts after repeated automatic failures.

### Project events and schedules

**Project runs.** Resolve “this run” to `project_id + issue_id + run_id`.
Show the card number and run number. Clarify ambiguous targets. Project appends
`IssueRunSettled` in the first successful settlement transaction. Record the
subscription’s start position and immediately reread the run to cover races
during registration. [`ProjectEvents`](../../crates/project/src/events.rs)
signals changes only. Super Agent resumes from its own cursor and reconciles by
ID through [`ProjectManager`](../modules/project.md).

Project should expose a read-only summary with settlement status, time,
optional sanitized error and card reference. Queued and budget-paused runs
remain unfinished. In the example, success closes silently, cancellation
appears on the card and failure triggers analysis. Flag missing or truncated
errors as insufficient evidence. One session may have multiple runs. When
authorized to read more evidence, match `IssueRun { run_id }` exactly.
The latest Turn in the session may belong to a different run.

For board-wide briefs, page through authorized settlement events from the
last successful position. Query Project for earlier periods or disclose the
coverage limit. After each period, return to `WaitingEvent` and retain the
next schedule. The first release observes only. Preserve read state and leave
retries, approvals and writes to `issue_runs` to Project. Future card creation
requires a Project operation replayable by dispatch ID that preserves budget
and worktree rules.

**Schedules.** Reuse [`CronScheduler`](../modules/cron.md) for time zones,
one-shot and recurring schedules and slot deduplication. Add a typed target
`SuperAgent { work_id, schedule_revision }` to `CronJob` and `CronExecution`
snapshots. Existing data follows the original path. Super Agent targets deliver
events only, avoiding extra Cron sessions, inference and notifications.
Require a nonempty prompt only for targets that use inference. Register alarms
idempotently by item and schedule revision. Show failed registration as inactive.
If recovery finds an overdue one-shot deadline that was never registered,
perform one catch-up check with the same business key.

The [current scheduler](../../crates/cron/src/scheduler.rs) can mark an execution
`Dispatched` after sending it to an in-memory channel. Startup retries only
`Pending` executions. Append `CronExecutionRecorded` when Cron first stores the
snapshot. For Super Agent targets, this transaction completes the durable handoff
and marks the execution `Dispatched`. Super Agent consumes the log. Route manual
fires, startup recovery and ticks by target. Preserve ordinary Cron scheduling
and delivery. On consumption, check work authorization, active state and
schedule revision. Record suppression before acknowledgment for expired or
revoked targets. `Dispatched` confirms handoff only. Query Work for progress.

**Event and deadline races.** Serialize both signals for A against the same
work version. If the 18:00 check finds a failure, handle it immediately.
Enforce uniqueness of `(work_id, run_id, failure_analysis)` to prevent duplicate
analysis. If unfinished, record one deadline reminder and retain the terminal
subscription. Recheck before delivery and suppress stale reminders. If Project
is unavailable, report “Temporarily unable to confirm” and leave status unknown.

## Work lifecycle

A work item represents an independently stoppable, deliverable commitment
across wake-ups. Each attempt starts at most one root Turn, which may
make multiple model and tool calls. Waiting
for an event or a person and queuing consume no execution slots. Super Agent owns
[work states and transitions](work.md#state-and-data).
[`session_tasks`](../modules/task.md) remains a session checklist.

The Worker receives a goal, completion criteria, permission limits, upper input
sequence bound and evidence references. Reports are limited to
`Ready(summary, artifacts)`, `NeedInput(question)`, `Wait(condition)` or
`Blocked(reason)`. After [report validation](work.md#evaluating-completion),
SuperAgentSession shows the result, missing material, waiting condition or blocker. The
runtime samples ordinary progress. A terminal Turn records its outcome while
the execution scope may still be unwinding and Work may need further action.

**Concurrent additions.** Fix `through_seq` at claim. Check later input and
the active attempt together at settlement. If “Remove client names” is queued
but unconsumed when B finishes, withhold the draft from SuperAgentSession, continue work and
deliver the revision. Check the version again before publication. Unrouted
free text cannot recall a delivered result. Show “Follow-up received” and
“Applied” separately. Use a stop action targeting the item for immediate
interruption.

**Scope of a stop.** Close subscriptions and invalidate timers and unsent reports
for that item. Cancel directly when no owned execution remains. Otherwise,
persist `Stopping` and the target `attempt_id` first. Follow the
[stop protocol](work.md#recovery-and-stopping) to block late starts and await
exit of the root Turn and owned children or Jobs. Keep each reservation
until that execution exits. Keep late reports for audit only. Domain commit order
resolves completion and stopping. Terminal states stand. Stopping A leaves
the observed run and B alone. Ordinary Chat retains its `/stop` behavior.
Stopping cannot undo external effects that have already occurred.

## Sessions, context and permissions

**One conversation, multiple execution contexts.** Add `SuperAgentSession` and
`SuperAgentWork { work_id }` to [`TriggerSource`](../../crates/model/src/session.rs)
as independent root sessions. Bind native identity through
[`AgentProfile`](../modules/agent-profiles.md) and retain model selection rules.
Business IDs connect Work to SuperAgentSession. Each has its own context and
uses [Session](../modules/session.md) for single-Actor writes and cold recovery.
SuperAgentSession is the owner's long-lived main Agent conversation. It
appends messages directly and keeps their original ordinals through context
compaction. Use the same Actor and AgentLoop for routing in step 09.
Workers and their children use ordinary context compaction and the Agent's
[Trace](../modules/trace.md#worker-traces) recording, secret masking and
replay. An operator can inspect drafts, failed attempts and tool calls
before settlement. Only the winning result is eligible for SuperAgentSession delivery.
Keep Workers out of ordinary chat lists. Reject ordinary Chat
writes to both session types. Prevent slash commands, model changes and direct
session attachment from bypassing dispatch. `hidden` controls display only.

| Proposed Turn input | Session | Behavior |
| --- | --- | --- |
| `SuperAgentRoute` | SuperAgentSession | Make a short decision from persisted events and read-only summaries. Return a structured proposal without waiting for approval or sending push. |
| `SuperAgentRun` | Work | Run the native Agent loop in a separate session under this Work’s policy. Return a structured report and support cancellation by item. |

Under the [Turn contract](../modules/turn.md), count both as cancellable
chat turns. End the Turn before waiting for a person.
Keep progress and errors in the execution session. Apply the Agent’s memory
policy within the Work’s scope.
The Actor appends each accepted input once using its receipt ID. When
interpretation is needed, `SuperAgentRoute` then reads an ordered snapshot
through that input and writes the decision to Turn output. The Actor appends
approved replies and Work notifications directly. A transcript write
creates no Turn. Only a new assistant row can trigger push.
Keep decision progress independent of the inbox checkpoint. A crash after
recording the message must leave any unfinished decision recoverable by receipt.
Keep internal decision JSON out of the conversation. Review storage encoding,
`is_chat_turn`, `is_attended`, `is_user_facing`, crash recovery, Trace types,
visibility, chat sync and push together. Give SuperAgentSession inference its own short
timeout. Keep state queries independent of that Actor.

SuperAgentSession retains owner messages, clarifications, decisions and briefs.
Include bounded active work, recent results and expandable IDs in decisions.
Retrieve older items with authorization. Read subscriptions, deadlines and
open commitments from durable records so compaction cannot discard them.

### Worker permissions

For new work, start from the ordinary Agent with the same owner, profile,
workspace, source channel and attendance conditions. **Omitting extra
restrictions preserves ordinary capabilities and approval requirements.**
Use the same model selection, multi-step reasoning, tool execution, recovery,
skills, memory, MCP, subagents and background Jobs. Keep dispatch and SuperAgentSession
delivery separate. Avoid maintaining a second tool registry or inference loop.

`Effective scope = Agent scope at acceptance ∩ Work restrictions ∩ current Agent scope`

An omitted dimension adds no limit. Explicit denial blocks the action.
[Normal policy](../permission.md), resource ownership, trust, channel rules,
approval and sandbox requirements still apply. Waiving a prompt never
overrides a Work restriction.

| Request | Additional restriction | Expected behavior |
| --- | --- | --- |
| Fix the failing tests | None | If the Agent can edit this repository and run tests, the Worker can inspect, edit, test and revise within one Turn. |
| Watch this run of Mobile #42 | Read this run’s summary only, report to SuperAgentSession | Analyze failure without retrying the run, editing the card or writing through another tool. |
| Draft a report from three notes | Only those notes and a private draft | Refine the draft without reading other notes, updating shared memory or sending it. |

- **Authority.** Record the principal, policy basis and version, extra limits,
  expiry and budget at acceptance. Freeze the scope for each attempt. Recheck
  before context or material reads, every model and tool call, result writes
  and delivery. Revocation blocks affected actions and requests cancellation.
  A later policy expansion requires explicit owner authorization and a new
  claim before existing work can use it. Events, schedules, tool output and
  model proposals supply data only.
- **Enforcement.** Filter discovery for usability and check the actual
  operation and target at execution, including resolved `ToolInvoke` calls,
  [MCP](mcp-tool-approval.md), file paths and outbound destinations. A read-only
  item must not write through Bash. Reject an operation when its adapter or
  sandbox cannot enforce the scope. Children and Jobs inherit all parent
  restrictions and apply their own checks.
- **Context.** Resume the Work’s own history. Apply [context](../modules/context.md)
  limits to skills, memory, search, transcript reads and derived summaries on
  initial load, hot reload, compaction and cold recovery. Keep SuperAgentSession and other
  private transcripts separate. Recheck access before reusing cached material.
- **Approvals.** `NeedInput` ends the Turn and records a specific, sanitized question keyed by
  `work_id + question_id`. The domain alone requests verification of uncertain
  external changes. An answer supplies data. Use [Human Ask](../modules/human-ask.md)
  for tool approval. When unattended execution cannot secure required approval,
  block the action, surface the reason and release the slot on exit. Reference
  the original `ask_id` only for an actual resumable approval. Recheck the exact
  action, target and policy on resume.
- **Cost.** Count each model call against the attempt limit and retain
  [CostManager](../modules/cost.md) checks. Bound tokens, concurrency and
  proactive notifications even on free models. Preserve queries, stops and
  reminders that need no inference when the budget runs out.

## Persistence and recovery

### Durable facts

The [Work storage design](work.md#initial-storage) assigns ownership of active
attempts, subscriptions, input positions and history. Super Agent starts with
`work_items` for current commitments and adds `work_subscriptions` with topic
routing. Sharing the log and consumer progress avoids separate `super_agent_events`,
`super_agent_attempts` and `super_agent_outbox` tables. Defer `super_agent_rules` and a
general automation management API.

### Write order

Follow the [intake through delivery protocol](work.md#from-intake-to-delivery).
The server resolves `super_agent_session_id` from the trusted owner scope.
The `SuperAgentInputAccepted` event ID doubles as the receipt ID and the
source of one user message. Return a receipt only after `accept` commits.
Fail explicitly if the database cannot accept writes. Track routing by receipt
ID. A crash after the user row commits can leave the decision outstanding.
Resume the decision after finding the existing row. Reuse a committed decision
or a durable obligation to handle it later.

**Input before echo.** A receipt may precede the SuperAgentSession message. For text without
a durable source, use [blob storage](../../crates/storage/src/sqlite/blob.rs)
to persist checked material before committing the intake event. Assign a
distinct server-side material ID per write. Retrieve by instance, owner and
material ID. A full `BlobRef` carries read credentials. Resolve it only inside
an authorized material read. Events and receipts carry credential-free
references. Concurrent submissions under one key use the first committed
reference. A failed event commit after a successful material write may leave
unreferenced data. Track its count and size against quotas. File writes and
event commits cannot guarantee atomicity across storage media. Step 07 must
recover original input after an immediate restart between receipt and SuperAgentSession append.

**Cross-domain handoff.** Follow the [project execution path](../../crates/agent/src/actor/router/issue.rs)
and subscribe to `TurnLifecycle` before sending execution messages. At claim,
fix the Worker session, `attempt_id` and preallocated `turn_id`. Redelivery
reuses those IDs and the [original execution request](../modules/turn.md#delivery-and-ownership).
Only a true retry changes the attempt and Turn IDs. On a terminal signal,
missed broadcast or Actor exit, look up the exact persisted Turn and settle
from its validated structured report.

**Session writes.** The [inbox](../modules/super-agent.md#superagentsession-inbox)
sends events to the SuperAgentSession Actor in order. The Actor calls
[`append_super_agent_session_message`](../modules/session.md#superagentsession-binding)
with the acceptance or notification event ID as `source_event_id`. Advance the
contiguous cursor only after a successful append, confirmation of the original
row or a durable suppression decision. Never skip a failed write. Quiet hours
delay push while SuperAgentSession writes proceed. Replies reference the original request
and work item. If a receipt precedes a history row, the client folds the
temporary bubble into that row by `client_event_id`. Work details remain
available for queries. Push serves only as a wake-up. For future external
channels without idempotency, verify uncertain delivery before resending.

### Startup, failures and shutdown

Follow [recovery and stopping](work.md#recovery-and-stopping) item by item.
Subscribers resume from their own durable positions. Restore missing timers
from Work, reread target runs and check deadlines. After Turn recovery as
`SystemCrash`, reconcile prior effects before retry. Reuse confirmed results.
Retry only authorized, safely repeatable actions. Verify uncertain effects first.

Monitor the oldest pending input, stuck attempts, source latency and undelivered
results. In persistent deployments, the system service manager restarts a
crashed Gateway. During graceful shutdown, stop claiming, wait a bounded time
for in-flight work and leave pending records for recovery. Disabling the feature
pauses new dispatch while keeping queries, stops and history available.
List paused reminders explicitly. Preserve sessions, original transcripts,
summary cursors and channel bindings across shutdown, reaping, hiding and
feature deactivation.

## Baybo integration and delivery

### Module responsibilities

| Module | Responsibility |
| --- | --- |
| [`baybo-super-agent`](../modules/super-agent.md) | `SuperAgentManager` owns domain rules and exposes intake, query, decision, claim, report, stop and reconciliation operations. Start with typed events and defer a general plugin registry. |
| Shared Event Log | Ordered reads, read-only replay and independent consumer progress. Super Agent reads within authorized scope. Producers define event meaning. |
| `baybo-model / store / storage` | Shared IDs and data types, persistence contracts, SQLite transactions and unique indexes under the [existing storage layers](../modules/storage.md). |
| `baybo-agent / session / turn` | Native Actors, session recovery by ID, brief decisions, Worker execution, cancellation and single-writer delivery. Keep Super Agent store handles private to Super Agent. |
| `baybo-cron / project` | Reliable due events and scoped project run queries respectively. Each owns its internal scheduling, persistence and business decisions. |
| `baybo / gateway` | [Wiring and lifecycle](../modules/bootstrap.md), owner authentication, request validation, rate limits, sanitization, API and client updates. Inject only required operations. |

### Initial API contract

Expose `/v1/super-agent` to authenticated owners. Reject requests that supply
their own identity or an arbitrary reply destination.

| Relative path | Contract |
| --- | --- |
| `GET /session` | Resolve the stable `super_agent_session_id` for the authenticated owner. |
| `POST /inputs` | Accept `{client_event_id, intent, content, target?, restrictions?}`. Support explicit `new / follow_up / answer` and add `auto` with natural language routing. Follow-ups must reference Work and answers must also reference the current question. Return `202 {receipt_id, super_agent_session_id, state, work_ids}` after commit. The list can be empty while routing is pending. |
| `GET /inputs/{receipt_id}` | Return `pending` or `assigned` with `work_ids` and current Work summaries. Later routing can add clarification or a failure reason. |
| `GET /work`, `GET /work/{id}` | Provide a paginated overview and details including trigger, state, latest progress, next condition, outstanding question and artifacts. |
| `POST /work/{id}/cancel` | Stop the specified item idempotently. Return stopped, stopping or the existing terminal outcome. |

For `new`, optional `restrictions` can only narrow access. Resolve and persist
the effective scope on the server and show it in Work details. A changed
restriction under the same receipt key conflicts. Follow-ups and answers
leave authorization unchanged.

Once proactive follow-up is available, explicit `new` can supply a typed watch
condition with a confirmed target run, optional deadline, time zone and reporting
preference. Revalidate target and authorization on the server. Return pending
registration or active status. Users can create and revoke watches even with
natural language routing disabled.

SuperAgentSession history uses [chat sync](../sync-protocol.md) ordering and recovery.
Offer owners a read-only subscription. Send all requests through the API above.
An ordinary Chat echo cannot serve as a durable Super Agent receipt. Work changes
send invalidation hints only. Refetch from the API on first open, reconnect or
a detected gap. On overload or unavailability, retry with the same request ID.

### Phases and acceptance

Evaluate user-visible behavior in three phases. The [implementation plan](work.md#implementation-plan)
places shared storage, execution and recovery tests in the relevant earlier PRs.
Explicit actions can ship before natural language routing.

1. **Continuous intake.** The resident Gateway enables explicit intake,
   SuperAgentSession, native Agent Workers, queries, referenced follow-ups
   and targeted cancellation. Connect the web owner entry point to these
   operations. Make A hang indefinitely and submit B while it
   runs. B must finish independently. Fill all slots and verify C still receives
   a receipt and can be cancelled while queued.
2. **Proactive behavior.** Add watches for specific runs, one-time deadline
   checks, recurring briefs, watch previews, muting and budgets. Replay the
   opening scenario with a virtual clock. Cover time zone changes, repeated
   failure signals, deadline races, offline recovery and revocation. Idle windows
   with no changes make zero model calls. One failure creates one diagnostic item.
3. **Reliability before more channels.** Inject faults at each
   [interruption point](work.md#recovery-and-stopping). Test stale reports,
   duplicates, out-of-order input, Actor reaping, forged owners, unauthorized
   tool calls and cross-item leaks. Run regression tests for ordinary Chat
   interjections and stops, one-shot and recurring Cron delivery, project runs
   and approvals. Add mobile and explicitly bound external sources later.

Target local p95 durable intake latency below 200 ms, pending load testing.
Measure intake to decision, decision to start and event to reminder separately.
Compare idle and saturated operation. Track the direct routing rate, automatic
inference cost, duplicate deliveries, failures and muted notifications.
Users should be able to tell whether their request arrived, who is handling
it and when to expect another reminder while earlier work continues.
