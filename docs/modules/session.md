# session - Session Lifecycle Manager

## Overview

The `session` crate owns the session lifecycle vertical: `SessionError`, the `SessionManager` business-logic facade, and the grouped title and transcript search service `search::SessionSearch`. The `SessionStore` / `SessionFolderStore` traits and their `ActiveMessageRow` / `StoredMessage` / `SessionFolderRow` value types live in the `baybo-store` ports crate; domain types (`Session`, `User`, `ChannelType`, `SessionState`, `TriggerSource`, `Lineage`, `LineageKind`) live in `baybo-model`. The sqlite implementations of both store traits live in `baybo-storage`, which implements the `baybo-store` contracts; `baybo-session` calls them.

A session may be **bound to an agent profile** at creation:
`create_session_with_agent` / `get_or_create_with_agent` seed
`SessionState::{agent_id, agent_framework}` on the creation INSERT, and there
is deliberately no setter — `save`'s `DO UPDATE` omits both columns, so the
binding is write-once structurally. `agent_id_or_builtin()` is the only
correct read: `None` is not "no agent", it is the built-in profile, whose id
is also the memory partition every pre-binding memory was written under. See
[`../todo/multi-agent-chat.md`](../todo/multi-agent-chat.md).

A `Session` is the top of one trace tree. There is exactly one trace per session — subagent spawn creates new sessions with `Lineage` pointers, never new trees rooted in the same session.

The conversation transcript itself is **not** carried on `Session`. It lives in `baybo_context::ContextManager` while the actor is alive; the [context manager](context.md) persists ordinary appends and compactions through `SessionManager::append_session_message` / `apply_session_compaction`, and the actor's run loop seeds it on cold start via `ContextManager::restore_from_store`, which calls `load_active_session_message_rows` so repaired windows retain durable ordinals.

**Design principle**: each domain crate owns its business-logic vertical (manager + error + test-support fake) while the `*Store` trait contract lives in the `baybo-store` ports crate. Downstream callers depend on the manager crate for logic and on `baybo-store` for the trait. `baybo-storage` keeps only the sqlite implementations and exposes a `Store` bundle for assembly-layer wiring. Higher-level orchestration (Router, Actor) lives in `agent`, which re-exports `SessionManager` for convenience.

## Manager surface

`SessionManager` wraps two stores — `store: Arc<dyn SessionStore>` (session rows + transcript) and `folder_store: Arc<dyn SessionFolderStore>` (chat-list folders) — both required at `new()`. It exposes:

