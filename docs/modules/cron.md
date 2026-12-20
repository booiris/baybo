# cron - Cron Jobs and Scheduler

## Overview

The `cron` crate owns scheduled recurring work end-to-end: the `CronScheduler` (`scheduler.rs`) that ticks against the store, the `Shutdown` trait (`shutdown.rs`) used to bound the scheduler's tick loop, and `CronError`. The cron data types (`CronJob`, `CronExecution`, `CronTarget`, `CronStatus`, `CronSchedule`, `ExecutionStatus`, `ExecutionOutcome`, `PendingCronResult`) live in `baybo-model` (re-exported here for back-compat); the `CronStore` persistence trait lives in the `baybo-store` ports crate. It uses standard cron syntax (5-field expressions normalized to 6-field for the `cron` crate) for recurring jobs and an absolute UTC instant for one-shot jobs. The sqlite implementation of `CronStore` lives in `baybo-storage`; the LLM-invocable cron tools (`CronCreate` / `CronUpdate` / `CronDelete` / `CronPause` / `CronResume` / `CronList`, plus `report_nothing` for recurring fires) live in `baybo-cron::tools` (the crate depends on `baybo-tools` for the `Tool` trait). `baybo-agent` re-exports `CronScheduler` and `CronTriggerEvent` for assembly-layer consumers.

Jobs belong to a user and channel. Each dispatched agent fire starts with a fresh session and transcript. For a one-shot job, `origin_session_id` identifies the conversation that receives the result. A recurring slot can end before dispatch when a preflight check skips it.

## Durable handoff to Super Agent

