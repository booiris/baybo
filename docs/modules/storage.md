# storage - Unified Storage Trait and Implementation Layer

## Overview

The `storage` crate is the **sqlite adapter**: it implements every `*Store` trait over a single sqlite backend. The trait *contracts* live in the `baybo-store` ports crate (see [`README.md`](README.md)), not here, and consumers import them from `baybo_store` directly — `baybo-storage` does **not** re-export them. What it exposes is the concrete surface: the `Store` DI bundle, the `sqlite` module, and the `retry` helper. **sqlite** is the sole backend.

Its job is:

- Implement every `*Store` trait from `baybo-store` (`SessionStore`,
  `SessionFolderStore`, `MessageSearchStore`, `TaskStore`, `TurnStore`,
  `TraceStore`, `CostStore`, `SecretStore`, `CronStore`, `BlobStore`,
  `ChannelSessionStore`, `ChannelBotStore`, `ChannelPairingStore`,
  `DeviceStore`, `SkillRiskStore`, `AgentProfileStore`, `ProjectStore`,
  `DeckCardStore`, `WorkStore`, `HumanAskStore`) via sqlite
- Provide [scoped business event readers](#business-event-log) and an append
  operation for SQLite adapters inside their existing write transactions
- Provide `Store` for dependency injection
- Manage database schema initialization

Domain crates depend on `baybo-store` for persistence contracts. The assembly
layer wires in `baybo-storage` and passes each caller the port it needs.
See [dependency constraints](#constraints) for the test-only domain dependencies.

## Design Decisions

### One connection per in-flight operation, one writer per pool

`SqlitePool` (`sqlite/mod.rs`) is a real pool of `rusqlite::Connection`s (`POOL_SIZE = 8`). Stores never hold a connection; they reach the database only through:

```rust
pool.interact("sessions.last_user_messages", move |conn| { … }).await
pool.interact_write("sessions.append_session_message", move |conn| { … }).await
```

which checks a connection out **exclusively for the whole closure** — prepare, step, *and every `row.get()`*.
`interact` is read-only and installs SQLite's `query_only` guard for the
checkout, so a misclassified mutation fails. `interact_write` first joins a
single-permit writer queue shared by every store built from the pool, then
checks out an ordinary connection. Reads retain all eight-way pool parallelism;
writes wait in Tokio instead of racing inside SQLite until `busy_timeout`.

The exclusivity is load-bearing, and the reason is not throughput. A sqlite connection owns an unsynchronised private heap — its lookaside allocator — and the C API's own accessors mutate it: `sqlite3_value_text()` allocates in order to NUL-terminate a TEXT column. **The decode is as much a critical section as the query is**, so a lock around only the statement is a non-fix. Two threads inside one connection corrupt the lookaside free list, and the process dies later in `sqlite3DbMallocRawNN` when something pops the dangling head — far from the code that broke it.

What makes the rule hold is the type system, not vigilance: `rusqlite::Connection` is `Send` but deliberately **not** `Sync`, so `Arc<Connection>` shared across tasks does not compile. `crates/storage/tests/concurrency.rs` is the regression guard; a driver that permits the aliasing fails it with a signal, not an assertion.

Consequences worth knowing:

- **The closure is `'static`.** Bind every parameter as an owned value (`session_id.as_str().to_string()`), and do fallible decoding (serde, chrono) in the outer `anyhow` closure rather than inside a `query_map` row closure, which may only yield `rusqlite::Result`.
- **No `.await` inside a closure.** A method that must await something non-SQL between statements (`sqlite/blob.rs` does, for path locks and filesystem writes) splits into several `interact` calls. That is behaviour-preserving only where the statements were not already one transaction — check before splitting.
- **`busy_timeout` is 5s, not 0.** The writer queue removes contention between
  stores sharing this process. The timeout remains necessary for a different
  process (for example the CLI against a running gateway) or a separately
  opened pool holding the same file. [`retry`](../../crates/storage/src/retry.rs)
  is the second line of defence for CLI operations when that contention
  outlives the timeout.
- **Transactions get exclusivity for free.** A `BEGIN IMMEDIATE` block runs inside one closure on one connection, so another task's statements can no longer land inside it — which they could when every task shared the one handle.

The pool lives in `sqlite/mod.rs`: all eight connections are opened in `build`,
parked in a `Vec` behind a `parking_lot::Mutex`, and handed out one per
connection-semaphore permit, while a second semaphore admits one write closure
at a time. The closure and checkout live on a `spawn_blocking` thread. Three
details are load-bearing. The writer permit is acquired before a connection, so
a queued writer consumes no read capacity. The connection permit is released
only after the handle is back in the pool. And a closure that panics takes its
connection with it rather than returning one that may sit mid-statement —
`PoolInner::take` then opens a replacement.

Owning those lines is also what keeps the `rusqlite` version free to move: a pool crate pinning an older `rusqlite` is what stranded this workspace on SQLite 3.51.1, whose `unixLock` → `unixIsSharingShmNode` → `unixEnterMutex` path takes the process-global `unixBigLock` while holding a file's inode mutex — the exact order sqlite's own comment marks ERROR. One thread closing a database while another opened one deadlocked the pair, across *unrelated* files, and the suite hung roughly one run in fifty. Upstream fixed it in 3.51.3; the workspace `rusqlite = "0.40"` floor (SQLite 3.53.2) is what keeps it fixed.

### Reading SQLite records

SQLite record decoders read named columns while the statement holds the row. Give computed columns a stable SQL alias. An optional lookup returns `None` for a missing record. An existing record whose fields cannot be decoded yields `StorageError::Corrupt { table, key, reason }`. The pool preserves this error up to the store boundary.

Independent records can be read with `RowDecoder::list`. It warns with the table and record key and continues past a damaged record. A broken SQL projection, a failed statement, or a database error still fails the query. Transcript replay, cursor-based history, project scheduling decisions and run recovery use complete reads. An unreadable record there fails the operation so callers cannot advance a cursor or a state transition on partial data. Session lists keep their existing display fallback for an invalid agent binding. Hydrating the same session fails.

### All store traits live in the ports crate

Every `*Store` trait contract lives in `baybo-store`; `baybo-storage` only *implements* them. Most traits trade in plain value types (`baybo-model` domain types, or row/DTO types defined alongside the trait in `baybo-store`). Two of them — `TurnStore` and `TraceStore` — trade in **row DTOs** (`TurnRow`, `StepRow` / `SpanRow` / `SpanEventRow`) with queryable columns and opaque JSON payloads so the trait can sit in the leaf ports crate while the rich `Turn` / `Step` / `Span` types — which carry the state-machine and recorder logic — stay in `baybo-turn` / `baybo-trace`. Those two crates own the `to_row` / `from_row` conversions and convert at the call boundary. `TraceStore::list_unfinished_steps` is the recovery-oriented indexed query: it returns steps that are themselves open or have an open child span, including detached steps under terminal turns. Both traits also expose aggregate queries that answer list-surface questions without shipping `data` blobs: `TraceStore::trace_counts_by_turn` (a turn's step/span counts) and `TurnStore::session_turn_stats` (per-session turn count + latest turn's `status_kind`, one grouped query).

```
sqlite/session.rs         → impl SessionStore                         (trait + ActiveMessageRow / StoredMessage from baybo-store)
sqlite/search.rs          → impl MessageSearchStore                   (trait + SearchHit / TitleHit / SearchScope from baybo-store; also owns the message_fts + session_title_fts DDL)
sqlite/trace.rs           → impl TraceStore                           (trait from baybo-store; rows ↔ Step/Span/SpanEvent via baybo-trace)
sqlite/secret.rs          → impl SecretStore                          (trait from baybo-store; one secrets table shared by minted placeholders, mcp.* creds, and user_env.* user secrets)
sqlite/turn.rs            → impl TurnStore                            (trait from baybo-store; rows ↔ Turn via baybo-turn)
sqlite/cost.rs            → impl CostStore                            (trait from baybo-store)
sqlite/cron.rs            → impl CronStore                            (trait from baybo-store; sqlite adapter handles JSON serialization)
sqlite/skill_risk.rs      → impl SkillRiskStore                       (trait + RiskVerdict / RiskLevel from baybo-store)
sqlite/channel_session.rs → impl ChannelSessionStore                  (trait from baybo-store)
sqlite/channel_bot.rs     → impl ChannelBotStore                      (trait + ChannelBotRow from baybo-store)
sqlite/channel_pairing.rs → impl ChannelPairingStore                  (trait + ChannelPairingRow / PairingStatus from baybo-store)
sqlite/blob.rs            → impl BlobStore                            (trait + BlobMeta from baybo-store)
sqlite/session_folder.rs  → impl SessionFolderStore                   (trait + SessionFolderRow from baybo-store)
sqlite/task.rs            → impl TaskStore                            (trait + TaskPatch from baybo-store)
sqlite/device.rs          → impl DeviceStore                          (trait + DeviceRow / DeviceStatus from baybo-store)
sqlite/event_log.rs       → impl EventReplay and EventSubscription    (scoped ports from baybo_store::event_log)
sqlite/super_agent.rs     → impl WorkStore                           (work_items and transactional Work events)
sqlite/agent_profile.rs   → impl AgentProfileStore                    (trait + AgentProfileRow / AgentProfileUpdate from baybo-store)
sqlite/project.rs         → impl ProjectStore                         (trait + ProjectRow / IssueRow / IssueRunRow / IssueEventRow and their update/new types from baybo-store)
sqlite/deck.rs            → impl DeckCardStore                        (trait + DeckCardRow / DeckSnapshotRow / DeckLayoutEntry / DeckSize from baybo-store; deck_cards + latest-N-pruned deck_snapshots)
sqlite/human_ask.rs       → impl HumanAskStore                      (trait + HumanAskRow from baybo-store; payload/resolution JSON typed by baybo_model::human_ask; rows never deleted)
```

Each file above holds its store's queries, but the table DDL is not colocated: every `CREATE TABLE` lives in `sqlite/mod.rs`'s schema initialization — the single place to read the full set of persisted tables or add a new one. Two tables are deliberately outside it: the FTS5 indexes `message_fts` and `session_title_fts` are owned by `sqlite/search.rs`, which drops and recreates both from `search::rebuild_if_stale` whenever the segmenter fingerprint changes, because `CREATE ... IF NOT EXISTS` cannot migrate a column onto a table that already exists. They are therefore the only tables whose DDL is not `IF NOT EXISTS` and not in `mod.rs` (`session_title_fts` is written by `set_title` / `set_title_if_absent` in the same transaction as the `sessions.title` update); only their fingerprint row's table, `search_meta`, is (see [`search.md`](../search.md)).

`Session`, `User`, `ChannelType`, and `SessionState` live in `baybo-model` so that both `baybo-session` (the `SessionManager` facade) and `baybo-storage` (sqlite impl) can type against them without either crate dragging the other along. The `SessionStore` trait and its row types live in `baybo-store`; current active rows use the narrow `ActiveMessageRow { ordinal, message }`, while historical trace reads use `StoredMessage` with supersede and timestamp metadata. `baybo-storage` implements the trait and `baybo-session` calls it.

The conversation transcript itself is **not** stored on `Session` — it's owned by `baybo_context::ContextManager` while the actor is alive and persisted via the per-message `SessionStore` log: `append_session_message` for ordinary turns, `append_session_message_idempotent` for replayable source events, `apply_session_compaction` for `/compact`, and `load_active_session_message_rows` for cold-start hydration. Rows live in the `session_messages` table (append-only, with a `superseded_by` marker for compactions). The `token_anchor_*` flat columns on `sessions` hold the transcript's derived token anchor — the provider's input-token count for the first `token_anchor_message_count` active rows as of `token_anchor_through_ordinal`, with the model and tool-schema estimate it was measured under — written together by `record_token_anchor` under the same targeted-UPDATE discipline as the cursors below and read back only by `load_token_anchor` (never patched onto `Session`), so a rehydrated actor budgets from the provider's number; NULL costs one re-estimate, nothing more. Large serialized contents may live behind the lossless payload indirection described below; that changes physical representation, never the row's logical transcript value.

Read/unread state is **server-side at session granularity**: a `read_cursor` flat column on `sessions` holds the highest `session_messages.ordinal` a viewer has read. It is advanced max-wins (a lower ordinal is a no-op) by `PUT /v1/chat/sessions/:id/read` via `SessionStore::set_read_cursor` — the same targeted-UPDATE anti-clobber discipline as `hidden` / `last_llm` — and the chat list endpoint derives each row's `unread_count` from it. The web sidebar seeds its badge from that server-computed `unread_count` and bumps it live on `Frame::SessionActivity` pulses (see [channels.md](channels.md)). Cron fires need nothing extra: a recurring fire's conversation and a one-shot's notification are both ordinary rows in an ordinary session, so they accrue unread counts like any other reply.

A second, unrelated cursor sits beside it under the same discipline: `dreamed_through_ordinal` is how far the built-in memory pass has been offered this conversation, advanced max-wins by `SessionStore::set_dreamed_through_ordinal` after a dream fire is dispatched. It is deliberately an ordinal rather than a timestamp — the rows a pass misses are the ones appended *after* it read, which are the agent's own, so no time-and-human-message window can describe them. See [memory-builtin.md](memory-builtin.md).

`SkillRiskStore` is unique in that its data types have no separate domain crate, so those types (`RiskVerdict` / `RiskLevel`) sit next to the trait in `baybo-store` — that keeps `baybo-skills` LLM-free while still letting the assessor crate persist verdicts against an opaque row type. (`CostStore` needs no row DTOs at all: it trades in plain `baybo-model` types — `CostRecord` / `CostSummary` and `MicroUsd`.) `ChannelPairingStore` follows the same pattern as `SkillRiskStore`: its row + status types (`ChannelPairingRow`, `PairingStatus`) live alongside the trait in `baybo-store`, so `baybo-pairing` depends on the ports crate alone rather than owning its own persistence contract.

`SkillRiskStore` persists two kinds of rows:

- `skill_risk_assessments` — finalized `RiskVerdict`s, keyed by `(skill_name, content_hash)`. The content hash's prefix tag distinguishes full-scope from primary-scope verdicts, so one table serves both scopes without an extra column.
- `skill_risk_assessment_jobs` — in-flight full-scope assessments enqueued for the background worker (`AssessmentJob { skill_name, content_hash, source_path, status, attempts, last_error, created_at, updated_at }`, status one of `Pending`/`InProgress`/`Failed`). Written _before_ the channel send so a crash between persist and send is recoverable; `load_pending_jobs()` re-enqueues survivors on startup. `forget(skill)` deletes from both tables so a removed skill doesn't leave orphan work behind.

### Session transcript: the append-only ordinal log

The conversation transcript lives in `session_messages` as a per-session
**append-only log**, never an in-place mutable list. Each row is keyed by
`(session_id, ordinal)`, where `ordinal` is a dense, monotonic, per-session
sequence assigned at append time (`MAX(ordinal) + 1`). Rows are never deleted
or rewritten — this is user-facing core data (see the never-delete rule in the
repo `CLAUDE.md`). Each row carries `role`, `content` (serialized
`ContentBlock`s), `created_at` and `source`. The [message sources](model.md#superagentsession-identity)
include `super_agent_input`, `super_agent_reply` and `work_notification`. SQLite and
`ChatMessage::from_user` use `MessageSource::HUMAN_AUTHORED` for human
prompts, interjections and accepted inputs. `platform_msg_id` is the
client key for send deduplication, optimistic reconciliation and outbox
lookup. `source_event_id` is the nullable idempotency key for replayable
events. `superseded_by` records compaction.

Subscribed sends and outbox recovery look up the newest ordinal for a
client key. The covering index `idx_session_messages_platform_msg_id` on
`(session_id, platform_msg_id, ordinal)` includes only nonempty keys.
The lookup repeats `platform_msg_id <> ''` so SQLite can use the partial
index even when the key is a bound parameter. The index permits duplicates
because compaction may retain a key on both the original row and a copy.
Superseded rows still prove durability.

`source_event_id` is unique per session across the **full** transcript, including
superseded rows. `append_session_message_idempotent` performs the row insert and
key claim in one statement, returning `Inserted { ordinal }` or the original
`Existing { ordinal }`. Cron origin delivery uses a `cron-execution:` key;
background notification prompts, retry cues, and compaction re-anchors use
operation-scoped `background-notification:` keys. Ordinary rows leave the
column `NULL` and are unaffected by the unique partial index.

**The ordinal is the load-bearing primitive.** Because it is stable, dense, and
durable, other subsystems reference a transcript position *by value* (one `i64`)
instead of copying message content:

- trace `LlmCallInputs::Persisted { last_ordinal, .. }` records the slice an LLM
  call saw by ordinal rather than inlining it — keeps span storage constant per
  call instead of cloning a growing prefix every turn. See [trace.md](trace.md).

**Compaction supersedes, it never deletes.** A threshold compaction and
`/compact` both go through `apply_session_compaction(session, new_active)`,
which in one transaction (a) bulk-marks every currently-active row
`superseded_by = <first new ordinal>`, then (b) appends `new_active` at the next
contiguous ordinals, **each stamped `compaction_inserted = 1`**. `new_active` is
the reseeded system prompt + the summary head + the recent turns kept verbatim
and re-injected — all machinery the model needs but the chat view must not show
twice. The pre-compaction rows stay in the table forever (the full transcript is
always recoverable); only their `superseded_by` flips from NULL to the summary's
ordinal.

**Three derived views over the one log:**

- **Active set** — rows where `superseded_by IS NULL`, ordered by `ordinal`:
  the live LLM context (machinery included). Served by
  `load_active_session_message_rows`, with `load_active_session_messages` as its
  value-only projection; a partial index
  `idx_session_messages_active` on `(session_id, ordinal) WHERE superseded_by IS
  NULL` makes it a back-of-index walk, never a full scan. **The context reads
  never filter `compaction_inserted`** — the re-injected turns ARE what the model
  sees.
- **Real conversation (display)** — rows where `compaction_inserted = 0`,
  ordered by `ordinal`: every genuine transcript turn once, machinery elided.
  This is what the chat surfaces render — `load_active_session_messages_tail`
  (scroll-up), `_since` (sync + push preview), and the list previews
  (`last_user_messages` / `active_tails` / `unread_scan`) all carry the
  `compaction_inserted = 0` filter. After a compaction the superseded
  pre-compaction originals stay in this view (so the real turn renders from its
  original, not its re-injected copy); a divider is drawn at each boundary from
  `compaction_boundaries` (the distinct `superseded_by` watermarks, served by the
  partial index `idx_session_messages_superseded`). For a session that never
  compacted, `compaction_inserted = 0` and `superseded_by IS NULL` select the
  same rows, so this is a no-op there.
- **Full history** — every row ever appended, ignoring both columns.

**"Active as of ordinal N"** is the reconstruction that lets a stored ordinal
recover the exact active slice that *was* live when `N` was the head, even after
later compactions supersede those rows:

```
WHERE ordinal <= N AND (superseded_by IS NULL OR superseded_by > N)
```

A row superseded by a *later* compaction (`superseded_by > N`) was still part of
the snapshot at `N`; a row superseded at or before `N` was not. This filter is
what makes the ordinal references above replay-stable across compaction.

**One implementation of that filter.** The common write path takes no
ordinal-bounded snapshot at all: `ContextManager::input_marker_with_suffix`
anchors on `latest_session_ordinal` + `count_active_messages`. When the durable
active set mirrors memory it stores only that head and count. When hydration
repair has quarantined or repositioned a durable tool-result row, it loads the
current active rows and stores the exact in-memory ordinal subset/order instead;
only a message that cannot be mapped to any durable row forces a self-contained
inline copy. The read-side reconstruction over
`load_session_messages_with_supersede` applies the `superseded_by > N` form
above, validates any explicit ordinal projection against that candidate set,
and then emits it in the recorded order. Three anchoring
helpers — `latest_session_ordinal`, `count_active_messages`,
`active_index_of_ordinal` — exist to anchor and validate those references; the
sync/backfill read surface (`load_active_session_messages_tail` / `_since`,
`find_message_ordinal_by_platform_msg_id`) is covered in
[sync-protocol.md](../sync-protocol.md).

**Recovery read — full load today, a deferred bound.** Another consumer of
`load_session_messages_with_supersede` is the post-compaction transcript
recovery read: the compaction summary embeds a virtual `logs/sessions/<id>.jsonl`
path, and a `Read` of it is served by `baybo_agent`'s `SessionTranscriptReader`
(`runtime/virtual_read.rs`) from this full row set — rendered to readable text,
capped at 16 MiB per read. So the load is O(all rows) on every such read: fine
for realistic sessions on a rare path, but unbounded for a pathologically
long-lived one. The deferred optimization is a `LIMIT`-pushdown variant —
`load_session_messages_with_supersede_prefix(session, max_rows)` (`… ORDER BY
ordinal LIMIT ?`, supersede-inclusive) plus threading the read's line window
(`offset + limit`) into the resolver. Because each rendered row is ≥ ~2 lines,
loading `end = offset + limit` rows always covers an `end`-line window, so
`limit: 1` loads ~1 row instead of all. It is intentionally **not done**: the
16 MiB render cap already prevents catastrophic allocation, and even with the
`LIMIT` a high `offset` still loads O(offset) rows (line offsets don't map to row
offsets) and sequential full pagination stays O(N²) without a per-session render
cache — disproportionate for a rare path until real sessions grow large. A true
sqlite row-cursor (`rows.next()` is lazy, stop early) is avoided because the
`dyn SessionStore` boundary would force `Pin<Box<dyn Stream>>` and a pooled
connection would be checked out for the whole render.

### Session planning checklist: the `session_tasks` table

The `Task*` planning checklist (see [`task.md`](task.md)) lives in its own
`session_tasks` table — one row per task, keyed `(session_id, task_id)` with
`REFERENCES sessions(id) ON DELETE CASCADE`, served by `SqliteTaskStore` over the
`TaskStore` trait. It is **not** a `SessionState` field: a live checklist is
mutated on every `TaskUpdate`, concurrently with the full-blob writers on the
`sessions` row (`touch`, the actor's `save`), so a blob `Vec` would lose updates
to that clobber race. A dedicated table gives the same anti-clobber property the
`hidden` / `last_llm` flat columns buy, but at row granularity — each
`TaskUpdate` is `UPDATE … WHERE session_id=? AND task_id=?`, touching only its
own row.

Task rows are removed by `TaskUpdate(status: "deleted")` — a plain single-row
`DELETE` of one task — or reaped by the `sessions` cascade; never a session or
transcript row, so the never-delete-session-data rule is never in tension here. `TaskStore::list` skips
a row whose stored `status` is unrecognized (written by a future variant) rather
than failing the whole call, mirroring the session-blob skip discipline. Task
rows themselves carry no unread/acknowledged state.

### Human-ask ledger: the `human_asks` table

Tool approvals and `AskUser` questions each have a `human_asks` row
written **before** the prompt is shown, served
by `SqliteHumanAskStore` over the `HumanAskStore` trait (see
[`human-ask.md`](human-ask.md)). Columns: `ask_id` (primary key),
`session_id`, `channel` (the queue a pending row reloads into after a
restart), `tool_call_id` (the blocked `tool_use`; not unique), `kind` and
`phase` (`AskKind` / `AskPhase::as_str()`), `request` (`AskRequest` JSON),
and three µs timestamps plus the `resolution` JSON. A row is *pending* while
`resolved_at` is NULL, *resolved* once decided, *applied* once a turn
consumed the decision; the partial index `idx_human_asks_unapplied` on
`(session_id, created_at) WHERE applied_at IS NULL` serves the
`list_unapplied*` reads.

`create` is `INSERT … ON CONFLICT(ask_id) DO NOTHING`; `resolve` and
`mark_applied` are single-statement claim `UPDATE`s guarded by
`resolved_at IS NULL` / `applied_at IS NULL` and return whether this caller
won, so a BUSY re-run is idempotent and two claimers have exactly one winner.
Unapplied lists warn and skip a row whose kind, phase or JSON this build cannot read. Looking up that ask by ID returns a corruption error.

**Rows are never deleted.** There is no `HumanAskStore::delete` and no janitor
sweep: resolved rows are the audit ledger of who answered what, when, and how.
`session_id REFERENCES sessions(id) ON DELETE CASCADE` is enforced (the
bundled sqlite builds with foreign keys on), so a row needs its session row to
exist first; sessions themselves are never deleted, so the cascade does not
fire in practice.

### Single backend: sqlite

All store implementations are rusqlite over a file-backed SQLite database, and there is no separate in-memory backend. `Store::open(path)` opens (or creates) that file (creating parent directories if missing). There is **one** way to open a pool and tests use it too — a temp-dir path — rather than a test-only in-memory mode: a store with no on-disk home reports `StoreIdentity::Ephemeral`, which tells cross-process coordination there is no peer to synchronise with, and that is a silent footgun to leave reachable from production code. rusqlite is synchronous, so a `SqlitePool` handle is how async callers reach it at all; the mechanics of that — eight connections, one checked out exclusively per closure on a `spawn_blocking` thread, and what that makes load-bearing — are above under *One connection per in-flight operation*.

The database file path is not a user-facing config knob. Bootstrap composes it from the project root via `boot::storage_db_path()` — storage always lives at `<workspace.path>/state/storage.db`. Operators pick the project root; the storage layout underneath it is fixed by convention.

Fresh databases set `PRAGMA page_size = 16384` before entering WAL mode so 1–4 KiB compressed payloads pack multiple rows per leaf page instead of stranding ~24% of every 4 KiB page as unused slack. Opening an existing file leaves its page size unchanged.

### The database file is owner-only, and that is load-bearing

`SqlitePool::open` creates the database at `0o600` and re-asserts that mode on
the file **and its `-wal` / `-shm` sidecars** on every open (`DB_FILE_MODE`).
The sidecars matter as much as the main file: they carry the same rows, and
sqlite creates them itself with whatever mode the main file has.

This is not hygiene. One database holds every conversation transcript, the
encrypted secret vault (`secrets`), plaintext device bearer tokens
(`devices.auth_token`), blob read tokens and channel pairing codes. Threat-model
notes in other modules — see `baybo-gateway`'s channel auth, which skips
kernel-level peer-credential checks — argue explicitly from "another UID cannot
read this file". Left to the umask it would be `0644` on a default system, and
those arguments would silently stop holding. Re-asserting on open (rather than
only at creation) is what repairs databases that predate the rule.

Anything that opens a second sqlite file in the workspace must do the same.

### One struct per trait

Each domain has an independent Store implementation (`SqliteSessionStore`, `SqliteCostStore`, etc.). All share one `SqlitePool` while preserving domain isolation. No giant struct implementing every interface.

`cost_records.reasoning_effort` is nullable: in-process calls copy `ChatRequest::reasoning_effort`, while requests without the setting and external-agent accounting remain `NULL`. Analytics groups the column directly in SQL; no inference from current session or LLM config is valid because either may have changed since the call.

### Store solves initialization, not abstraction

At startup: `Store::open(path)` creates a `SqlitePool` and wires all store implementations. The `agent` layer injects individual stores into corresponding managers.

### Each Store manages its own queries

Table schemas are created centrally in `SqlitePool::init_db()`, but each Store struct owns its own query logic. No cross-domain aggregate tables.

### JSON field strategy

Each session is assembled from one row. Its identity, channel, lineage,
trigger tag, timestamps, chat settings and agent binding live in SQL columns.
`sessions.data` holds the user, the trigger's variant fields and the remaining
actor state. The user’s channel and the session’s routing channel are distinct.
The `trigger.project_id`, `trigger.conversation` and `state.cron_report_awaited`
paths serve board queries, search visibility and cron recovery. The writer
borrows the trigger fields while serializing the session. On read,
`trigger_kind` selects the typed fields to decode directly inside the session
JSON. The model owns both `CronTrigger` and `IssueTrigger`, including defaults
and optional fields. A user trigger has an empty object. Spawned sessions inherit the root
trigger, so `spawned` is valid only as a turn origin.

`created_at` and `last_active` keep their indexed microsecond values.
`created_subus_ns` and `last_active_subus_ns` retain the remaining nanoseconds.
Touch updates only the two activity columns. Saving an existing actor leaves
the binding, chat settings, read and dream cursors and token anchor untouched.
The split layout is the schema baseline. Convert databases with full session
snapshots offline before starting this version. Keep the old executable and
database together for rollback.

The [Turn row format](turn.md#row-format) keeps identity, origin, input and
status tags, and timestamps in columns. `turns.data` holds just the input
fields. Status details, final output and emitted span IDs have separate
columns. Header reads query `turns` directly without joining payloads.
The indexed time columns retain their Unix microsecond units.
`created_subus_ns`, `started_subus_ns` and `ended_subus_ns` store only the
remaining 0–999 nanoseconds so that a recovered turn can end at the exact
instant recorded by its last trace. The split layout with `origin NOT NULL`
is the schema baseline. Databases containing full Turn snapshots must be
converted before running this version.

Fields difficult to fully structure (`SessionState.extra`, `Turn.input` / `Turn.final_result`) are stored as JSON. The trace stack stores the entire entity as a JSON `data` blob; queryable fields (`turn_id`, `step_id`, `started_at`, `ended_at`) surface as `GENERATED ALWAYS AS (json_extract(...)) VIRTUAL` columns SQLite keeps in lockstep with `data` automatically — no two-side write contract for the storage layer to enforce. The security requirement still applies: values must already be sanitized before persistence.

For manual and scheduled fires, `CronStore::record_execution_if_job_unchanged`
checks the job's lifecycle, slot, target and `updated_at` against the snapshot.
The execution, event and optional `CronFire` supplied by `baybo-cron` share
one immediate transaction. With `None`, the job stays untouched even if the
execution time differs from the planned slot. A stale snapshot writes nothing.

### Large JSON payloads use online zstd storage

Every owner write evaluates its serialized value immediately. Values smaller
than 1 KiB stay inline. For a larger value, zstd level 3 is used only when the
compressed bytes are smaller; the canonical bytes are inserted once into
`content_payloads`, keyed by the raw 32-byte SHA-256 `BLOB` digest, while the
owner stores that 32-byte digest and a tiny valid-JSON projection. Exact repeats
deduplicate, while unique tool text still benefits from compression. The payload
and owner writes share one SQLite transaction, so neither side can become
durable without the other.

This covers `session_messages.content`, `turns.data`, `turns.final_result`, `steps.data`, `spans.data`,
`span_events.data`, and `llm_tool_sets.data`. There is no age cutoff or tier
transition: new large values use this representation from their first write.

The projection is `[]`/`{}` unless SQLite needs fields for generated columns;
step/span rows retain `turn_id`/`step_id` and lifecycle timestamps. Payload
reads use the corresponding `*_read` view. It returns inline TEXT or
the referenced zstd BLOB, and `payload::read_text` restores the original bytes
before serde sees them. Message search keeps indexing prose at append time and
also reads result rows through `session_messages_read`, so payload backing does
not change recall or returned content.

Owner-table triggers maintain `content_payloads.ref_count` in the same
transaction as every insert/update/delete. Turn inputs retain the original
trigger names. The `turns_result` triggers track `result_payload_hash`
independently so completing a turn preserves the input reference.
Updating a payload-backed mutable
turn, step, span, or event atomically swaps its reference and releases the
previous body immediately. The payload row is representation data, not
user-facing history: deleting it at reference count zero does not delete a
session, message, turn, step, or span.

### Schema baseline and migrations

Before starting a new binary on an older workspace, check the
[session and turn row layouts](#json-field-strategy). Convert full snapshots
offline and verify the remaining requirements below.

Existing databases need the five `sessions.token_anchor_*` columns and 32-byte
binary payload hashes in `content_payloads` and all owner references. Opening
a database no longer converts text hashes, repacks files or drops retired objects.

Before upgrading an older deployment, back up the database. Both approval
event variants in `issue_events.body` require `ask_id`. Rename `call_id` without
changing its value and fill missing resolved-event `resolution` with `answered`.
Comments still omit empty attachments. Cron jobs require a title and timezone.
An empty title preserves the prompt preview. Use `UTC` for jobs that predate
timezones and `false` for fire sessions that predate `trigger.conversation`.
Store explicit project rules, blob read tokens, deck sizes and cost reasons.

Cron jobs and executions require an explicit [target](model.md#cron-targets).
For a database that only ever held ordinary Cron jobs, stop old writers
and back up the database. Set the top-level `target` to `{"kind":"agent_v1"}`
where it is missing in `cron_jobs.data` and `cron_executions.data`, including
recycled jobs and historical executions. Verify every row before upgrading.
For any database with experimental alarms, preserve each original work ID
and revision. Never infer an execution's target from the current job.

Issue run Turn inputs require `briefed_at`. Before switching binaries, stop
old writers and back up the database. For settled runs whose original brief
time was never recorded, use the Turn creation time as an approximation.
Update both inline and payload-backed inputs, preserving sub-microsecond
precision. Old readers reject the added field.

Keep the current schema in the table definitions in `init_db`. Check which
layouts have shipped before introducing a migration. Test any required
transactional conversion against the deployed layout. Include serialized
field names and enum tags when reviewing changes to stored data.

### Transaction boundaries

Use transactions wherever a multi-statement write must be atomic. Session rows
and transcripts are user-facing core data and are outside the deletable-table
model entirely: there is no `SessionStore::delete` method and no production
`DELETE FROM sessions`. The chat delete affordance writes `hidden = true`;
idle cleanup only reaps the in-memory actor.

The primary key on `turns.id` arbitrates first delivery. `TurnStore::create`
reports `StorageError::Conflict` for duplicates. `TurnStore::transition`
updates by ID and expected `status_kind`. It returns
`false` for a lost race or `NotFound` for a missing row. A rejected insert
or stale update rolls back the associated payload write. The Turn domain
validates immutable inputs, interprets the winning row and publishes
lifecycle notifications after commit.

Project execution recovery uses `TurnStore::list_by_session_for_recovery`.
SQLite uses `RowDecoder::complete` so a damaged Turn cannot disappear and
authorize another execution. Display lists retain their tolerant decoder.
Turn owns input decoding and exact run matching.

Operator comments may carry `issue_events.client_msg_id`, a canonical UUID and
NULL on every non-client event. A partial unique index on
`(issue_id, client_msg_id) WHERE client_msg_id IS NOT NULL` is the durable idempotency
claim. `append_event_idempotent` inserts and, on a conflicting claim, reads the
original row in the same transaction; callers receive `Inserted` versus
`Existing`. Client-keyed inserts also write
`comment_consequences_applied = 0`; the project manager marks it 1 after the
comment's uncancel / mention / wake consequences finish. Non-client events are
complete at insertion and store 1.

### Super Agent work

Worker roots use the existing session trigger discriminator and a typed
`work_id` in the trigger payload. A Worker upsert can update state only for the
same owner, trigger, channel, agent, root and lineage. This lets a spawned
child persist its backend and profile without opening a Chat takeover path.
Both dream candidate scans exclude the whole Worker tree. Title and message
[search](../search.md#scope) apply `SearchScope::include_workers` to the inherited
trigger before limiting each result set. Turns use existing input and result
storage, including payload offloading.

Each `work_items` row requires `grant_owner`, `grant_profile`, `grant_channel`,
`grant_workspace`, `grant_basis` and `grant_access`. The row holds both
the authority frozen at Work creation and the current attempt's retry evidence.
The nullable `effect_turn` marks the latest attempt to cross an effectful
adapter boundary. A conditional write requires that exact Running Turn.
A crash after marking and before execution therefore requires verification
too. Ending an attempt compares both the Work version and this marker,
using `effect_turn IS :effect_turn` so the initial null also participates.
An intervening first effect makes the settlement stale and leaves the event
log untouched. This field holds current retry evidence and adds no attempt history.

A `VerifyEffects` decision retains the Turn requiring verification. Wake
clears the outstanding marker atomically with the answer and can narrow
`grant_access` from `Inherit` to `ReadOnly`. Cancelling a waiting verification
or stopping the active marked attempt retains the marker for the public
warning. Older attempts cannot flag a later unrelated cancellation.

[`SqliteWorkStore`](../../crates/storage/src/sqlite/super_agent.rs) implements
[`WorkStore`](../../crates/store/src/work.rs) for [Super Agent](super-agent.md).
`work_items` is a strict table keyed by `(scope, work_id)`. All current
fields have fixed shapes and use ordinary columns. The
[row codec](../../crates/storage/src/sqlite/super_agent/columns.rs) reconstructs
the typed spec and state without parsing JSON.

The scheduler restarts candidate scans from the beginning and persists no
cursor. A page counts only decodable canonical Work IDs, so a damaged key
cannot end a scan early or move its exclusive cursor backwards. Skipped
rows stay in the table and retain any active reservation. Snapshot reads,
claim reconstruction and settlement still require complete evidence.

| Purpose | Columns |
| --- | --- |
| Concurrency and progress | `version`, `input_seq`, `consumed_seq` |
| Commitment and delivery | `goal_event_id`, `required`, `super_agent_session_id`, `session_id`, `notify` |
| Agent binding | `grant_owner`, `grant_profile`, `grant_channel`, `grant_workspace`, `grant_basis`, `grant_access` |
| Grant | `grant_revision`, `grant_expires_at`, `grant_expires_subus_ns`, `grant_project_run`, `grant_private_draft` |
| Limits and usage | `attempt_limit`, `calls_per_attempt`, `retry_limit`, `remaining`, `retries` |
| Scheduling and active claim | `state`, `retry_at`, `attempt_id`, `turn_id`, `through_seq`, `effect_turn` |
| Waiting and settlement | `wait_run_id`, `question_id`, `question`, `result_turn_id`, `failure_reason` |

The grant revision is a decimal string to preserve the full unsigned 64-bit
range. The expiry uses Unix microseconds plus a nanosecond remainder so a
reloaded grant compares exactly with the original. The due index uses
`(scope, state, retry_at)`. A unique partial index covers active
`(scope, attempt_id)` pairs. Checks enforce the fields allowed in each state,
the active input range and the budget bounds.

A versioned update and all event appends share one immediate transaction.
Claims check due time and count outstanding reservations in scope while
holding the writer lock. Running and Stopping retain the active ID. Ending
an attempt checks the attempt and Turn IDs and both ends of the input range.
An ordinary addition updates only `version` and `input_seq`. A wake also
clears the waiting fields and sets the next due time. A concurrent addition changes the version,
so Super Agent rereads before settling. The log's unique producer key deduplicates
each source per item. The subject index supplies the frozen assignment range.
Preserve the log for pending inputs, original decisions and deduplication.
No attempt history, input list or delivery queue is copied into separate tables.

An execution denial uses the existing `Failed` state and `Permission`
failure code. The same transaction appends `WorkExecutionDenied` v1,
`WorkStateChanged` and `NotificationRequested`. For a running claim,
`AttemptEnded` precedes the denial. A queued denial compares the version
and creates no attempt. Loading a permission failure looks up the scoped
`denied:<work_id>:<version>` fact to recover `Revoked` or `Expired` and any
attempt requiring verification. The same lookup applies to a single Work,
the owner list and the assignments for a receipt. A missing denial fact
fails the read. Temporary unavailability
leaves the Work state and notification history untouched.

`WorkStore::latest_answer` reads the latest `WaitingUser` decision before
the supplied Work version, follows its cause to the ended attempt and loads
the corresponding claim by key. The first scoped assignment for that item
after the decision is the answer because no other input can leave
`WaitingUser`. Both ordered queries use the subject index and return at most
one row each. Later additions and later decisions cannot replace that answer
for the original version. Super Agent compares the claim's upper bound with
the consumed position to identify [pending verification](super-agent.md#decisions-and-recovery).
This uses existing version 1 events and needs no schema change or backfill.

### Owner inputs and Blob quota

[Owner intake](super-agent.md#owner-intake) uses the existing
`blobs`, `event_log`, `session_messages` and `work_items` tables.

[The adapter](../../crates/storage/src/sqlite/super_agent/intake.rs)
checks the producer key before staging and again under the acceptance writer
lock. A winner already in the log returns its original typed fact for request
comparison. A retry never proposes a fresh timestamp or Blob reference to
`append_in_tx` for an existing key.

Each staged write gets a random material UUID. Its exact uploader identity
includes the owner event scope, material UUID and proposed receipt ID.
Quota checks and usage reports match the scope prefix and the fixed byte
length of the UUID and receipt suffix. This keeps scopes such as `a` and
`a:b` separate. An immediate transaction reserves a normal Blob metadata
row against both count and byte limits.

The shared Blob writer flushes pending writes and syncs the temporary
file outside the transaction. It atomically replaces the digest path,
repairing any damaged copy before acceptance. A write, flush, sync or
rename error prevents acceptance. Metadata and the token-bearing Blob ID
stay in the adapter. Reads require one matching metadata row, a valid token,
nonempty UTF-8 and a matching digest. Physical files can be shared by
several capabilities for the same content.

After staging, an immediate transaction rechecks the UUID and commits
`SuperAgentInputAccepted` alone. Its event ID is the receipt ID. The
[session writer](#superagentsession-delivery-evidence) appends the user
row with this `source_event_id`. A pending page joins scoped acceptance
events to user rows in the bound session and excludes decisions before
applying the limit. Each pass can recover a late echo regardless of the
session consumer's checkpoint.

A separate immediate transaction verifies the receipt and user ordinal,
checks open Work capacity, applies versioned changes and publishes
`WorkInputAssigned` facts in action order. The final `SuperAgentInputDecided`
v2 fact records the ordinal and disposition. A routing origin carries the
winning Turn ID, attempt and either ordered excerpt references or reply
evidence. A confirmed stop includes the exact Work, version and displayed
prompt event. The writer checks the terminal routing Turn. For a stop,
it also checks the version and preceding prompt, applies the cancellation
or transition to `Stopping` and publishes `WorkStateChanged` under the same
lock. Existing Turn payloads hold the validated output. No owner text enters
the Event Log. The scoped producer key admits one decision per receipt. A
stale write or failed append rolls back the decision and all changes.
Assignments and the decision reference the receipt as their cause.
`idx_event_log_cause` on `(scope, cause_id, seq)` locates the assignments.
One read transaction loads the decision, assignments and current Work rows.
Missing or inconsistent links fail the read.

A failed file write, interrupted request or losing race may leave reserved
metadata without a receipt. `Intake::material_usage` compares the indexed
uploader range with accepted references to report total and unreferenced
object counts and bytes, including in-flight writes. The default quota is
100,000 objects and 512 MiB per scope including those reservations. There
is no automatic deletion. A missing reference during a scan alone cannot
prove the object is safe to reclaim.

The Work overview uses the scoped primary key with an exclusive Work ID
cursor and checks the stored owner, destination and channel before limiting.
It includes waiting, stopping and terminal items. Execution scans retain
their own due and active filters.

### SuperAgentSession delivery evidence

`work_items.super_agent_session_id` identifies the owner's conversation.
`work_items.session_id` identifies the Worker. The `NotificationRequested`
v1 payload carries the same `super_agent_session_id` as the Work.

The Actor uses the acceptance event ID for a user row, the decision event ID
for a direct assistant reply and the notification event ID for a Work report. The unique per-session source key preserves
the ordinal across retries. The [inbox](super-agent.md#superagentsession-inbox)
uses an independent Event Log checkpoint. Root creation leaves a conflicting row
untouched. A save against an existing fixed binding verifies its identity
inside the write transaction and updates only state and activity. The
new message sources use the existing text column.
Ordinary user and interjection appends, unverified idempotent writes and
Chat control events are rejected. Internal AgentLoop rows and compaction
use the regular store paths. A superseded original still owns its source
key, so retries recover the same display ordinal after compaction.

[The checked append](../../crates/storage/src/sqlite/session/super_agent_session.rs)
runs inside the same immediate transaction as ordinal assignment. It
validates the stored binding, scoped source, message provenance and role.
For owner inputs it decodes the original scoped `SuperAgentInputAccepted`
event and verifies the receipt ID, owner, session and exact client key.
The caller cannot select a producer, kind or schema version.
For decision replies it checks the receipt's user ordinal and the selected
body digest. A guarded reply also permits a fixed denial notice. The first
append of a stop prompt commits a `StopPromptDelivered` v1 fact with the
decision as its cause and the receipt, decision ID and ordinal as evidence.
A confirmation requires this fact to precede its acceptance in log order
and the prompt to be the last original source before its user row. A
delayed user echo alone cannot establish that order. Stop acknowledgements
require the matching terminal Work state and its bound
response digest. The inbox can look ahead using `pending_after` while a
gap pins the checkpoint. Acknowledgement still requires the next scoped
event. Reopening the database retries from that durable checkpoint.
For notifications it verifies the original v1 request and checks the live
Work version, destination, owner and channel under the writer lock. A
concurrent answer or stop forces a fresh domain decision. Only a new row
updates activity. SuperAgentSession messages stay out of Chat search.

`NotificationSuppressed` v1 records the original request as its cause
and stores the Work ID, requested version and reason. Its deduplication
key uses the source event ID. Suppression checks for a prior message in
the same transaction. The reverse check happens before append. For history,
one page query follows the source to the original state decision and
`AttemptEnded` fact. The WaitingUser attempt ID remains the question
reference even after an answer clears current state.
For a current material or clarification question, the Work store resolves
the original `AttemptClaimed` by scope, Work and question ID. The domain
reads the sanitized body from the matching settled Turn. Question text
stays out of the business log and Work columns.

### Business event log

The shared log records facts that need ordered recovery or independent readers.
The domain owns its current state, authorization and conditional writes.
[Project settlement](project.md#observing-a-run) is the first production
producer. The conditional ledger update, timeline entry and event share
one transaction. Existing settlements are not backfilled.
[Cron execution recording](cron.md#durable-handoff-to-super-agent) publishes
`CronExecutionRecorded` v1 in the conditional insert transaction. Existing
executions have no event backfill. The `cron_jobs.data` and `cron_executions.data`
columns store the model snapshots directly. The [rollout constraints](cron.md#rollout-and-rollback)
apply before enabling registration or rolling back.

The Super Agent adapter publishes Work events with each transition.
[Gateway dispatch](super-agent.md#gateway-scheduling) scans current rows and
uses the same Turn IDs and log references for recovery. It has no separate
queue or consumer checkpoint. Turn child enumeration uses strict decoding
so a damaged child cannot disappear from the Work exit check.

On a fresh database or one that meets the [SQLite baseline](#schema-baseline-and-migrations),
`init_db` creates the two tables with `CREATE TABLE IF NOT EXISTS`. This adds
no columns to existing tables and leaves session rows and transcripts intact.
Older layouts still require the offline preparation described in the baseline.

Each [`EventFact<E>`](../../crates/model/src/event_log.rs) carries a scope,
deduplication key, occurrence time, optional cause ID and a domain payload
of type `E`. Mixed pages contain `LoggedEvent` rows. Consumers select a type
when they decode each row.

`event_log.seq` orders committed events within one workspace database. Start
at zero and use the returned positions. Other scopes and duplicate inserts
can leave gaps. Neither `occurred_at` (Unix µs) nor the ULID `event_id` orders
the feed. Use the ID for causes and downstream idempotency. The scope and
subject indexes support ordered scans. Update and delete triggers guard
history. `event_checkpoints` stores the independent acknowledgement of each
`(scope, consumer, subscription_version)`. Facts alone cannot tell which
readers processed them.

#### Declaring an event

Implement [`baybo_store::event_log::Event`](../../crates/store/src/event_log.rs)
on the domain's serializable payload. Choose a stable `PRODUCER`, `KIND`
and positive `VERSION`. Each triple must identify one schema. Use the same
typed subject function in `Event::subject` and in replay queries. For example,
the [test producer](../../crates/storage/src/sqlite/event_log/tests.rs) defines
`DocumentReviewed` locally and uses the default Serde JSON encoding. No global
registration is required.

| Domain contracts | Event types | Subject function |
| --- | --- | --- |
| [`project`](../../crates/store/src/project.rs) | `IssueRunSettled` | `issue_run_subject(&run_id)` |
| [`work`](../../crates/store/src/work.rs) | `WorkInputAssigned`, `AttemptClaimed`, `AttemptEnded`, `WorkCompleted`, `WorkExecutionDenied`, `WorkStateChanged`, `NotificationRequested` | `work_subject(&work_id)` |
| [`cron`](../../crates/store/src/cron.rs) | `CronExecutionRecorded` | `cron_job_subject(&job_id)` |

Each module uses `domain_events!` to generate its payload structs and
`Event` implementations. The struct name is the indexed kind. SQLite stores
the producer, kind and version in columns. The JSON payload contains only
the event fields. For example, `WorkCompleted` stores `work_id` and
`result_version`.

#### Publishing inside a domain write

In a sibling SQLite adapter use
[`super::event_log::append_in_tx`](../../crates/storage/src/sqlite/event_log.rs).
The signature is internal to `sqlite`.

```rust
pub(super) fn append_in_tx<E: baybo_store::event_log::Event + PartialEq>(
    tx: &rusqlite::Transaction<'_>,
    proposed_id: baybo_model::EventId,
    fact: &baybo_model::event_log::EventFact<E>,
) -> anyhow::Result<baybo_model::event_log::EventRef>
```

[Project](../../crates/storage/src/sqlite/project.rs) constructs a settlement with the ID of the timeline
entry written in the same transaction. Obtain a terminal `IssueRunOutcome`
from `RunStatus::outcome()`. Held, queued and running statuses have no outcome.

```rust
use baybo_model::event_log::EventFact;
use baybo_store::project::IssueRunSettled;

let fact = EventFact {
    scope,
    dedup_key: run_id.to_string(),
    cause: None,
    occurred_at,
    event: IssueRunSettled {
        project_id, issue_id, run_id, timeline_id, outcome,
    },
};
```

1. Fix the proposed ID, deduplication key, occurrence time and inputs before
   `interact_write`, which may retry on BUSY. Use one key per logical fact
   across all kinds from that producer. Keep credentials, read tokens,
   transcripts, prompts, tool output and trace data out of events.
   Use scoped references and recheck access when resolving them.
2. Win the domain condition inside the transaction. If it loses, publish
   nothing. On success use `let saved = super::event_log::append_in_tx(&tx, id, &fact)?;`
   alongside the other domain writes. Propagate any error so the entire
   transaction rolls back. Append verifies that decoding the encoded payload
   reproduces the same value and subject before insertion. Include every
   persisted field in equality. Only the caller commits. A wake can follow commit.
3. The unique key is `(scope, producer, dedup_key)`. Repeating the same fact
   returns the original ID and position even with a fresh proposed ID. Use
   `saved.id` for dependent events. A different kind, schema version, subject,
   cause, time at µs precision or typed value yields `StorageError::Conflict`.
   An unreadable payload on the same key also conflicts.
   Reuse the original time on retries. The domain condition remains responsible
   for preventing duplicate domain effects.

The [Super Agent adapter](../../crates/storage/src/sqlite/super_agent.rs) uses this
operation for each transition. The test producer `decide` shows a conditional update,
append and a fallible follow-up write. Run
`cargo nextest run -p baybo-storage sqlite::event_log` for the file-backed examples.

#### Reading and acknowledging

`Store::open` wires [`SqliteEventLog`](../../crates/storage/src/sqlite/event_log.rs)
into `store.events` using the same connection pool and writer queue as the
domain adapters. Assembly must check access and bind the authorized scope before
handing each consumer its [`EventReplay` or `EventSubscription` port](../../crates/store/src/event_log.rs).
Each reader retains its own handle to the shared pool.
Both readers return all producers and event kinds in that scope. Subject and
kind filters select facts within it and confer no authority.

`store.events.subscribe(scope, consumer, version)` binds a live reader.
Use a nonempty consumer and positive subscription version. A new key starts
at zero. To activate a live rule later, persist the activation boundary in
the owning domain and explicitly filter earlier facts. Recheck current
permissions and domain state before acting.

`pending(limit)` returns the checkpoint and a page from one read snapshot.
Visit every record in order. `LoggedEvent::decode::<E>()` checks the producer and kind
before checking the version or parsing JSON. It returns `Ok(None)` for unrelated
records, including unknown kinds. A match returns `Ok(Some(event))` with type `E`.
For example, a projection interested only in settled runs can use

```rust
use baybo_store::project::IssueRunSettled;

if let Some(event) = row.decode::<IssueRunSettled>()? {
    projection.record(row.reference.id, event.run_id, event.outcome).await?;
}
```

An unsupported version, malformed payload or disagreement between the payload
and indexed subject returns an error keyed by position. Stop there
and leave that record pending. Other subscriptions can continue. Damage to
common metadata such as the event ID fails the page read.

After each deliberate skip or durable effect, call
`acknowledge(expected, row.reference.position)`, starting with the page's
checkpoint. A single immediate transaction checks the old position and
accepts only the next event in scope. On success use its position as the next
expected value. On false reload the page. Recovery is at least once, so
deduplicate effects by event ID and destination before acknowledging.
A volatile mailbox send cannot satisfy that contract.

#### Read-only replay by subject

`store.events.replay(scope)` binds a separate query-only port. Capture the
scoped head once to exclude later writes. Omit the subject filter with
`None` to read the whole scope. Both ports require a page size from 1 through
`MAX_EVENT_PAGE`. History reads apply the exact subject pair before limiting,
order by ascending position in `(after, through]` and end on an empty page.

```rust
use baybo_model::event_log::EventPosition;
use baybo_store::project::issue_run_subject;

let history = store.events.replay(authorized_scope);
let subject = issue_run_subject(&run_id);
let through = history.head().await?;
let mut after = EventPosition::default();
loop {
    let page = history.read(after, through, Some(&subject), 64).await?;
    let Some(last) = page.last() else { break };
    after = last.reference.position;
    report.extend(page);
}
```

Replay has no checkpoint, handler or dispatch path. Keep projections pure.
Only online recovery resumes unfinished work or invokes tools, models or
notifications.

### Deletion policy

The [business event log](#business-event-log) is append-only. Advancing a
checkpoint leaves the event available to other readers and to replay.

For tables that are deletable, deletion is a plain `DELETE FROM` except for
the cases below: no generic tombstone convention, no implicit revival
semantics. Sessions are not in this category, and neither is `human_asks`, which is never deleted (see above). The one cadence-driven retention
sweep in `baybo-janitor` is `channel_pairings` (expired/abandoned auth-flow
rows), which issues the same `DELETE FROM` against rows past their retention
horizon. Blobs are **not** swept on a TTL; there is no
`BlobStore::purge_older_than` API, so a blob row lives until an explicit
`BlobStore::delete` removes it (which unlinks the content-addressed payload
once no live row still references it). The one blob-side reap is filesystem
scratch, not rows: `SqliteBlobStore` construction removes
`<blob_root>/.tmp` entries whose mtime is older than 24h — upload temp files
stranded by a crash mid-`put_stream`; younger entries are left alone because
another process may still be writing them.

**`cron_jobs` is the first exception: it soft-deletes.** The table carries a `deleted_at INTEGER` tombstone (Unix µs; NULL = live), `CronStore::delete` stamps it, `CronStore::restore` clears it, and no code path anywhere issues a `DELETE FROM cron_jobs`.

The reason is that a cron job's output outlives the job. A [preflight skip](cron.md#bash-preflight-for-recurring-jobs) leaves only a `cron_executions` row. Dispatched fires also produce a session with a transcript and, for a one-shot, a notification in the originating conversation. Those are permanent (session rows and transcripts are core data that is never deleted), and the job row is the only thing that ties them to where they came from. Drop it and every one of them is stranded: an execution row points at a `job_id` that resolves to nothing, and a conversation that opened by itself can no longer say which scheduled task opened it. So the row stays, and `CronStore::get` keeps resolving it by id after deletion; only the *listings* stop returning it. `deleted_at` is orthogonal to the job's `status` — a deleted one-shot that already fired stays `executed` — so a restore can put the job back in exactly the state it was taken away in.

What makes the tombstone safe is that the filter lives in SQL, not in Rust: `list_due`, `list_enabled`, `list_by_user` and `list_all` all carry `WHERE … deleted_at IS NULL`, so a deleted job cannot reach the scheduler's tick loop or a user's list. `list_deleted` is the sole query that inverts it, for the recycle-bin view. Two partial indexes back this: `idx_cron_jobs_live_due` on `(status, next_trigger_at) WHERE deleted_at IS NULL` for the tick query, and `idx_cron_jobs_deleted` on `(deleted_at) WHERE deleted_at IS NOT NULL` for the bin. The full delete/restore contract — including why a restored job's `next_trigger_at` is recomputed from now — is in [`cron.md`](cron.md).

**`deck_cards` is the second, with one difference: its recycle bin can be emptied.** The mechanics mirror `cron_jobs` — a `deleted_at INTEGER` tombstone (Unix µs; NULL = live) that `DeckCardStore::set_deleted` stamps and clears, the filter in SQL (`list_live`, `count_live`, `set_layout` and the `record_snapshot` seq bump all carry `WHERE … deleted_at IS NULL`, backed by the partial index `idx_deck_cards_live` on `(position) WHERE deleted_at IS NULL`), `get` still resolving a deleted row by id, and `list_deleted` inverting the filter for the recycle-bin view. What differs is what the tombstone protects: nothing outlives a card — its `deck_snapshots` are ephemeral render state, pruned to a small latest-N by a plain `DELETE` on every insert (the push counter survives pruning because `last_seq` lives on the card row) — so a hard delete strands nothing. Hence `DeckCardStore::purge`: user-triggered from the bin (`DeckManager` refuses to purge a card that is not already deleted), never a background sweep, it removes the row and its snapshots in one transaction and the manager deletes the bundle directory plus the card's runtime residue (its private tmux-socket dir — servers best-effort killed first — and its exec scratch dir; see `deck.md`).

**A project's agents are the fifth, and the split runs down the middle of one table.** `agent_profiles` holds both global chat personas and project teammates, distinguished by `project_id`/`handle` being set (`TeamMembership`). A global persona is deleted outright — nothing references it by id. A teammate is not: `issues.assignee`, `issue_runs.agent_id` and every `issue_events.actor` name it, and a board that cannot say who did the work is worse than one listing an agent nobody can assign. So `AgentProfileStore::delete` carries `AND project_id IS NULL` and `remove_from_team` stamps `deleted_at` instead — two verbs on one table because the table holds two kinds of row, with the guard in SQL rather than in a caller's memory. `get` still resolves a removed teammate, which is what makes an old timeline entry readable; `list_team` filters `deleted_at IS NULL`, and the domain layer refuses to assign new work to a removed agent (a resolving `get` is not a member). Unlike the other tombstones there is **no restore and no bin**: the handle stays permanently reserved by `idx_agent_profiles_handle` (which deliberately omits `deleted_at IS NULL`), because reissuing `@dev-1` would silently repoint every timeline entry that already said it.

That reservation is one half of a wider rule about those two columns: **`agent_profiles.project_id`/`handle` are insert-only**, and that is the schema's job, not the store impl's. Today no statement in `SqliteAgentProfileStore` names either column after the `INSERT` — but "no statement happens to name it" is a coincidence, and one added field on `AgentProfileUpdate` ends it silently. So a trigger says it instead:

```sql
CREATE TRIGGER IF NOT EXISTS agent_profiles_team_is_insert_only
    BEFORE UPDATE OF project_id, handle ON agent_profiles
    WHEN NEW.project_id IS NOT OLD.project_id OR NEW.handle IS NOT OLD.handle
    BEGIN SELECT RAISE(ABORT, '…'); END;
```

This policy trigger earns its place by guarding the one column a *human* typed into prose that is already stored: `@dev-1` in a comment resolves through this row and nothing else. It fires on the value, not on the column being mentioned, so a write-back of the same membership passes and `remove_from_team`'s `deleted_at` stamp never touches it.

It is also half of an invariant that SQL alone cannot hold. The display name the handle was derived from is frozen in the same way and for the same reason, but it is a line in the agent's own `IDENTITY.md` — there is no name column here to constrain, deliberately (see [`agent-profiles.md`](agent-profiles.md)). That half is enforced inside the one writer of that file in each crate that has one; this is the half a trigger can keep.

**`projects` and `issues` are the third and fourth, and neither has a delete path at all.** A project carries `archived_at INTEGER` and an issue carries `cancelled_at INTEGER`; `ProjectStore` exposes no `delete_project` and no `delete_issue`, so there is nothing to call from a sweeper. The reason is the same one that protects sessions: an issue is a unit of work with conversation history hanging off it (its runs, its timeline), and the project row is what ties a working directory and a team to the board they belong to. Archiving is the whole affordance — `list_projects(include_archived = false)` filters `WHERE archived_at IS NULL` in SQL, `get_project` still resolves an archived row by id, and the domain layer refuses writes to an archived project while leaving reads open. Cancelling an issue is the same shape one level down: the row keeps its number, its position and its history, and only stops counting as live work.


## Constraints

- Production workspace dependencies are `baybo-store` for contracts, `baybo-model`
  for shared types and `baybo-workspace` for paths. Tests also use `baybo-session`
  for session fixtures and `baybo-turn` and `baybo-trace` for row round trips.
- The `Store` bundle exposes trait objects. The `sqlite` module also exposes concrete adapters.
- Assumes upper layers have already sanitized data before persistence

## Collaboration

| Module                                   | Role                                                                                      |
| ---------------------------------------- | ----------------------------------------------------------------------------------------- |
| `storage` (self)                         | Provides sqlite implementations for every Store trait from `baybo-store`; owns queries and schema initialization |
| `store`                                  | Owns every `*Store` trait contract + its row/DTO types; `storage` implements them and takes no domain dependency beyond this crate (+ `model`, + the `workspace` path leaf) |
| `model` / `trace` / `turn`               | Provide domain types the sqlite impls round-trip (`trace` / `turn` are `dev-dependencies` only, for the round-trip tests) |
| `context`                                | Owns `ContextManager`; pure in-memory                                                     |
| `session`                                | Owns the `SessionManager` facade and calls `SessionStore` from `baybo-store`. Storage tests use the manager to create persisted sessions. |
| `agent`                                  | Injects stores into managers (TurnLifecycle, etc.); re-exports SessionManager |