- Lifecycle: `create_session` / `create_session_with_trigger` / `create_spawned_session` / `get_or_create` / `get` / `list` / `list_by_channel` / `idle_sessions` / `touch`. `idle_sessions(threshold)` only **returns** the IDs of sessions idle past the threshold — it never deletes a row (its sole consumer is the actor reaper, which evicts in-memory actors, not rows).
- Transcript brokerage (thin pass-throughs to `SessionStore`): `append_session_message`, `append_session_message_idempotent`, `apply_session_compaction`, `load_active_session_message_rows`, its value-only `load_active_session_messages` projection, `record_token_anchor` / `load_token_anchor` (the context budget's durable provider count, see [`context.md`](context.md)), `active_index_of_ordinal`, `count_active_messages`, `latest_session_ordinal`, `load_session_messages_with_supersede`, `history`, `full_transcript`. The idempotent append atomically claims a per-session `source_event_id` for crash-replayed internal notifications; ordinary turn rows use the regular append. The agent loop keeps the in-memory `ContextManager` synchronized with both outcomes.
- Chat-list toggles and metadata include `set_hidden`, `set_pinned`, `set_archived`,
  `set_folder`, `set_last_llm`, `set_read_cursor` and `unread_reply_count`.
  `set_user_title` trims and collapses whitespace, rejects empty or oversized
  names (`MAX_SESSION_TITLE_LEN`) with `SessionError::InvalidArgument` (HTTP 400)
  and overwrites the title. Automatic titles use `set_title_if_absent` so a
  late result preserves any manual rename.
- The session manager validates folder depth and cycles across `list_folders`,
  `create_folder`, `rename_folder`, `reparent_folder`, `reorder_folders` and
  `delete_folder`.
- `ChatHistory` provides `tail`, `since` and `message_ordinal` for sync.
  `chat_list_scan` reads previews, tail windows and unread counts for the
  visible list with three window queries. `session_titles` and
  `ensure_chat_sessions` also operate on batches. Control events use
  `append_control_event`, `list_control_events` and `list_control_events_in_range`.

## Chat search (titles and transcripts)

`search::SessionSearch` is the crate's second service: a sibling of `SessionManager`, not a method on it (that would add a required dependency to a constructor with ~45 call sites for one read path). It composes `MessageSearchStore::search_messages` and `MessageSearchStore::search_titles` (run concurrently, each bounded by the scan window) with `SessionStore::session_titles`; both `GET /v1/chat/search` and `baybo session search` call `SessionSearch::search`, so the scan window, the merge and order rule (a title-matched session carries its message hits and is flagged `title_match`; everything is newest first — hits by `created_at`, sessions by their newest matching message or, for a title match, by `last_active`; the scan windows are cut on time, not score; `hits` / `total_hits` are message-only, so a title-only group has none; `total_hits` counts past the per-session cap; `sessions_matched` counts distinct sessions across both windows past the session cap; `truncated` is set when either window fills), the title batch after the cut (only for message-only groups, since a title match already carries its title; a failed batch degrades to untitled results, never to a failed search), and the limits `DEFAULT_SEARCH_LIMIT` / `MAX_SEARCH_LIMIT` / `SEARCH_SCAN_LIMIT` / `MAX_HITS_PER_SESSION` have one home. See [`../search.md`](../search.md).

## Design Decisions

### Session isolation policy

The same `User` has independent sessions on different channels. Sessions are keyed purely by `session_id` (string); `user` and `channel` are persisted on new sessions but are not part of the lookup key. Callers are responsible for constructing a `session_id` that encodes the desired isolation — e.g. the TUI mints a bare UUID v4 per conversation, cron mints a fresh `cron-<uuid>` per fire.

**Invariant**: when `get_or_create` needs to insert a new session (the id was missing), it must persist it under the caller-supplied `session_id`. Callers rely on the id staying stable so that subsequent `touch` / `route` calls resolve the same session.

### Trigger and lineage are orthogonal

`Session.trigger: TriggerSource` records the **business source** that started this session (`User`, `Cron(CronTrigger)`, `Issue(IssueTrigger)`, `SuperAgentSession`, or `SuperAgentWork { work_id }`). `Session.lineage: Option<Lineage>` records the **parent relationship** when the session was spawned from another (`Subagent`).

A spawned session's `trigger` is **inherited from the root** session (so a subagent spawned by a cron-triggered session has `trigger = Cron(...)`), making "is this work cron-driven?" an O(1) field read. `Lineage` separately records the direct parent.

### SuperAgentSession binding

SuperAgentSession is the owner's long-lived main Agent conversation. Its
current inbox records accepted inputs and Work notifications. The ordinary
AgentLoop can run internal turns and compact the active window.
`SessionManager::get_or_create_super_agent_session(id, owner)` accepts the stable address
from trusted intake. It creates a parentless owner-channel root and verifies
the persisted row, including after concurrent creation. An ordinary session,
a Worker, another owner or a conflicting channel at that address stops
delivery. The first binding and every existing message survive the conflict.
The durable user ordinal and acceptance event ID identify an echo for
[decision recovery](super-agent.md#recovering-and-deciding-an-input).
The inbox acknowledges delivery independently.

`insert_if_absent` lets only the first root creator write initial state.
`save_actor_state` persists changes to an existing Worker or SuperAgentSession
only when `Session::same_binding` verifies the trigger, user, channel,
root, lineage and agent binding. An older snapshot cannot roll back the
activity timestamp of a later delivery.

`chat_history` checks channel and authenticated owner before issuing a
read-only [ChatHistory](../../crates/session/src/history.rs) for one session.
Chat input, controls and batch operations require standard access.
SuperAgentSession stays outside Chat listing, model selection, subagent
creation, transcript tools, search and dream scans.
Worker sessions have neither form of access. The board and Cron use
`ordinary_history`, which also excludes SuperAgentSession.

The [SuperAgentSession Actor](agent.md#superagentsession-actor) uses
`append_super_agent_session_message` with committed event evidence.
Tail and difference reads pair typed messages with their original receipt,
decision, Work and question references by ordinal before rendering. An
assistant decision reply has its own source event and links to the acceptance. A missing or
mismatched reference fails the page. Ordinary replies have no reference.
Reaping an idle Actor leaves the binding, message ordinals and delivery
checkpoint in SQLite.

### Worker sessions

`get_or_create_worker_root` binds the durable session ID, Work,
authenticated owner, source channel and native profile on creation.
Reentry verifies the entire binding.
Ordinary get-or-create and `lookup_for_chat` share a check that rejects
reserved new IDs and persisted Worker triggers regardless of ID prefix.
An existing ordinary session keeps working even if its ID has the reserved
prefix. A native child inherits the root and Work trigger.
`lookup_for_chat` returns `None` only for a free ID. Callers still check the
channel and any surface-specific rules. Chat `/stop` and model changes use
`ensure_chat_control` to apply the check without creating rows.
`ensure_chat_sessions` checks a whole batch against the same trigger rule
and the caller's channel. `SessionStore::session_routes` supplies IDs,
channels and trigger kinds in one query without decoding session blobs.
Only a matching execution scope can run that child. Normal model switches,
Chat history and search, dream collection and cross-session transcript reads
exclude Worker conversations. [Session search](../search.md#callers) includes
Worker roots and children when the caller sets `SearchScope::include_workers`.
The CLI sets it by default, including for an agent running `baybo session search`.
The [executor](agent.md#native-worker)
uses the private active transcript for cold hydration. Under the default
grant the virtual Read adapter can also recover superseded details from
that same session. It checks the calling session, Work, root and owner.

### Root-session ancestry

`Session.root_session_id` is self-referential when the session has no `Lineage` parent, and otherwise transitively points to the topmost ancestor. This lets ancestry queries (cost roll-ups, audit aggregation) hit one row instead of recursing.

`SessionManager::subagent_scope` returns the root ID and depth after
walking parent links. `chat_subagent` and `chat_subagents` share the walk
for detail, sync and listing. Every link must agree on the root and
inherited trigger. A missing parent, inconsistent link or failure to reach
the root within 128 reads denies the operation. Chat also requires an
admitted session and a root on the requested channel. Private Cron
workspaces cannot expose descendants. A child page validates its direct
links before returning titles.

### Actor-model write serialization

The supervisor routes messages for a session through one `AgentActor`.
Its mailbox serializes user input, cron triggers, subagent work, background
completions, control messages and SuperAgentSession events. The
[shared actor loop](agent.md#superagentsession-actor) checks each message
before batching Chat input. SuperAgentSession handles accepted owner inputs,
route admission, decision replies, Work notifications and actor shutdown.
SQLite assigns ordinals in the insert and enforces one
row per durable source key. It rechecks the binding and Work version inside
the [SuperAgentSession write transaction](storage.md#superagentsession-delivery-evidence), since
other domains can change while the Actor is awaiting storage.

### Sessions have no row-deletion surface

Session rows and transcripts are user-facing core data. `SessionStore` and
`SessionManager` expose no hard-delete method; the chat
`DELETE /v1/chat/sessions/:id` endpoint sets `hidden = true` and keeps the
row, transcript, summary cursor, and channel binding recoverable. Idle cleanup
only reaps the in-memory actor. A future user-requested wipe must introduce a
dedicated, explicitly gated policy surface rather than a general store verb.

### Session ID conventions

`SessionId` is a caller-supplied opaque string. Machine-triggered and spawned producers prefix a UUID v4 so logs and admin listings can recognize them at a glance; user sessions stay bare-UUID:
- TUI / CLI: bare UUID v4 (`SessionId::new()`) — one id per process start (`baybo tui` / `baybo prompt`, overridable with `--session`), plus a fresh one per `/new` conversation. The `cli-` prefix survives only in test fixtures.
- Cron: `cron-<uuid>` — minted fresh by `create_session_with_trigger` on every fire, so each firing gets an isolated session with a clean transcript; continuity across fires is deferred to long-term memory, not a shared session (`Router::handle_cron_trigger`).
- Worker sessions use `SessionId::new_worker()` at Work creation and retain that ID across attempts.
- Subagent: minted by `create_spawned_session` as `subagent-<uuid>` — a fresh UUID prefixed by the lineage kind (not derived from the parent's id; the parent link lives in `Lineage`).

`SessionManager::create_session` generates a bare UUID v4 only when no id is requested. A spawned session's `trigger` equals its root session's `trigger` by construction — `create_spawned_session` copies the parent's trigger.

### Session persistence

The [SQLite row format](storage.md#json-field-strategy) separates fields
updated by the chat UI from the actor's own state. `SessionManager::touch`
updates activity without loading the actor state. Restoring a session reads
each setting from its dedicated column, so a stale actor save cannot undo a
rename, a model switch or a change to visibility.

### `SessionState` fields

- `approved_resources`: tool resources the user has granted permanent approval for in this session, populated on each `ApproveAlways` decision. See [`tools.md`](tools.md).
- `background_notifications`: one durable aggregate for background-job notification delivery. `groups` holds barrier cohorts, `buffered_results` holds terminal results not yet committed to the transcript, and `active_delivery` is the retry ledger for the one transcript-backed batch currently being reported. The buffer and active delivery may coexist when fresh jobs finish during an older batch's retry. The aggregate is flattened under `state` so cron recovery can query the handles it is awaiting. See [`background-notifications.md`](../background-notifications.md).
- `subagent_backend`: which backend created this subagent session, plus (for External) the agent's `workspace_dir` and `resume_key`. `None` for non-subagent sessions.
- `subagent_type`: the profile name this subagent session was spawned with, pinned at genesis so a `resume_session_id` call can reject a profile swap. `None` for non-subagent sessions.
- `last_llm`: per-session LLM pin — the `baybo.json` entry name this session's turns resolve against, or `None` to follow `default-llm`. Read by the actor spawner as the loop's `initial_llm`; a live actor is re-pinned via `AgentMessage::SetModel`. Set from the chat UI via `PUT /v1/chat/sessions/:id/model`. **A conversation's field only**: `TriggerSource::can_pin_its_own_llm` is false for a card's run session, which the endpoint refuses and the spawner does not read — such a run follows its agent's profile. See [`agent.md`](agent.md) "Per-session model selection".
- `extra`: reserved extension fields for experimental features or plugin state.

### Idle actor reaping — never row deletion

Session rows and their transcripts are core user data and are **never** dropped by any background sweep (see CLAUDE.md, "Session data is core data — never delete"). Idleness only evicts the in-memory `AgentActor`, never the durable row:

1. The actor reaper (`AgentSupervisor::reap_idle`) periodically calls `SessionManager::idle_sessions(threshold)`.
2. That computes `cutoff = now - threshold` and returns `SessionStore::list_expired(cutoff)` — a list of candidate session IDs and nothing more. The method's doc-comment states it "must never become a delete."
3. For each candidate that has a live registered actor (and no in-flight background subagents), the supervisor sends `AgentMessage::ActorStop`, which trips the actor's cancellation token and lets the actor runner remove its closed mailbox.
4. The session row, transcript, and channel binding all stay live; the next user message re-hydrates a fresh actor from the store. Dropping the actor is therefore lossless.

## Collaboration

| Module    | Role                                                                                                |
| --------- | --------------------------------------------------------------------------------------------------- |
| `model`   | Defines `Session`, `User`, `ChannelType`, `SessionState`, `TriggerSource`, `Lineage`               |
| `storage` | Implements `SessionStore` / `SessionFolderStore` against sqlite; pulls the traits from `baybo-store` (no `baybo-session` dependency) |
| `context` | Owns the live transcript and persists each append before advancing its in-memory window |
| `agent`   | Re-exports `SessionManager`; Router calls it; `AgentActor` holds the `Session` instance            |
| `cli` / `gateway` | Operator-facing surfaces consume `baybo_agent::SessionManager`                              |