Every new execution publishes one [business event](storage.md#business-event-log),
including ordinary jobs, manual fires and skipped preflights. The target on
the execution determines what happens next.

| Target | State at commit | Next step |
| --- | --- | --- |
| `CronTarget::Agent` (default) | `Pending` or `Skipped` | Send pending fires to the router, then mark dispatched. Recover pending snapshots on startup. |
| `CronTarget::SuperAgent { work_id, schedule_revision }` | `Dispatched` | The log is the handoff. Work owns any later decision. |

A Super Agent alarm skips Bash, Vault access, the trigger channel, session
creation, inference and Cron notifications. An unexpected pending alarm is
left for repair. The delivery ledger excludes alarms even with a one-shot
schedule. The session and notification rules below apply to agent fires.

**Creation remains disabled.** `NewCronJob` and built-in seeds create agent
jobs. Neither `CronJobPatch` nor the CLI, tools or web API can set a target.
Tests seed alarms through the storage port. Enable registration only after
step 12 has a live consumer, a durable start position and an idempotent
registration policy for each work item and revision.

### Recording and recovery

The [SQLite write](../../crates/storage/src/sqlite/cron.rs) checks the live
job, status, slot, update timestamp and target in one write transaction.
The execution target must match the snapshot, including its revision.
The unique key `(job_id, scheduled_fire_time)` at microsecond precision
chooses one winner. A lost condition or duplicate slot publishes nothing.
Insert, event append and any in-transaction schedule change roll back together.

A scheduled fire advances its slot after commit. If interrupted, the next
tick finds the existing execution, ends a one-shot or advances a recurring
schedule from now, and skips preflight and dispatch for that slot. Manual
fires use request time as their slot. For every manual one-shot,
`CronScheduler::trigger_now` supplies a `CronFire` that sets the job to
`Executed` and clears its next slot **inside** the insert transaction.
Otherwise a restart could miss the manual execution when looking up the
planned time. Another explicit request can still fire the job again.
Manual recurring fires leave the schedule alone.
See [the scheduler tests](../../crates/cron/src/scheduler.rs), including
`cron_handoff_survives_exit_between_record_and_advance`.

### Consumer contract for step 12

1. Bind an authorized local subscription to `baybo_store::cron::cron_event_scope()`
   (the `cron` feed in this workspace database). Decode `CronExecutionRecorded`
   v1. Subject replay uses `cron_job_subject(&job_id)`. The occurrence time
   is the triggering instant. The payload contains only `job_id`,
   `execution_id` and `scheduled_fire_time`.
2. Resolve `CronScheduler::execution_target(&event)`. This reads by execution
   ID and checks job ID and slot. Edits, retargeting and recycling the job
   leave the original target intact. Filter ordinary fires. Stop at unreadable
   required events or missing or inconsistent snapshots for repair.
3. Deduplicate by source workspace and execution ID, also the event dedup key.
   Recheck the work owner, active state, grants and current schedule revision
   before acting. Time grants no authority. Persist handling or suppression
   of stale, stopped or revoked alarms before advancing the consumer cursor.
   Keep historical replay free of actions and acknowledgements.
   `Dispatched` confirms the handoff alone. Query Work for progress.

### Rollout and rollback

Upgrade readers first. [Ordinary rows](model.md#cron-targets) retain their
original format and history is never backfilled. SQLite nests alarm snapshots
under `targeted` because a legacy reader ignores unknown fields but requires
a top-level schedule and prompt. Old binaries skip these unreadable rows on
list scans and cannot service their deadlines. Keep a compatible reader for
outstanding alarms, pause registration and transfer or pause commitments
before a downgrade. Preserve executions and log positions. Never flatten an
alarm into an ordinary job to restore compatibility.

## Bash preflight for recurring jobs

A recurring job can decide whether a slot needs an agent before the router
creates a session. For example, send this patch to `PATCH /v1/cron/{id}`.

```json
{
  "preflight": {
    "command": "bash check.sh",
    "workdir": "queue",
    "timeout_seconds": 15
  }
}
```

Put the script under `<workspace>/work/queue/check.sh`. An inline Bash
command also works. This example checks a local queue file and sends its
size to the agent only when data is available.

```bash
set -eu
bytes=$(wc -c < pending.jsonl)
if (( bytes == 0 )); then exit 10; fi
printf 'Pending queue size in bytes = %s\n' "$bytes"
```

- Exit **10** consumes this slot as `Skipped`. No session, LLM request or
  notification is created. The job advances even on a skip, so
  `last_triggered_at` includes checks.
- Exit **0** dispatches the ordinary task with stdout appended as untrusted
  tool output. A check that finds work should leave the work for the agent.
- Any other code, timeout, bad working directory or denied execution
  dispatches the agent with the failure. On nonzero errors
  stderr takes precedence over stdout. Both streams are drained with bounded
  memory. Sensitive output is withheld and text passed on is capped at 8 KiB.
  The stored job prompt stays unchanged.

The check is an optional part of `cron_jobs.data`. Old rows need no migration.
`CronCreate` and `POST /v1/cron` accept the object. On `PATCH`, omission
preserves it, an object replaces it and null clears it. Strict tool schemas
can fill unused fields with null, so `CronUpdate` treats null as unchanged
and uses `clear_preflight: true` to remove a check explicitly.
Clear the check when switching to a one-shot. Built-ins cannot have checks.
Manual `trigger_now` bypasses the check. The web edit dialog and iOS job
list (swipe right) can preview a check via `POST /v1/cron/preflight/test`.
The body is the preflight object itself. A preview only runs the check.

### Execution and authority

Model requests to set or replace a check require a fresh, uncached
`ExecCommand` approval. Cron tools keep vault placeholders unresolved.
A referenced script is loaded each time and may change after approval.
Both previews and scheduled checks run directly on the gateway host via
`/bin/bash --noprofile --norc -c`. They have the gateway user's file and
network access, including access outside the workspace. They inherit the
gateway environment with `BASH_ENV` removed and `PWD` set to the working
directory. Only configure trusted commands and scripts. Previews can
have real side effects.

### Moving a credentialed check to preflight

Reuse the user Vault names from the Bash tool's `secret_env`. For example,
if the script reads `MEMO_SERVER_URL` and `MEMO_ACCESS_TOKEN` from its
environment, preview this object at `POST /v1/cron/preflight/test`.

```json
{
  "command": "bash check.sh",
  "workdir": "memo-archive",
  "timeout_seconds": 30,
  "secret_env": ["MEMO_SERVER_URL", "MEMO_ACCESS_TOKEN"]
}
```

Once verified, use that object as the `preflight` field in a job patch.
The web and iOS editors accept comma-separated names. Replacing a check
replaces the entire list. Omit the list or use `[]` to remove all injections.
Use `baybo secret add` to store a new user secret. MCP credential bags and
redaction placeholders are outside this namespace.

The approval lists the requested names. Each preview and scheduled check
resolves them through the same `SecretAccess::resolve_env` as Bash, inside
the timeout and after permission and directory checks. Rotation takes
effect on the next invocation. Only the child process and its descendants
receive the values. A missing or unusable secret returns `unavailable`
without launching Bash and wakes the agent on a scheduled run.

Names must be distinct, case-sensitive environment identifiers. The runner
reserves `PWD`, `BAYBO_PROCESS_TOKEN`, `BASH_ENV`, `ENV`, `SHELLOPTS`,
`BASHOPTS`, `LD_*` and `DYLD_*`. Jobs, execution snapshots and audit logs
carry names only. The runner withholds output containing an injected value
before truncation, including short values the leak detector would miss.
Scripts must avoid printing transformed or partial secrets or writing
credentials to files.

### Scheduling and limits

The optional starting directory must resolve inside `work/` and defaults
to its root. Commands can use absolute paths. The timeout defaults to
15 seconds and accepts 1–60. The shared process manager owns the process
group and cleans it up on timeout or cancellation. Manual permission
mode denies checks, so scheduled jobs fall back to the ordinary agent path.

Up to eight scheduled checks run concurrently, with one in flight per job
per scheduler. Excess jobs remain due, oldest first. A separate pool limits
operator previews. Checks must tolerate repetition after a crash or when
two schedulers see the same slot. After checking, the conditional execution
insert checks the original job version and deduplicates the slot. An edit
that raced the check discards the stale result. The execution snapshots
the check and its result, including duration and exit code when available.
A skip is terminal on insertion. Restart recovery only dispatches pending
rows and reuses their saved results without rerunning the check.

## Where a fire's result goes

The two schedule shapes have genuinely different notification stories, and the design leans into that rather than papering over it. Both are **deterministic**: no LLM inference sits in the delivery path, so the model can never digest a scheduled reminder into silence, and delivery itself costs no additional inference.

### Recurring (`CronSchedule::Cron`) — the fire opens a conversation

Every fire's fresh session is a **first-class conversation**: `CronTrigger::conversation = true`, titled `{job title} · {M/d}` (the fire's date in the job's own timezone), listed in the chat sidebar, replyable, pinnable, and pushable. Being replyable has two consequences for its actor, and both are load-bearing: it is **registered** with the supervisor (an unregistered actor would let a reply fork a second actor over the same transcript), and it is **not stopped** when the fire ends (it is reclaimed by the idle reaper, like every other conversation's). Stopping it immediately would be worst exactly when it matters most — the moment after a notification lands is when a user is most likely to reply, and a reply that raced the stop would be routed into a mailbox nobody is reading, reported as delivered, and dropped. The fire's reply dispatches out through the channel exactly as before — the conversation *is* the notification, and the user can follow up in it ("expand on the third item"), because the fire's framed prompt and its reply are both right there in the transcript.

The next fire still mints a **new** conversation; a fire never appends to a previous one (see the clean-transcript decision below).

A fire that produces no reply — it failed, or it ran and said nothing — would otherwise leave a conversation that is empty when opened and, having dispatched nothing, never announced itself at all (clients learn a new conversation exists from the activity pulse the gateway derives from *channel dispatch*). So those outcomes publish the **same framed notification row** a one-shot delivers to its origin: `⏰ Scheduled task "…" failed:` or `It ran, but produced no output.`

A `*/30 * * * *` job with no skipped slots opens 48 conversations on a 24-hour day, so the fires are collapsed into one chat-list row — a **cron group** — rather than landing flat next to real conversations. The grouping is *derived*, not stored: every fire already carries `CronTrigger::cron_job_id`, so clients group on it and the gateway supplies the label. No folder row is created; `sessions.folder_id` and the folder tree are **not** used. See [`docs/cron-groups.md`](../cron-groups.md), which also records why the obvious folder-row design was rejected — it stores the same fact twice and every mechanism that keeps the copies in sync has a way to leave behind a cron folder that no API can delete.

Grouping is not a mute: each dispatched job still runs its agent and may push. The group's badge can be cleared in bulk (`POST /v1/chat/sessions/read`), but a user who is tired of a job still deletes it.

### One-shot (`CronSchedule::At`) — the fire reports back to the conversation that scheduled it

A one-shot's session is a **private workspace**: it is not listed, cannot be attached to, and dispatches nothing (`CronDelivery::OriginSession`). Its actor is unregistered — nothing will ever route to it again. Its result is delivered into the conversation that created the job, where the user is actually looking:

1. **Waiter.** When the Router dispatches a one-shot fire it also spawns a waiter (`actor/router/cron.rs`), subscribed to the `TurnLifecycle` bus **before** the trigger is sent — the fire's terminal event is published from inside its own turn, so a later subscription could miss it. The waiter also watches the fire actor's token, so an actor that dies before opening a turn still produces a notification (reconciled against the store, then reported as a failure) rather than nothing. It runs **even when the trigger cannot be handed to the actor at all** (a closed mailbox during a shutdown race): the scheduler has already recorded that execution as dispatched, so nothing else would ever retry it — the Router trips the token instead, and the waiter reports the fire as failed.
2. **Ledger.** On the terminal edge the waiter stamps the outcome onto the `CronExecution` — `fire_session_id`, `outcome`, `reply_ordinal`, `completed_at` — **before** delivering, so a crash in the delivery window leaves a durable record instead of a lost result.
3. **Delivery.** The waiter routes `AgentMessage::CronResultReady` to the origin conversation's actor via `route_or_spawn`, hydrating it if the idle reaper had reclaimed it. The message sits in the `BackgroundJobFinished` mailbox tier: behind a queued user turn, ahead of a stop.
4. **Append (no inference).** At the origin's next turn boundary the actor dedups on `execution_id`, un-hides the conversation if the user had removed it from their list, reads the fire's reply row, appends it as a `MessageSource::CronNotification` assistant row framed with a scheduled-task header, dispatches it to the channel, and resolves the ledger (`notified_at`). An append that does not reach the store is a **failed** delivery, not a quiet one — the row would live only in the actor's memory and the push would have no durable row to preview — so the ledger is left unresolved and the re-drive retries it.

Timeliness costs nothing here: the only wait is an origin actor that happens to be mid-turn, and splicing a notification into a reply the user is watching stream would be worse than the few seconds it takes for that turn to end.

### Unread comes for free

Both paths land an ordinary assistant row in an ordinary session, so the existing read-state machinery covers them with no cron-specific work: the fresh recurring conversation has no `read_cursor`, so its reply counts as unread; the one-shot's notification lands past the origin's cursor and bumps that conversation's badge. Live signalling works too — `session_pulse` observes channel dispatch, so both the fire's reply and the origin append pulse `Frame::SessionActivity`. Two silences are by design: a blank reply is suppressed before dispatch, and a one-shot fire session in `OriginSession` mode dispatches nothing (its signal comes from the origin instead).

### Every outcome notifies — for both kinds of fire

A scheduled task that silently evaporates is the worst failure this feature can have, so by default **every** fire produces exactly one notification, whichever kind it is and however it ended. There is no blank-reply suppression (unlike `SubagentNotification`, where the model's silence is a legitimate "not worth interrupting" judgment). The single exception is opt-in and explicit — a recurring fire that calls the `report_nothing` tool (see [A recurring fire can stay silent](#a-recurring-fire-can-stay-silent)); everything below is the default that still holds for every other fire:

| Fire outcome | One-shot → origin conversation | Recurring → its own conversation |
|---|---|---|
| Success | Header + the fire's reply, plus any media | The reply itself (the conversation *is* the report, so no header is added) |
| Blank (ran, said nothing) | Header + "It ran, but produced no output." | The same framed notification row |
| Failed (error / cancelled) | Failure header + the reason from the job row | The same framed notification row |

The non-reply outcomes go out as a real `CronNotification` **assistant row**, never as a `Notice`, and the difference is not cosmetic. A row survives a reload, is read back by the model on a follow-up turn, raises the conversation's unread badge, and rides its `CronNotification` job's `Completed { reply_ordinal }` edge to the user's phone. A notice does none of those — a failed scheduled task would surface as an unbadged, unpushed conversation the user has to spot for themselves.

Two behaviour changes fall out of this, both deliberate: a fire that produces nothing now says so (it used to be dropped on the floor), and a **failed recurring fire now pushes** (an earlier revision reported it as a notice, and therefore not at all on a phone).

### A recurring fire can stay silent

A recurring job whose intent is to *watch* for a condition and speak up only when it holds ("check the build; tell me only if it broke") would otherwise fire an empty conversation and a push on every quiet run. So a recurring fire — and only a recurring fire — is offered a `report_nothing` tool (`baybo-cron::tools`) that suppresses its own notification for that run.

The signal is **explicit and positive**, which is what keeps "silence is the worst failure" intact: the model calls the tool to declare the run had nothing to report. A crash, timeout, or error never calls it, so a **failed fire still notifies**; and a blank run that did *not* call it is still treated as a possible cutoff and notifies with "It ran, but produced no output." Only a healthy fire that explicitly opts out goes silent.

There is **no per-job flag** — every recurring job's fire may make this call, so the tool's description carries the guard: it is for a scheduled *check* that found nothing, never a way to skip work a job was told to always do (a digest must still produce its digest). The tool is a no-op anywhere it cannot apply.

Mechanically, suppression is local to the recurring fire (which has no delivery ledger or waiter — that is the one-shot path) and covers all three of a fire's independent visibility surfaces at once:

- **Push** — the fire's `Cron` turn completes with a reply-less `TurnOutput::Structured` result, so its `Completed` edge carries no reply ordinal and `PushDispatcher` skips it (`gateway::push` returns early on `reply_ordinal: None`).
- **Live pulse** — `dispatch_cron_prompt` dispatches nothing, so no `Frame::SessionActivity` fires.
- **Chat-list row** — the fire's own conversation is hidden (`set_hidden(true)`), so it leaves no empty row.

The fire still ran and its reply row and transcript survive in the (hidden) session — suppression hides, it never deletes, so a run that goes wrongly silent stays inspectable (`include_cron`).

**Visibility scope, not just a runtime no-op.** The tool is omitted from the LLM's tool list outside a recurring fire, via a trigger-scope axis on `ToolRegistry::tool_definitions_for_session` (`Tool::trigger_scope` → `ToolTriggerScope::CronConversation`, keyed on `is_cron_conversation()`) that mirrors the manifest's `channels` axis. Both the channel and the trigger are fixed for a session's whole life, so the tool list stays byte-stable within a session and the prompt cache holds. The effect guard is separate: the fire's `NotifySilence` handle (`ToolContext::notify_silence`) is present only on a recurring fire turn, so a call on a user reply in a cron conversation — where the tool is visible for cache-stability but should not act — is a no-op.

### A recurring fire can move its work to the background

A recurring fire's own turn may start slow work in the background (`Session::can_host_background_jobs`), as a chat turn can: it reports what it has, ends, and the analysed result arrives later as a background-notification turn in the same conversation. Only work started detached on purpose (`background` / `group`) goes there — a call that merely overruns its `timeout_ms` in the fire's own turn is killed, since moving it would push "results will follow" and then the result. That follow-up is the fire's real report, so it is treated like the fire:

- **Which follow-ups count.** The agent loop records the handles each turn hands over; after the fire turn — even one that went on to fail — the actor stores them as `BackgroundNotificationState::cron_report_handles`, and a fire report's own hand-overs join them. A notification batch carrying only those handles is the fire's report. A batch with any work a user started by replying reports like any chat's, so the user's own result can never be silenced.
- **Silence.** The follow-up turn gets a `CronReportTurn` (`baybo-agent::runtime::cron_report_turn`) like the fire's own, carrying its `NotifySilence`, so `report_nothing` silences it exactly as it could the fire. Like the fire, it does not stream, so a silenced follow-up shows nothing live.
- **Visibility.** A follow-up with something to say un-hides the conversation (a silenced fire hid it), and pushes through a zero-inference `CronNotification` turn completed on its reply row — background notification turns themselves never push.
- **Failure.** A follow-up whose review keeps failing would otherwise settle passively, into a conversation that may be hidden. Instead the conversation is un-hidden and a framed failure notice is posted, as for a failed fire.
- **A blank fire.** A fire whose reply is blank but that started background work reports "results will follow" instead of "produced no output".
- **A restart, or a crashed job.** Background jobs do not survive the process, and the escort deliberately delivers nothing for one it cancels at shutdown. So the fire's session records which of its reports are still owed (`BackgroundNotificationState::cron_report_awaited`: added at hand-over, removed when the result arrives or when the escort reports that a job the user stopped has ended). At gateway start, before the router takes traffic, `Router::report_lost_cron_background_work` reads the sessions still owed one (`SessionStore::list_awaiting_cron_reports`) and sends each `AgentMessage::CronBackgroundWorkLost`; the actor un-hides the conversation and posts a framed failure notice, as for a failed fire, and clears the owed reports only once that notice is stored — so a failed post or a crash repeats it at the next start rather than losing it. It runs at start because that is the one moment nothing can be in flight, which is what makes "still awaited" mean "lost", after a clean shutdown and after a crash alike; and only in the gateway, because a one-shot in-process `baybo prompt` runs a router over the same store with no push dispatcher. A job that panics is reported the same way at once (`AgentMessage::BackgroundJobLost`). Two gaps remain, both ending in a notice at the next start rather than silence: a stop or a result whose message cannot reach the parent's mailbox, and a job the user stopped that was still winding down when the process shut down.

A one-shot fire runs no background work: its workspace is private and its actor stops after the fire, so a command or subagent that overruns its window is killed.

### Jobs the runtime owns

`BuiltinCronJob` names the jobs the runtime owns — today only
`Dream` — and each is seeded at boot by
`CronScheduler::ensure_builtin_job` and carries `CronJob::builtin` — a flat
`cron_jobs.builtin` column, never the `data` blob, for the same reason
`pinned` is flat (every blob write reconstructs the row from a caller-held
snapshot, so a bit in the blob is reverted by the next fire's `record_fire`).

A built-in job is an ordinary job in two respects and not in two others. It
pauses, resumes and reschedules like any other — and the way to switch it off
for good is that job's own config switch (`memory.builtin.enabled` for the dream pass). But it **cannot be deleted**
(`CronStore::delete` refuses it structurally; `CronScheduler::delete_job`
refuses it earlier with `CronError::Builtin` so the gateway answers 400 rather
than 500, and both the web and iOS cron lists hide the affordance), and its
**title and prompt cannot be edited** (`update_job` refuses that patch): the
instruction is the runtime's, and it is the only description of what an
unattended, recurring fire may do to the files it can write. Because nothing
can edit it, boot re-asserts
the title and prompt from the binary — otherwise an install would run the
wording it was seeded with forever — while leaving schedule, timezone and
status exactly as the operator left them. Boot reconciliation is
deliberately asymmetric — config **seeds** the schedule but never re-asserts
it, so an operator who paused the job or moved it to another hour is not
overridden by the next restart.

Its fire also takes one detour no other job takes: the router computes a
digest of what happened since the previous fire and **skips the fire
entirely** when that window is empty. See
[`memory-builtin.md`](memory-builtin.md), which also explains why the
previous-fire cursor rides `CronExecution::previous_fire_at` rather than the
job row: the row is advanced before the trigger is dispatched, so it already
holds *this* fire's stamp by the time anything downstream reads it.

## Fires run unattended

A fire's turn (`TurnInputKind::Cron`, and `CronNotification`) — and every
in-process descendant it spawns (`Spawned`) — is unattended by its turn kind
(`TurnInputKind::is_attended`; see [`agent.md`](agent.md)'s approval-gate
wiring). Any tool call with an approval-gated access not already covered by
session approvals is denied by `PolicyDenyGate` instead of parking on a prompt
nobody can answer, and the denial is recorded as a `PolicyDenied` row in the
`human_asks` ledger ([`human-ask.md`](human-ask.md)). MCP tools
declare no approval-gated accesses (the interim rule in
[`todo/mcp-tool-approval.md`](../todo/mcp-tool-approval.md)), so they are
usable in fires exactly as in chat. Nothing about a fire ever seeds
`SessionState::approved_resources`; a user reply in a recurring fire's
conversation or an independently resumed child gets ordinary interactive
approval behavior.

## Design Decisions

### Framing lives in the persisted content, not in a wire envelope

The notification's header (`⏰ Scheduled task "{title}" ran:`) is built by `baybo_context::prompts::cron::frame_cron_notification` and baked into the row that is stored. The other framed rows (user interjections, recalled memory) apply their envelope wire-side, but those are `Role::User` rows the model reads as input. This one is `Role::Assistant` — the model reads it back as something *it already said*, so it must see the same bytes the user saw, or the two would disagree about what was reported. Baking it in also means a boot-time re-delivery reproduces the row exactly, and that the header (not a web-only chip) is what identifies the message on every surface: web, Telegram, the APNs preview, and the model's own context.

The header is **English**, like every other prompt in the tree — the model reads this row back as its own words, and a header fixed in some other language would put words in its mouth it never chose. The *body* is the fire's own reply, so a job whose prompt asks for a Chinese reminder still reports in Chinese, under an English header.

### At-least-once delivery, exactly-once transcript

The router and origin actor access the delivery ledger through `baybo_cron::CronDeliveryLedger`, which shares the scheduler's underlying `CronStore`. The waiter records completion, the actor or router marks delivery resolved, and the ledger selects completed one-shots awaiting delivery for boot replay.

The ledger fields on `CronExecution` (`completed_at` … `notified_at`) make delivery recoverable. `notified_at` records a **resolution**, not merely a success: it is stamped both when the result lands and when it is terminally dropped (no usable origin), so the boot re-drive's scan (`completed_at IS NOT NULL AND notified_at IS NULL`, both projected into indexed columns) converges instead of re-attempting a hopeless delivery on every boot.

At boot, `Router::run` re-drives that scan before any live traffic. The origin actor appends with the source-event key `cron-execution:<execution_id>`; a unique partial index on `(session_id, source_event_id)` claims the key in the same statement as the transcript row. A replay therefore returns the original ordinal without opening another notification turn, appending another row, or dispatching another live message, then stamps `notified_at` so the scan converges.

The former session-row cache (`delivered_cron_executions`) and its append→cache crash window no longer exist. Transcript insertion is exactly-once for a source execution even after compaction because the unique key remains on the historical superseded row. The execution ledger stamp is still a separate write; its replay is safe because it now meets the database constraint rather than a bounded in-memory/session-state cache.

This is a transcript guarantee, not a distributed exactly-once claim. The
notification turn and external channel/push dispatch are not in the same
database transaction as `session_messages`: a crash after the row lands can
leave the durable conversation/unread state intact without completing every
proactive transport. Replaying that execution deliberately converges on the
existing row instead of risking a duplicate push. A transactional outbox would
be required to close that transport-level gap.

Accepted gap: if the process dies after the fire's job reaches a terminal state but before the waiter stamps `completed_at`, the execution is not re-driven. It neighbours the interrupted-execution gap tracked in [`../todo/stuck-cron-job-auto-retry.md`](../todo/stuck-cron-job-auto-retry.md).

### Fallbacks: when there is no conversation to report to

The test for a delivery target is **"can the user open this and read it"**, not "was it started by cron". So a one-shot's delivery is **dropped** (and its ledger resolved) only when the origin genuinely cannot receive it: no `origin_session_id` recorded, the session no longer resolves, or the origin is a **one-shot fire's own workspace** — invisible and unopenable, so a notification there would reach nobody. A *recurring* fire's conversation is a legitimate target: it is listed and replyable, and a job really can be scheduled from inside one.

That last point also fixes where a chained job anchors. A cron fire's tool list is trigger-filtered like any other session's — a one-shot fire, carrying `conversation: false`, is offered neither `report_nothing` nor the background-job tools (`JobList` / `JobStop`) — but `CronCreateTool` leaves `trigger_scope` at the default `Any`, so `CronCreate` runs inside any fire, and a user replying in a recurring fire's conversation can ask for a reminder there. `origin_session` (`baybo-cron::tools`) therefore anchors on the **calling session** in every case except one: a job created inside a *one-shot* fire's workspace inherits that fire's own origin, collapsing the chain onto the real conversation. Anchoring on the workspace would deliver into a session nobody can open; inheriting for a *recurring* conversation would report the result into some other conversation entirely (or, for a job created via the admin API with no origin at all, drop it silently).

### Bind to user_id + channel, not session_id

Sessions are ephemeral (30-min default timeout). A cron job is a long-lived intent that must outlive any single session. Binding to `user_id + channel` provides a stable identity; the Router mints a fresh session per fire (a `cron-`-prefixed UUID id, `TriggerSource::Cron` stamped at creation) and runs a one-shot actor that exits after `CronTrigger` + `ActorStop`. Continuity across fires lives in long-term memory, not in a shared mutable transcript — reusing one session would replay every prior fire's messages and `SessionState` into the next run. (This is why a recurring job opens a *new* conversation per fire rather than appending to one long-lived thread.)

### The visibility marker is on the trigger, not the `hidden` flag

The router sets `CronTrigger::conversation` to `true` for recurring fires and `false` for one-shot workspaces. The flag controls chat visibility independently of the user’s `hidden` setting. The `include_cron=true` filter also shows private workspaces.

### Pre-computed next_trigger_at

Each `CronJob` stores `next_trigger_at` — the next time it should fire. This allows the `CronScheduler` to query `WHERE next_trigger_at <= now` instead of parsing every cron expression on each tick. After each trigger, `next_trigger_at` is recomputed and persisted.

### One-shot lifecycle

Jobs whose `schedule` is `CronSchedule::At { time }` transition to `CronStatus::Executed` after firing — the row is preserved, so the web UI and history queries can still see "this fired and is done", and so an edit can give the job a new moment without minting a new one (see [Editing a job in place](#editing-a-job-in-place)). `next_trigger_at` is cleared and `last_triggered_at` is stamped at the same time. The `list_due` query filter (`status = 'enabled'`) keeps `Executed` jobs from being re-fired by the tick loop. The [recording path](#recording-and-recovery) determines when the status update commits.

### Pause and resume: `status` is the firing switch

`CronStatus` decides whether a job fires, and it is the only thing pause/resume touch. `CronScheduler::disable_job` flips the job to `Disabled` and clears `next_trigger_at`: it keeps its place in every list, and `list_due`'s `status = 'enabled'` filter takes it out of the tick loop. `enable_job` flips it back to `Enabled` and recomputes `next_trigger_at` **from now**.

Recomputing from now is the whole point: the slots that came and went while the job was paused are **not** made up. A daily job paused for a week and resumed today fires once tomorrow — not seven times the instant it comes back. A one-shot whose instant has already passed has nothing left to fire at all, so `enable_job` refuses it with `CronError::InvalidSchedule` rather than enabling a job whose `next_trigger_at` would be `None` forever; the way to give it a fire time again is to edit it, which keeps the job's id and its history.

Three surfaces drive the pair, all over those two scheduler methods: the `CronPause` / `CronResume` tools, `POST /v1/cron/{id}/pause` and `/resume` on the admin API (204; a resume that has no future fire time is the 400), and the pause/resume button the web cron page renders on each row. `CronResume` hands the recomputed `next_trigger_at` back to the model in the job's own timezone, so its reply can say when the job next fires. A fired one-shot (`Executed`) offers neither control: there is no slot left to pause, and its instant has gone, so there is nothing for `enable_job` to compute. Giving it a *new* instant is an edit, not a resume — see [Editing a job in place](#editing-a-job-in-place).

Both reach a job by id, and `get` resolves deleted jobs — so both check `is_deleted` and report a job in the bin as `NotFound` (404), exactly as `trigger_now` does. Resuming a binned job could not put it back on the schedule anyway (`list_due` never sees it), so a success would tell the user — or, through `CronResume`'s reply, the model — that a job is firing again when it never can; and pausing one would overwrite the status `restore_job` promises to bring it back with. `restore_job` is the only way out of the bin.

### Deletion is a recycle bin

`CronJob::deleted_at` (`Option<DateTime<Utc>>`; `None` = live) is the tombstone. `CronStore::delete` stamps it, `CronStore::restore` clears it, and the row itself is never removed — no store method issues a `DELETE FROM cron_jobs`, and no caller asks for one.

The row has to survive because everything the job produced outlives it: its `cron_executions` rows, the conversations its recurring fires opened, and the notifications its one-shots appended into other conversations. The job row is the only thing tying those back to their origin — drop it and a fire's conversation is provenance-less and its execution rows are orphans pointing at a `job_id` that resolves to nothing. `CronStore::get` therefore resolves a deleted job by id **on purpose**: that lookup is what keeps "this conversation came from the scheduled task *Standup reminder*" answerable after the user has thrown the task away.

Deletion is **orthogonal to `status`**. A deleted one-shot that already fired keeps `Executed`; a deleted enabled job keeps `Enabled`. There is no `CronStatus::Deleted` variant: status and deletion are two independent axes, and folding one into the other would make "bring it back exactly as it was" unrepresentable.

**The listing invariant.** Every query that can feed the tick loop or a user-facing list filters `deleted_at IS NULL` **in SQL** — `list_due`, `list_enabled`, `list_by_user`, `list_all`. Never in Rust: a filter applied after the rows come back is one forgotten `.filter()` away from a deleted job firing, and a scheduled task that keeps firing after the user deleted it is the worst outcome this feature has. `list_deleted` is the sole inversion (`deleted_at IS NOT NULL`, most recently deleted first) and it serves the recycle bin alone. The partial index `idx_cron_jobs_live_due` on `(status, next_trigger_at) WHERE deleted_at IS NULL` keeps the tick query indexed.

The one path that fires a job without going through a listing is `CronScheduler::trigger_now`, which reaches it by id — and `get` resolves deleted jobs by design. So `trigger_now` checks `is_deleted` itself and reports a deleted job as `NotFound`: a job in the bin does not fire on demand any more than it fires on schedule.

**Restore recomputes the schedule *before* it un-hides the row.** A job deleted on Monday still carries Monday's `next_trigger_at`; restore it on Thursday and that instant is three days overdue. Publishing the row with that stale slot would fire it on the very next tick — the exact catch-up burst pause/resume refuses to do. So `CronScheduler::restore_job` writes the recomputed schedule **while the row is still in the bin**, then clears `deleted_at` in a second write. The intermediate state — still deleted, already carrying a fresh schedule — is invisible to the tick loop and safe to crash in (the restore is simply retried). What it publishes:

| Status while deleted | Restored as |
|---|---|
| `Enabled`, recurring | `Enabled`, `next_trigger_at` = the next slot **after now**; the slots missed in the bin are not back-filled |
| `Enabled`, one-shot whose instant is still ahead | `Enabled`, firing at that instant |
| `Enabled`, one-shot whose instant passed while deleted | `Disabled`, no trigger — there is nothing left to fire |
| `Disabled` | `Disabled`, no trigger — a paused job comes back paused |
| `Executed` | `Executed` — a one-shot that already ran stays run |

Restoring a job that is not in the bin is a no-op rather than an error, so a double-click on the restore button cannot reschedule a live job.

**A result already computed is still owed; a fire that never ran is not.** Both boot scans walk *executions*, not jobs, and the delete cuts between them:

- **The delivery re-drive** (`list_executions_awaiting_delivery`: `completed_at IS NOT NULL AND notified_at IS NULL`) replays a result the fire already produced. It runs for a deleted job on purpose — swallowing a result the user is waiting on because the task was tidied away in the meantime would be exactly the silent evaporation the delivery ledger exists to prevent. The notification names the job by its snapshotted title, and `get_job` still resolves the row behind it.
- **The pending-execution recovery** (`recover_pending`: `status = Pending`) is not a delivery. A `Pending` row has never been dispatched — nothing has run and there is no result to owe — so re-dispatching it *fires the job*. It therefore checks job liveness the same way `list_due` does, and a job in the bin does not fire: a deleted task firing a fresh conversation on the next restart is precisely what the bin promises will not happen. The orphaned row is retired rather than left `Pending`, so a later restore cannot resurrect the stale fire either.

### Editing a job in place

A job is edited, not replaced. `CronScheduler::update_job(job_id, CronJobPatch)` writes a **partial patch** — `title`, `prompt`, `schedule`, `timezone`, each optional, each left untouched when the patch does not carry it. A patch that sets nothing is `CronError::EmptyUpdate`: there is nothing to write, and reporting success would tell the user their job changed when nothing about it did. It is always a caller bug, so it surfaces as a 400 / `InvalidParams` rather than a no-op.

The job keeps its **id**, and that is the whole point. Its `cron_executions` rows and the conversations its recurring fires opened are bound to that id; a job that is deleted and re-created under a new one leaves them pointing at a row that is now a tombstone in the bin, and the user's "move the reminder to 8am" has silently cut the task's history in half. Editing is the path every surface takes to change a job, and `CronUpdate`'s description says so outright so the model does not reach for delete + create.

`status`, `next_trigger_at` and `last_triggered_at` are **not** in the patch. They are the scheduler's, derived from the schedule and moved by pause/resume — a caller says what the job *is*, never where it sits in the firing schedule.

`validate_action` rejects a blank or whitespace-only prompt on creation or edit of an agent job. Event-only alarms allow an empty prompt and reject preflight configuration.

**Rescheduling recomputes from now, and never back-fills.** Changing `schedule` **or** `timezone` re-arms the job at the first slot strictly after now (a timezone change moves the job on its own: the same expression names a different instant in a different zone). The slots that passed under the old schedule are not made up — the same rule pause/resume and restore already follow, for the same reason: an edit that fires seven times the instant it lands is a worse answer than one that fires tomorrow. A new `At` whose instant has already gone is refused with `CronError::InvalidSchedule`, exactly as `enable_job` refuses one, because arming it would leave a job with no fire time forever.

That refusal comes from `arm_schedule` — **the single gate every entry point that arms a job goes through**, `create_job`, `update_job` and `enable_job` alike, so the three cannot drift on what they accept: a cron expression the parser rejects, a timezone that will not resolve, or a one-shot whose moment has passed.

**Every in-place change is a conditional write.** An edit, a pause and a resume all read a job, change a few fields, and write the **whole** record back — so any of them can be raced by a fire's write-back or by another of them. They therefore share one path, `CronScheduler::edit_in_place`, whose write is `CronStore::save_if_unchanged`: it lands only while the stored row is still the snapshot that was read (same `status`, same `next_trigger_at`, same `updated_at`, still live), and otherwise the change is re-applied to the row as it now stands. An unconditional `save` here is the bug it looks like it isn't: a pause carrying a snapshot read a moment before an edit landed would put the old prompt back — the user is told the edit saved, and it is gone by the next refetch — and would forget a fire that landed in the same window. `updated_at` is what makes the check a real version check: an edit that touches only authored fields moves neither projected column, so two concurrent edits would both match on status and slot and the second would silently overwrite the first.

A fire's write-back is the one write that is *not* a whole-record write, and that is why it is `record_fire` instead: it stamps its four fields onto the row as stored, so an edit that lands mid-fire keeps the prompt the user typed.

**What an edit does to a job's firing state:**

| Status when edited | A patch that leaves the schedule and timezone alone | A patch that moves `schedule` or `timezone` |
|---|---|---|
| `Enabled` | The patched fields are written; `next_trigger_at` does not move | `next_trigger_at` = the first slot after now |
| `Disabled` | The patched fields are written; still paused, still no trigger | Still paused, still **no** trigger — the new schedule is validated, but not armed |
| `Executed` | The patched fields are written; the one-shot stays done | **Re-armed**: `Enabled`, firing at the new schedule's first slot |

**A paused job stays paused.** An edit is not a resume: it keeps `Disabled` and no `next_trigger_at`, and the user restarts it explicitly with `CronResume`. An edit that quietly re-arms a job the user stopped is the same class of bug as a delete that keeps firing. The new schedule is still validated on the way through, even though the paused job is not armed with it — a schedule with no fire time left would be a job that can never be resumed, and the edit is the last chance to say so.

**A fired one-shot can be rescheduled.** `Executed` + a new `At` in the future re-arms the job: status back to `Enabled`, `next_trigger_at` at that instant. This is precisely what "move that reminder to tomorrow" means, and it is why the row is preserved after a one-shot fires — the job comes back with its id, its past runs, and the conversations they opened intact.

**A job in the recycle bin cannot be edited.** `is_deleted` reads as absent, exactly as it does for `enable_job`, `disable_job` and `trigger_now`: `CronError::NotFound` → 404, telling the caller to restore it first. Restoring is the only way out of the bin.

**A recorded fire retains its original target.** An edit changes future fires. An existing execution keeps the target and instructions it captured before the edit.

Three surfaces drive `update_job`: the `CronUpdate` tool, `PATCH /v1/cron/{id}` on the admin API, and the edit modal on the web cron page. All three hand back the **edited job**, not an empty acknowledgement — an edit's outcome cannot be predicted from its request (`next_trigger_at` comes out of cron parsing in the job's timezone, and whether the job re-armed at all depends on the status it was in), so returning it is what saves every caller a refetch and lets the model tell the user when the job actually runs next. The empty patch is a 400, an `At` with no future left is a 400, a binned or unknown id is a 404, and a lost race is a retryable 409 (`CronError::Contended` — nothing changed; send it again).

### Cron expressions are timezone-aware

Each `CronJob` carries an IANA `timezone` field (e.g. `"Asia/Shanghai"`, `"UTC"`). Cron expressions are evaluated **in that timezone**: `0 9 * * *` with `timezone = "Asia/Shanghai"` fires at 09:00 Shanghai time daily, not 09:00 UTC. The scheduler uses `chrono-tz` to convert the current UTC instant into the target zone, asks the `cron` crate for the next match in that zone, and converts the result back to `DateTime<Utc>` for persistence and the storage index. `At { time }` carries an absolute UTC instant and ignores `timezone`. The timezone also dates a recurring fire's conversation title, so a job that fires at 07:30 Shanghai is filed under its own local day.

### Schedule as a typed enum

The `schedule` field is `CronSchedule`, a tagged enum with two variants: `Cron { expr: String }` for recurring jobs and `At { time: DateTime<Utc> }` for one-shot jobs. The variant determines recurrence and which delivery path an agent fire takes. Cron-expression parsing and validation happen at creation time in `CronScheduler`, not at the type level.

### The execution row is the fire's snapshot

`CronExecution` snapshots what actually ran — `target`, `prompt`, `title`, `timezone`, `schedule` — so a job edited or deleted between record and dispatch cannot change what a fire does or how its notification is named. For agent fires, `CronTriggerEvent` is built entirely from the execution (`CronTriggerEvent::for_execution`), which is also why the boot re-drive can rebuild a delivery payload identical to the live one.

### Fire-time framing: a fire is a task, not a user message

A fire is delivered to the model as a *user* turn, so a bare prompt is ambiguous: a job created to "say 你好 in a minute" stores the prompt `你好`, and at fire time the model reads `你好` as the user greeting it and greets back instead of performing the send. Two layers keep the intent unambiguous:

- **At creation**, the `CronCreate` tool (`baybo-cron::tools`) steers the model to write `prompt` as a self-contained, imperative *task instruction* ("Send the user a greeting: 你好") — the fire runs in a fresh session with no memory of the conversation, so every needed detail must be inlined.
- **At fire time**, the agent layer wraps `prompt` via `baybo_context::prompts::cron::frame_cron_prompt` before it reaches the LLM. The framing states that this is a scheduled fire (not a live user message), that the prompt is an instruction to carry out now and report back, and that the `[cron:<job_id>]` routing tag is diagnostic-only and must never surface in the reply. `original_cron_prompt` reverses the framing for operator previews and stays backward-compatible with legacy `[cron:<id>] <prompt>` rows.

### Every job has a title

`CronCreate` requires a `title` — the creating model names the job, having the full conversation in context. It names the conversation a recurring fire opens, heads a one-shot's notification, and labels the job in `baybo cron list` and the admin cron page. Blank titles fall back to a truncated prompt via `CronJob::display_title`, so no surface renders an empty name.

### LLM-invocable cron tools live in baybo-cron

`tools::agent_tools` returns `CronCreateTool`, `CronUpdateTool`, `CronDeleteTool`, `CronPauseTool`, `CronResumeTool`, and `CronListTool` `Tool` implementations (each holding an `Arc<CronScheduler>`), plus `CronReportNothingTool` (holds no scheduler — its only effect is to flip the fire's `NotifySilence` handle, and it is visible only inside a recurring fire; see [A recurring fire can stay silent](#a-recurring-fire-can-stay-silent)). They live in `baybo-cron::tools` — the same pattern as `baybo-skills::tools` — so the cron domain owns its own LLM surface. This is only possible because `CronStore` moved to the `baybo-store` ports crate: the old `baybo-storage → baybo-cron` edge is gone, so `baybo-cron` taking a dependency on `baybo-tools` (for the `Tool` trait) no longer closes the cycle `baybo-cron → baybo-tools → baybo-storage → baybo-cron`. `crates/baybo/src/runtime.rs` registers them into the `ToolRegistry` after the scheduler is constructed.

The three single-job tools (`CronDelete` / `CronPause` / `CronResume`) share one `{ id }` parameter shape — one `JobIdParams`, one schema builder, one progress label — so the only thing that distinguishes them to the model is the description, and each description carries the distinction it has to get right: delete stops the job and leaves the list *but is recoverable from the recycle bin*, pause keeps the job listed and stops it *until resumed*, resume computes the next fire *from now* and cannot revive a one-shot whose moment has passed. Both of the descriptions a model reads when it is about to *replace* a job — delete's, and resume's refusal of a fired one-shot — point it at `CronUpdate` instead, because that is the moment it would otherwise reach for delete + create.

`CronUpdate` takes `{ id }` plus the fields to change, and its description carries the rules the model must keep straight: **edit, do not delete + create** (that mints a new job and throws the old one's history away); a field left out **keeps its current value**, and setting none at all is an error; omitted `permissions` preserves authority while an explicit MCP list replaces it; changing the schedule recomputes the next fire **from now**, with nothing back-filled and a past `at` refused; and a **paused job stays paused**, so `CronResume` is what starts it again. It reports the job's new `next_trigger_at` and MCP operation names, so the model's reply can describe what actually landed rather than echoing its request.

Its schedule arrives the way `CronCreate`'s does — a recurring `schedule` expression or a one-shot `at`, **mutually exclusive**, both omitted meaning "leave the schedule alone" — because the model composes the two tools from the same mental model, and a `CronSchedule` enum on the wire is a shape it fumbles. Two details keep that surface honest: a blank string is read as a field the caller *did not set* (the model reaches for `""` to mean "leave this alone" often enough that taking it literally would rewrite the job with an empty cron expression), and a naive `at` is read **in the zone the job lives in** — the one this call sets, or else the one the job already has — because a wall-clock reminder read as UTC would move by the offset.

Both tool schemas say this at the field itself: when a strict function-calling
layer materializes both `schedule` and `at`, the unused side is `""`. Creation
still requires exactly one non-empty side; update treats two empty sides as no
schedule change.

The bin itself is **not** part of the model's surface. `CronList` returns live jobs only: a paused job appears with `status: disabled`, a deleted one does not appear at all, so the model can neither see nor act on a job the user has removed. Restore is a human affordance — the web cron page's Recycle Bin view and `POST /v1/cron/{id}/restore`.

### Storage decoupling

The `CronStore` trait lives in the `baybo-store` ports crate (its sqlite impl in `baybo-storage`) and operates on the domain types directly — `CronJob` / `CronExecution` / `ExecutionStatus` / `ExecutionCompletion` rather than opaque row shapes. The sqlite implementation in `baybo-storage::sqlite::cron` handles JSON serialization of the `data` column internally and projects the queryable fields into columns: `status` / `next_trigger_at` / `deleted_at` on `cron_jobs` (so the listing invariant above is enforceable in SQL), and `completed_at` / `notified_at` on `cron_executions` (so the boot re-drive's scan is an indexed query rather than a full-table deserialize).

**The `deleted_at` column is the source of truth for recycle-bin state, and only `delete` / `restore` write it.** The `data` blob does not carry a copy at all — `serialize_job` strips it — so the column can never be contradicted by a stale snapshot's idea of it, and `write_deleted_at` touches the column alone (re-serializing the blob there would revert a fire's write-back that landed in between).

The `UNMOVED` SQL predicate checks the live status and slot. The decoded target must also match, even when the revision changed without moving the slot. Whole-record edits and execution inserts additionally check `updated_at`. Schedule advancement stamps only the fields owned by the fire.

- **A fire landing inside an edit's window.** An unconditional `save` would put the pre-fire snapshot back: re-arming a slot that already ran, forgetting `last_triggered_at`, and resetting a one-shot from `Executed` to `Enabled`. The edit therefore writes through `CronStore::save_if_unchanged(job, expected)`, and on refusal reloads and re-applies the patch to the row **as the fire left it** (three attempts, then `CronError::Contended` — the row is intact and the identical request succeeds on retry, which is why it is a 409 and not a 500). Re-applying is also what makes rescheduling a fired one-shot fall out for free: the patch lands on the `Executed` row, so a future `At` re-arms it deliberately rather than by racing.

- **An edit landing inside a scheduled fire's window.** A prompt edit leaves the slot in place. `CronStore::record_fire` reads the current blob inside `BEGIN IMMEDIATE` and applies only the four `CronFire` fields. Manual one-shots use the same update inside the insertion transaction.

A fire owns when it ran and where the schedule goes next. It owns nothing the user typed. And because its write is still `UNMOVED`-conditional, a pause, a delete or a reschedule that lands mid-fire wins outright: the write-back is dropped whole rather than advancing a schedule the user has just replaced. The fire already in flight completes either way — it was legitimately due — only the row's schedule is left as the user's write left it.

A lost schedule write can leave the job’s `last_triggered_at` behind. The execution and its event retain the actual trigger time.

Comparing decoded fields avoids treating an omitted optional field in an older blob as an edit.

## Constraints

- No production dependency on `agent` or `storage`. File-backed tests use `baybo-storage` as a dev-dependency. Depends on `baybo-tools` (for the `Tool` trait the cron tools implement) and `baybo-store` (the `CronStore` contract), so `baybo-cron` is no longer a leaf — it mirrors `baybo-skills`, which also carries its own `tools` module. No cycle: nothing in `baybo-tools`'s dependency graph reaches back to `baybo-cron`.
- Depends on: `baybo-process`, `baybo-security`, `futures`, `iana-time-zone`, `baybo-model`, `baybo-store`, `baybo-tools`, `chrono`, `chrono-tz`, `cron`, `tokio`, `parking_lot`, `serde`, `serde_json`, `uuid`, `async-trait`, `thiserror`, `anyhow`, `tracing`
- `test_support::InMemoryCronStore` (behind the `test-support` feature) backs the scheduler's own tests and the agent layer's delivery tests.

## Collaboration

| Module | Role |
|--------|------|
| `storage` | `SqliteCronStore` implements the `CronStore` trait (from `baybo-store`) against sqlite, over `baybo-model` types; no dependency on `baybo-cron` |
| `tools`   | `baybo-cron::tools` implements the `Tool` trait (`CronCreate` / `CronUpdate` / `CronDelete` / `CronPause` / `CronResume` / `CronList`), bridging `Arc<CronScheduler>` to the registry; `crates/baybo/src/runtime.rs` registers them |
| `agent`   | Re-exports `CronScheduler` / `CronTriggerEvent`; `Router` consumes the event stream, mints the fire session, routes `AgentMessage::CronTrigger`, waits on one-shot fires, and re-drives undelivered results at boot. The origin actor handles `AgentMessage::CronResultReady` |
| `turn`    | `TurnInput::Cron` marks a fire; `TurnInput::CronNotification` marks the (inference-free) delivery of a one-shot's result, whose `Completed { reply_ordinal }` edge drives push |
| `gateway` | Lists conversation-marked cron sessions in the chat list; pushes `Cron` completions for conversations and every `CronNotification`; the admin `/cron` surface lists (`?deleted=true` serves the recycle bin), inspects (live or deleted), creates, edits (`PATCH`, answering with the edited job), pauses, resumes, deletes and restores jobs |
