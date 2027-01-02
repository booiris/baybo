# model - Shared Content Primitives

## Overview

`model` is Baybo's lowest-level shared data crate. It provides the data types — content representations, shared domain records, ID newtypes, and protocol shapes — exchanged across modules, and contains no business traits or error types (each is a plain data definition consumed by higher layers).

Contents:

- **Content models**: `ContentBlock`, `BlobRef`, `ChatMessage` (including the persisted `platform_msg_id` idempotency key for channel-originated user rows), `Role`, `MessageSource`, `ThinkingContent`, `MessageMetadata` (now an empty struct), `ToolResultMeta`, plus the `TOOL_OUTPUT_OPEN_PREFIX` / `TOOL_OUTPUT_CLOSE_PREFIX` marker constants and the `SHA256_PREFIX` blob-id prefix with its `blob_content_digest` helper
- **Session types**: `Session`, `User`, `ChannelType`, `SessionState`, `TriggerSource`, `CronTrigger`, `IssueTrigger`, `TriggerKind`, `Lineage`, `LineageKind`, `BackgroundNotificationState`, `BackgroundNotificationGroup`, `BackgroundNotificationDelivery`, `MAX_SESSION_TITLE_LEN`
- **Memory types**: `MessageSource::RecalledMemory` (the framed recall-injection marker) + the `ChatMessage::recalled_memory` constructor
- **Task types** (`task`): `Task`, `TaskStatus`, the `TASK_CREATE_TOOL_NAME` / `TASK_GET_TOOL_NAME` / `TASK_LIST_TOOL_NAME` / `TASK_UPDATE_TOOL_NAME` consts, and `TASK_MUTATING_TOOL_NAMES`
- **[Business events](storage.md#business-event-log)** in [`event_log`](../../crates/model/src/event_log.rs) use `EventFact<E>` to carry a domain payload with its scope, deduplication key, occurrence time and optional cause. `EventRef` pairs the stable `EventId` with the database-local `EventPosition`. `WorkId` and `AttemptId` distinguish a work item from one execution attempt.
- **Control events**: `ControlEvent`, `ControlEventKind`
- **Folder types**: `FolderId`, `FolderSummary`, `MAX_FOLDER_NAME_LEN`
- **Agent-profile types**: `AgentProfileId`, `AgentFramework`, `BUILTIN_AGENT_PROFILE_ID`, `MAX_AGENT_PROFILE_NAME_CHARS`
- **Governance types**: `TrustLevel`, `ArtifactSource`
- **Security types**: `PlaceholderId`, `SecretKind`
- **Cost & money types**: `CostRecord`, `CostSummary`, `CallReason`, `TimeRange`, `MicroUsd` (integer micro-USD; the project never uses floats for money)
- **Cron types**: `CronJob`, `CronExecution`, `CronTarget`, `CronSchedule`, `CronStatus`, `ExecutionStatus`, `CronPreflight`, `PreflightDecision`, `PreflightResult`
- **Human asks**: `AskKind`, `AskPhase`, `AskRequest`, `AskResolution`. The during-execute approval phases are `DuringExecuteResumable` and `DuringExecuteNonResumable`, serialized and stored in snake_case. Questions remain resumable by kind. WebSocket events and REST transcripts share `AskStepSummary`, `AskStepQuestion`, and `QuestionOption`. These types derive `utoipa::ToSchema` for the REST schema.
- **Approval types**: `ApprovalDecision`, `ApprovedResource`, `HostPattern`, `ResourceAccess`
- **Subagent spawn protocol** (`spawn_protocol`): `SubagentSpawnRequest`, `SubagentModelOptions`, `SubagentParentContext`, `SubagentResult`, `SubagentExitStatus`, `PendingBackgroundResult`, `BackgroundJobKind`, `OnTimeout`, the `SPAWN_SUBAGENT_TOOL_NAME` const, and related markers (`SUBAGENT_CHANNEL_TAG`, `BACKGROUND_SUBAGENT_HANDLE_PREFIX`, `BACKGROUND_DISPATCH_YIELD_GUIDANCE`)
- **External-agent types**: `ExternalAgentKind`, `SubagentBackend`, `SubagentBackendKind`, `SubagentBackendTag`, the `BAYBO_BACKEND_TAG` const
- **LLM routing types**: `LlmEntryName`, `ModelTier`, `LlmPricingOverride`
- **Fingerprints**: `FileFingerprint` (mtime + size, used by the read-before-write tracker)
- **ID newtypes**: `SessionId`, `TurnId`, `SpanId`, `StepId`, `CostRecordId`, `TaskId`, `ParallelGroup`
- **Background-job ids** (`ids.rs`, each a `serde(transparent)` string, so persisted rows are unchanged):
  - `BackgroundHandle` — one job's `bg-…` id; `BackgroundHandle::new()` mints it.
  - `BackgroundGroupName` — the `group` a call sent, trimmed and never blank; meaningful only within its turn.
  - `CohortKey` — `CohortKey::new(turn_id, &name)`, the turn-scoped key a barrier cohort is held and routed under. A group name and a cohort key are different types so one cannot stand in for the other.

## Design Decisions

### SuperAgentSession identity

`TriggerSource::SuperAgentSession` maps to `super_agent_session`. The
[SuperAgentSession binding](session.md#superagentsession-binding) is a root without a Work, project
or cron identity. `Session::is_super_agent_session_for` requires the authenticated user,
both owner-channel fields, a self root and no lineage. The main Agent uses
its configured model. The trigger excludes ordinary Chat listing, Chat model
overrides and detached jobs. Recording an inbox event does not start inference.

The inbox records owner text as `super_agent_input`, decision replies as
`super_agent_reply` and Work notices as `work_notification`. `ChatMessage::from_user` includes Super Agent input.
Only a direct `MessageSource::User` prompt can invoke a slash skill.
Ordinary assistant replies keep their existing source.

### Worker roots

`TriggerSource::SuperAgentWork { work_id }` identifies a Work root and is
inherited by its native children. Its `TriggerKind` serializes as
`super_agent_work`. These sessions have no project or cron identity and
cannot pin a model. A [Worker root](agent.md#native-worker) can host detached
jobs when Work permissions allow. It collects their results in the same Turn.
Subagent sessions cannot host detached jobs.

The reserved `SessionId::new_worker()` prefix prevents a client taking a new
ID before dispatch. The stored trigger determines isolation on recovery.
`TriggerSource::work_id` identifies the Work throughout its tree.
`Session::is_direct_child_of` checks the parent link, root ID and inherited
trigger at creation, resume and during [lineage walks](session.md#root-session-ancestry).
`TriggerSource::is_chat_conversation` admits user conversations and recurring
Cron conversations for the default Chat list, attachment, badges and push.

### Business event declarations

`EventFact<E>` is a data envelope. The [persistence contract](../../crates/store/src/event_log.rs)
requires `E: Event` when appending a fact or decoding a row. Each domain
defines its own payload and converts its typed ID to a shared `EventSubject`
for publication and replay. A new domain can introduce a subject and payload
without changing `model`. See [business event declarations](storage.md#declaring-an-event)
for the stable names and versioning rules.

### Cron targets

`CronJob.target` is copied into `CronExecution.target` by `CronExecution::pending`.
Both snapshots require a top-level `target`. Ordinary fires use `{"kind":"agent_v1"}`.
The event-only target uses `{"kind":"super_agent_v1","work_id":"<ULID>","schedule_revision":7}`.
The revision is a `u64` owned by the scheduling work item. The tag version
and schedule revision evolve independently of the business event version.
Missing, null, unknown and incomplete targets fail decoding. Only the execution
snapshot determines the [handoff](cron.md#durable-handoff-to-super-agent).
The target stays out of create and patch requests and the public Cron DTOs.

### The `<tool_output>` envelope lives here

`wrap_tool_output` sits beside the `TOOL_OUTPUT_{OPEN,CLOSE}_PREFIX` constants
it keys off, so the wrapper and the literals cannot drift apart, and so every
crate that feeds untrusted text to a model can reach it: `baybo-context` for the
main transcript, `baybo-tools` for the out-of-band bash risk-judge prompts.
`baybo-context` already depends on `baybo-tools`, so the reverse would be a
cycle — this crate is the only common ancestor. Detection and secret
sanitization stay in `baybo-security`; only the format lives here, which is why
injection-marker rule names arrive as plain strings rather than as a
`baybo-security` type.

### Minimal scope

`model` retains the data types that are shared by two or more layers (channel, LLM, storage, agent) and cannot naturally belong to any single one — content primitives, cross-cutting domain records, ID newtypes, and protocol shapes. Session/user domain types (`Session`, `User`, `ChannelType`, `SessionState`, `TriggerSource`, `CronTrigger`, `IssueTrigger`, `TriggerKind`, `Lineage`, `LineageKind`) live here so every consumer (channels, agent, storage, session manager) shares one shape; `baybo-session` re-uses them via `baybo_model` and adds only the lifecycle manager + error type. Message types live in `channels`, operation types in `turn`, and per-module error types replace any shared error enum. Governance types (`TrustLevel`, `ArtifactSource`) also live here as they are consumed by both `tools` and `skills`. Filesystem addresses (`WorkspacePaths`, `IdentityKind`, the workspace-relative filename constants, `BAYBO_CONFIG_PATH`) live in `baybo-workspace::paths`, not here — they are workspace-shaped data, not content primitives.

### Media by reference, not inline

Multimedia content (`ContentBlock::Image/Audio/File`) uses `BlobRef` (id) instead of embedding raw binary data. This prevents `Session` and `Trace` from growing without bound, and allows media to live in separate object/blob storage.

### Thread safety

All `model` types are `Send + Sync + Clone`; persisted and wire-visible types are additionally `Serialize + Deserialize` (the in-process spawn-handoff types `SubagentResult` and `SubagentParentContext` — which carries a `CancellationToken` — are not).

### Memory types

`model` no longer houses memory domain records — the old `MemoryEntry` / `MemoryCategory` CRUD types were removed with the `MemoryManager` facade. What `model` contributes to the new pluggable `Memory` trait (see [`memory.md`](memory.md)) is the recall-injection marker: the `MessageSource::RecalledMemory` variant plus the `ChatMessage::recalled_memory` constructor, so recalled memories ride the transcript as a framed, persisted block rather than a `Role::System` message. The trait, its value types (`MemoryContext`, `RecalledMemory`), and any backend storage live in `baybo-memory`, not here.

## Constraints

- `model` depends on [`baybo-workspace`](workspace.md) for persona paths, built-in identity and reserved names
- `model` does not define business interfaces or error types
- All upper layers use `model` only as a data exchange layer
- Any field that may enter logs, Trace, or Turn should be sanitizable and serializable by default

## Collaboration

| Module | Role |
|--------|------|
| `memory` | Owns the pluggable `Memory` trait + `NoopMemory`; consumes `MessageSource::RecalledMemory` / `ChatMessage::recalled_memory` for framed recall injection |
| `workspace` | Supplies `WorkspacePaths`, `IdentityKind` and persona naming constants |
