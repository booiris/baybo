import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import type { ReactNode } from 'react';
import { useNavigate, useParams, useSearchParams } from 'react-router-dom';
import {
  RiArrowLeftLine,
  RiArrowRightLine,
  RiCornerDownLeftLine,
  RiCornerDownRightLine,
  RiCpuLine,
  RiNodeTree,
  RiLoader4Line,
  RiRefreshLine,
} from 'react-icons/ri';
import { TurnRequests, type TurnRequest } from '../components/trace/turnRequests';
import { CopyTextButton } from '../components/MarkdownCodeBlock';
import { TraceJson } from '../components/trace/TraceJson';
import { IconButton } from '../components/IconButton';
import { AdminLoadError } from '../components/AdminLoadError';
import { Button } from '../components/Button';
import { SearchBox } from '../components/SearchBox';
import { useAdminClient, useAuth } from '../api/auth';
import {
  getMockSpanContext,
  getMockTraceLineage,
  getMockToolSet,
  getMockTurnTrace,
  getMockTraceOverview,
  useMockMode,
} from '../api/mock';
import type {
  ExternalAgentKind,
  LineageSession,
  LlmCallInputs,
  LlmToolDefinition,
  LlmToolSet,
  LlmToolSetRef,
  SpanContext,
  TurnTrace,
  ReplayStep,
  SecretKind,
  SessionMessageRow,
  Span,
  SpanEvent,
  ToolEventPayload,
  TraceLineage,
  TraceTurnSummary,
  TraceOverview,
} from '../types/trace';
import { resolveInputMessages, resolveToolCallOutput } from '../types/trace';
import { MessageList } from '../components/trace/MessageList';
import { renderWithSanitizeChips, SanitizeChip } from '../components/trace/SanitizeChip';
import { TraceWorkspace } from '../components/trace/TraceWorkspace';
import { TraceTree } from '../components/trace/TraceTree';
import { TraceOverviewBar } from '../components/trace/TraceOverviewBar';
import { ContextTab } from '../components/trace/ContextTab';
import type { ScaledSegment } from '../components/trace/contextGrid';
import type { TraceGroup } from '../components/trace/traceFormat';
import { TurnAnchors } from '../components/trace/TurnAnchors';
import {
  contentText,
  durationMs,
  externalAgentLabel,
  formatDuration,
  formatTime,
  formatTok,
  sumLlmTokens,
  turnDurationMs,
  transcriptInputText,
  turnInputText,
  turnOutputText,
  turnQueuedMs,
  OutcomeBadge,
  SPAWN_SUBAGENT_TOOL,
  spanVisualOf,
  stepSummaryText,
  stepVisual,
  turnTokens,
  TRANSCRIPT_VISUALS,
} from '../components/trace/traceFormat';
import { buildForest, liveSessions } from '../components/trace/traceForest';
import { mergeOverviewPage, pollCursor } from '../components/trace/overviewSync';
import type { TranscriptNode } from '../components/trace/transcriptModel';
import { buildTranscriptNodes } from '../components/trace/transcriptModel';
import type { JumpTarget, SpanOrder, StepOrder } from '../components/trace/traceTreeModel';
import {
  findSpan,
  findStep,
  isTurnLive,
  neededTurnIds,
  partitionTranscript,
  resolveJumpTarget,
  resolveOrdinalTarget,
  spanOrder,
  stepOrder,
  traceHasPendingSpan,
} from '../components/trace/traceTreeModel';
import { scrollToAnchor, traceSelector } from '../components/trace/scrollToAnchor';

const POLL_ACTIVE_MS = 2_000;
const POLL_TERMINAL_MS = 10_000;

const DETAIL_TABS = ['io', 'meta', 'context', 'tools', 'events', 'json'] as const;
type DetailTab = (typeof DETAIL_TABS)[number];

/** Tool sets resolved by hash. One entry serves every span of a session — the
 *  set is stable across its calls, which is why the span carries a reference
 *  rather than the schemas. */
type ToolSetCache = Map<string, LlmToolDefinition[]>;

/** Context breakdowns by span id. Unlike a tool set this is per call, so it
 *  is keyed by span rather than by content. */
type SpanContextCache = Map<string, SpanContext>;

// ── Right-hand detail panel (per-kind) ───────────────────────────────

function sanitizeKindHint(events: SpanEvent[] | undefined): SecretKind | undefined {
  for (const e of events ?? []) {
    if (e.kind.kind === 'sanitize_hit' && e.kind.kinds.length > 0) {
      return e.kind.kinds[0];
    }
  }
  return undefined;
}

function Payload({
  title, value, hint, children, status,
}: {
  title: string;
  value: unknown;
  hint?: SecretKind;
  children?: ReactNode;
  status?: boolean;
}) {
  const [fields, setFields] = useState(false);
  const text = typeof value === 'string' ? value : JSON.stringify(value, null, 2);
  const structured = value != null && typeof value === 'object';
  return (
    <section>
      <div className="flex items-center gap-2 mb-1.5">
        <h4 className="text-[13px] font-medium">{title}</h4>
        {status != null && (
          <span className={`text-[11px] px-1.5 rounded ${status ? 'bg-ok/10 text-ok' : 'bg-err/10 text-err'}`}>
            {status ? 'Success' : 'Failed'}
          </span>
        )}
        <div className="ml-auto flex items-center gap-1">
          {structured && (
            <button type="button" aria-pressed={fields} aria-label={'Inspect ' + title}
              onClick={() => setFields(!fields)}
              className="rounded-md h-6 px-2 text-xs text-ink-soft hover:bg-hover aria-pressed:text-accent aria-pressed:bg-selected">
              Fields
            </button>
          )}
          <CopyTextButton text={text} label={'Copy ' + title}
            className="grid size-6 place-items-center text-sm text-ink-soft rounded-md hover:bg-hover hover:text-ink" />
        </div>
      </div>
      {children}
      {fields && structured ? (
        <div className="h-72 overflow-auto"><TraceJson value={value} /></div>
      ) : (
        <pre className="trace-block">{renderWithSanitizeChips(text, hint)}</pre>
      )}
    </section>
  );
}

function LlmCallDetail({
  span,
  messageLog,
  focusIndex,
}: {
  span: Span;
  messageLog: SessionMessageRow[];
  focusIndex: number | null;
}) {
  if (span.kind.kind !== 'llm_call') return null;
  const { begin, result } = span.kind;
  const hint = sanitizeKindHint(span.events);
  const failureReason = span.outcome.outcome === 'failed' ? span.outcome.reason : null;
  const inputMessages = resolveInputMessages(begin.input_messages, messageLog, span.started_at);

  return (
    <div className="space-y-3">
      {failureReason != null && (
        <section>
          <h4 className="text-sm font-medium mb-2 text-err">
            Failure reason
          </h4>
          <div className="text-[13px] bg-err/5 border border-err/20 rounded-xl p-3 whitespace-pre-wrap break-all text-err">
            {failureReason}
          </div>
        </section>
      )}

      <section>
        <h4 className="text-sm font-medium mb-2">
          Input messages
        </h4>
        <MessageList messages={inputMessages} kindHint={hint} focusIndex={focusIndex} />
      </section>

      {result && (
        <section>
          {result.output_content != null && result.output_content !== '' && (
            <Payload title="Output" value={result.output_content} hint={hint} />
          )}
          {result.thinking != null && result.thinking !== '' && (
            <details className="mt-2">
              <summary className="cursor-pointer text-xs font-medium text-ink-soft">
                Thinking ({result.thinking.length.toLocaleString()} chars)
              </summary>
              <pre className="mt-1 whitespace-pre-wrap break-all font-mono text-[13px] italic bg-canvas border border-line rounded-md p-3">
                {result.thinking}
              </pre>
            </details>
          )}
          {result.tool_calls && result.tool_calls.length > 0 && (
            <div className="mt-3 space-y-2">
              <div className="text-xs font-medium text-ink-soft">Emitted tool calls</div>
              {result.tool_calls.map((tc) => (
                <div key={tc.id} className="border border-line rounded-md p-2 bg-canvas font-mono text-[13px]">
                  <div className="text-ink-soft break-all">
                    {tc.id} → <span className="text-accent font-medium">{tc.name}</span>
                  </div>
                  <pre className="mt-1 whitespace-pre-wrap break-all">{JSON.stringify(tc.arguments, null, 2)}</pre>
                </div>
              ))}
            </div>
          )}
        </section>
      )}
    </div>
  );
}

function ToolCallDetail({
  span,
  messageLog,
  onJumpToLlm,
  onDrillIn,
}: {
  span: Span;
  messageLog: SessionMessageRow[];
  onJumpToLlm: (llmSpanId: string) => void;
  onDrillIn: (sessionId: string) => void;
}) {
  if (span.kind.kind !== 'tool_call') return null;
  const { begin, result } = span.kind;
  const hint = sanitizeKindHint(span.events);
  const failureReason = span.outcome.outcome === 'failed' ? span.outcome.reason : null;
  // A larger output rides as a transcript pointer keyed by `tool_use_id` —
  // resolve it before rendering or the panel shows the raw `$baybo_ref` object.
  const output = result ? resolveToolCallOutput(result.output, messageLog, span.started_at) : null;
  const childId =
    begin.tool_name === SPAWN_SUBAGENT_TOOL && output != null ? childSessionOf(output) : null;

  return (
    <div className="space-y-3">
      {childId != null && <SubagentLink childId={childId} onDrillIn={onDrillIn} />}
      {begin.triggered_by && (
        <button
          type="button"
          onClick={() => onJumpToLlm(begin.triggered_by!.llm_span_id)}
          className="flex items-center gap-1 text-xs font-medium text-accent hover:underline"
        >
          <RiCornerDownRightLine />
          Triggered by LLM span ({begin.triggered_by.tool_use_id})
        </button>
      )}

      {failureReason != null && (
        <section>
          <h4 className="text-sm font-medium mb-2 text-err">
            Failure reason
          </h4>
          <div className="text-[13px] bg-err/5 border border-err/20 rounded-xl p-3 whitespace-pre-wrap break-all text-err">
            {failureReason}
          </div>
        </section>
      )}

      <Payload title="Input parameters" value={begin.params} hint={hint} />

      {result && (
        <Payload title="Output" value={output} hint={hint} status={result.success}>
          {result.output_truncated_from != null && (
            <p className="mb-2 text-xs text-warn font-medium">
              partial output — {result.output_truncated_from.toLocaleString()} serialized bytes
              originally. Tool results entering model context use the same 32 KiB ceiling.
            </p>
          )}
        </Payload>
      )}
    </div>
  );
}

/** The child session a `spawn_subagent` call produced, read off its result —
 *  the only place the link survives now that `SubagentStub` spans are gone. */
function childSessionOf(output: unknown): string | null {
  if (output != null && typeof output === 'object') {
    const id = (output as Record<string, unknown>).child_session_id;
    if (typeof id === 'string' && id !== '') return id;
  }
  return null;
}

function SubagentLink({ childId, onDrillIn }: { childId: string; onDrillIn: (id: string) => void }) {
  return (
    <section>
      <h4 className="text-sm font-medium mb-2">
        Subagent
      </h4>
      <p className="text-[13px] text-ink-soft mb-2">
        This call spawned a child session; the work itself runs there.
      </p>
      <Button variant="primary" onClick={() => onDrillIn(childId)} className="!py-2 !px-4 !text-[13px] gap-2">
        Open child session <RiArrowRightLine />
      </Button>
    </section>
  );
}

function MetaTab({ span, order }: { span: Span; order: SpanOrder | null }) {
  const ms = durationMs(span);
  const visual = spanVisualOf(span);
  const baseRows: [string, ReactNode][] = [
    ['Span ID', <code className="break-all">{span.id}</code>],
    ['Step ID', <code className="break-all">{span.step_id}</code>],
  ];
  if (order) {
    baseRows.push([
      'Order',
      `${order.turn}.${order.step}.${order.span} · step ${order.step} of ${order.stepTotal} · span ${order.span} of ${order.spanTotal}`,
    ]);
  }
  baseRows.push(
    ['Kind', visual.label],
    ['Status', <OutcomeBadge state={span.outcome} />],
    ['Duration', formatDuration(ms)],
    ['Started', new Date(span.started_at).toLocaleString()],
    ['Ended', span.ended_at != null ? new Date(span.ended_at).toLocaleString() : '—'],
  );
  if (span.parallel_group != null && span.parallel_group !== '') {
    baseRows.push(['Parallel group', <code className="break-all">{span.parallel_group}</code>]);
  }
  if (span.kind.kind === 'llm_call') {
    baseRows.push(['Model', span.kind.begin.model_id], ['Provider', span.kind.begin.provider]);
    const effort = span.kind.begin.reasoning_effort;
    if (effort != null && effort !== '') {
      baseRows.push(['Thinking effort', effort]);
    }
    if (span.kind.begin.temperature !== null && span.kind.begin.temperature !== undefined) {
      baseRows.push(['Temperature', span.kind.begin.temperature.toString()]);
    }
    if (span.kind.result) {
      baseRows.push(
        ['Input tokens', (span.kind.result.input_tokens ?? 0).toLocaleString()],
        ['Output tokens', (span.kind.result.output_tokens ?? 0).toLocaleString()],
      );
      const cached = span.kind.result.cached_input_tokens ?? 0;
      const cacheCreate = span.kind.result.cache_creation_input_tokens ?? 0;
      if (cached > 0 || cacheCreate > 0) {
        baseRows.push(['Cache reads', cached.toLocaleString()]);
        if (cacheCreate > 0) {
          baseRows.push(['Cache writes', cacheCreate.toLocaleString()]);
        }
      }
    }
    if (span.kind.begin.tools) {
      baseRows.push(['Tools offered', span.kind.begin.tools.count.toLocaleString()]);
    }
  } else {
    baseRows.push(['Tool name', span.kind.begin.tool_name]);
    if (span.kind.begin.triggered_by) {
      baseRows.push([
        'Triggered by',
        <code className="break-all">
          {span.kind.begin.triggered_by.llm_span_id} ({span.kind.begin.triggered_by.tool_use_id})
        </code>,
      ]);
    }
  }
  return (
    <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-4 wrap-anywhere tabular-nums gap-y-3 text-[13px]">
      {baseRows.map(([k, v], i) => (
        <div key={`${k}-${i}`} className="contents">
          <dt className="font-medium text-ink-soft">{k}</dt>
          <dd className="break-all">{v}</dd>
        </div>
      ))}
    </dl>
  );
}

/**
 * What the model was allowed to call on this iteration — the other half of
 * "what did the LLM see", beside the input messages.
 *
 * The schemas are fetched by hash rather than shipped inside the span (a
 * session-stable set would otherwise be re-sent per call), so this renders a
 * loading state on first open and is instant for every span afterwards.
 */
function ToolsTab({
  reference,
  tools,
  loading,
}: {
  reference: LlmToolSetRef;
  tools: LlmToolDefinition[] | undefined;
  loading: boolean;
}) {
  const [query, setQuery] = useState('');
  const q = query.trim().toLowerCase();
  const shown = useMemo(
    () =>
      q === ''
        ? (tools ?? [])
        : (tools ?? []).filter(
            (t) => t.name.toLowerCase().includes(q) || t.description.toLowerCase().includes(q),
          ),
    [tools, q],
  );

  if (tools == null) {
    return loading ? (
      <div className="text-ink-soft text-[13px] italic flex items-center gap-2">
        <RiLoader4Line className="animate-spin" /> Loading {reference.count} tool
        {reference.count === 1 ? '' : 's'}…
      </div>
    ) : (
      <div className="text-ink-soft text-[13px]">
        The {reference.count} tool{reference.count === 1 ? '' : 's'} this call offered are no longer
        stored (set <code className="break-all">{reference.hash.slice(0, 12)}</code>).
      </div>
    );
  }

  return (
    <div className="space-y-3">
      <div className="flex items-center gap-2">
        <SearchBox
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          placeholder="Filter tools…"
          className="min-w-0 !px-3"
        />
        <span className="shrink-0 text-xs text-ink-soft">
          {shown.length === tools.length ? tools.length : `${shown.length}/${tools.length}`}
        </span>
      </div>
      {shown.map((t) => (
        <details key={t.name} className="border border-line rounded-md bg-canvas">
          <summary className="cursor-pointer px-3 py-2">
            <span className="font-medium text-[13px] text-accent break-all">{t.name}</span>
            {t.description !== '' && (
              <div className="mt-1 text-[13px] text-ink-soft whitespace-pre-wrap break-words">
                {t.description}
              </div>
            )}
          </summary>
          <pre className="border-t border-line px-3 py-2 whitespace-pre-wrap break-all font-mono text-xs bg-canvas">
            {safeJson(t.parameters_schema)}
          </pre>
        </details>
      ))}
      {shown.length === 0 && <div className="text-ink-soft text-[13px] italic">No match.</div>}
    </div>
  );
}

function ToolEventRow({ action, payload }: { action: string; payload: ToolEventPayload }) {
  if (payload.type === 'phase') {
    return (
      <div className="flex items-baseline justify-between text-[13px] gap-3">
        <span className="break-all">{action}</span>
        <span className="font-medium tabular-nums shrink-0">{payload.duration_ms} ms</span>
      </div>
    );
  }
  if (payload.type === 'http_fetch') {
    return (
      <div className="space-y-1 text-[13px]">
        <div className="flex items-baseline justify-between gap-3">
          <span className="break-all">{action}</span>
          <span className="font-medium tabular-nums shrink-0">
            {payload.status} · {payload.bytes} B
          </span>
        </div>
        {payload.content_type != null && <div className="text-ink-soft break-all">{payload.content_type}</div>}
        {payload.body_preview != null && payload.body_preview !== '' && (
          <details>
            <summary className="cursor-pointer text-xs font-medium text-ink-soft">
              Body preview ({payload.body_preview.length} chars)
            </summary>
            <pre className="mt-1 whitespace-pre-wrap break-all text-xs text-ink-soft">{payload.body_preview}</pre>
          </details>
        )}
      </div>
    );
  }
  if (payload.type === 'parse_failure') {
    return (
      <div className="space-y-1 text-[13px]">
        <div className="flex items-baseline justify-between gap-3">
          <span className="break-all">{action}</span>
          <span className="font-medium shrink-0 text-warn">parse failed</span>
        </div>
        <pre className="mt-1 whitespace-pre-wrap break-all text-xs text-ink-soft">{payload.command}</pre>
      </div>
    );
  }
  return (
    <div className="space-y-1 text-[13px]">
      <div className="flex items-baseline justify-between gap-3">
        <span className="break-all">{action}</span>
        <span className="font-medium break-all text-right">{payload.model}</span>
      </div>
      <details>
        <summary className="cursor-pointer text-xs font-medium text-ink-soft">
          Input ({payload.input.length} chars)
        </summary>
        <pre className="mt-1 whitespace-pre-wrap break-all text-xs text-ink-soft">{payload.input}</pre>
      </details>
      <details>
        <summary className="cursor-pointer text-xs font-medium text-ink-soft">
          Output ({payload.output.length} chars)
        </summary>
        <pre className="mt-1 whitespace-pre-wrap break-all text-xs text-ink-soft">{payload.output}</pre>
      </details>
    </div>
  );
}

function EventsTab({ events }: { events: SpanEvent[] }) {
  if (events.length === 0) {
    return <div className="text-ink-soft text-[13px]">No events.</div>;
  }
  return (
    <div className="space-y-3">
      {events.map((e) => (
        <div key={`${e.span_id}-${e.seq}`} className="border border-line rounded-md p-3 bg-canvas">
          <div className="flex items-center justify-between mb-2">
            <span className="font-medium text-xs">
              {e.kind.kind === 'sanitize_hit'
                ? 'sanitize hit'
                : e.kind.kind === 'approval'
                  ? 'approval'
                  : e.kind.kind === 'question'
                    ? 'question'
                    : e.kind.payload.type === 'phase'
                      ? 'timer'
                      : e.kind.payload.type === 'http_fetch'
                        ? 'http fetch'
                        : 'llm call'}
            </span>
            <span className="text-ink-soft text-xs">{formatTime(e.at)}</span>
          </div>
          {e.kind.kind === 'sanitize_hit' ? (
            <div className="space-y-2">
              <div className="text-[13px]">
                {e.kind.hits_count} {e.kind.hits_count === 1 ? 'hit' : 'hits'}
              </div>
              <div className="flex flex-wrap gap-1">
                {e.kind.kinds.map((k, i) => (
                  <SanitizeChip key={i} kind={k} />
                ))}
              </div>
              {e.kind.placeholder_ids.length > 0 && (
                <details>
                  <summary className="cursor-pointer text-xs font-medium text-ink-soft">
                    Placeholder IDs ({e.kind.placeholder_ids.length})
                  </summary>
                  <ul className="mt-1 text-xs text-ink-soft space-y-0.5">
                    {e.kind.placeholder_ids.map((p, i) => (
                      <li key={i} className="break-all">
                        {p}
                      </li>
                    ))}
                  </ul>
                </details>
              )}
            </div>
          ) : e.kind.kind === 'approval' ? (
            <div className="space-y-1 text-[13px]">
              <div>
                Decision:{' '}
                <span
                  className={`font-medium ${
                    e.kind.decision === 'approve'
                      ? 'text-ok'
                      : e.kind.decision === 'approve_always'
                        ? 'text-ok'
                        : 'text-err'
                  }`}
                >
                  {e.kind.decision.replace('_', ' ')}
                </span>
              </div>
              <div className="text-ink-soft break-all">
                {e.kind.resource.kind}:{' '}
                {e.kind.resource.kind === 'read_file' || e.kind.resource.kind === 'write_file'
                  ? e.kind.resource.path
                  : e.kind.resource.kind === 'http'
                    ? e.kind.resource.host
                    : e.kind.resource.command}
              </div>
            </div>
          ) : e.kind.kind === 'question' ? (
            <div className="text-[13px]">
              Outcome:{' '}
              <span
                className={`font-medium ${
                  e.kind.outcome === 'answered'
                    ? 'text-ok'
                    : e.kind.outcome === 'declined'
                      ? 'text-warn'
                      : 'text-err'
                }`}
              >
                {e.kind.outcome}
              </span>
            </div>
          ) : (
            <ToolEventRow action={e.kind.action} payload={e.kind.payload} />
          )}
        </div>
      ))}
    </div>
  );
}

function SpanDetailPanel({
  span,
  order,
  messageLog,
  tab,
  onTabChange,
  onJumpToLlm,
  onDrillIn,
  toolSets,
  loadingToolSets,
  spanContexts,
  loadingContexts,
  onRetryContext,
  focusedMessage,
  onJumpToPiece,
}: {
  span: Span;
  order: SpanOrder | null;
  messageLog: SessionMessageRow[];
  tab: DetailTab;
  onTabChange: (t: DetailTab) => void;
  onJumpToLlm: (id: string) => void;
  onDrillIn: (id: string) => void;
  toolSets: ToolSetCache;
  loadingToolSets: Set<string>;
  spanContexts: SpanContextCache;
  loadingContexts: Set<string>;
  onRetryContext: (spanId: string) => void;
  focusedMessage: number | null;
  onJumpToPiece: (segment: ScaledSegment) => void;
}) {
  const visual = spanVisualOf(span);
  const Icon = visual.icon;
  const events = span.events ?? [];
  const eventCount = events.length;
  const ms = durationMs(span);
  const toolSetRef = span.kind.kind === 'llm_call' ? (span.kind.begin.tools ?? null) : null;
  // A tab the current span doesn't have must not leave the panel blank when
  // the selection moves (the tab is a sticky URL param).
  const isLlmCall = span.kind.kind === 'llm_call';
  const labels: Record<DetailTab, string> = {
    io: 'Preview',
    meta: 'Metadata',
    context: 'Context',
    tools: `Tools (${toolSetRef?.count ?? 0})`,
    events: `Events (${eventCount})`,
    json: 'JSON',
  };
  const shownTab: DetailTab =
    (tab === 'tools' && toolSetRef == null) ||
    (tab === 'context' && !isLlmCall) ||
    (tab === 'events' && eventCount === 0)
      ? 'io'
      : tab;

  return (
    <div className="flex-1 min-h-0 flex flex-col">
      <div className="flex flex-col border-b border-line bg-surface">
        <div className="flex items-center p-4 pb-2">
          <div className="flex items-center gap-3 min-w-0">
            <div className={`size-9 rounded-xl flex items-center justify-center shrink-0 ${visual.bg}`}>
              <Icon className={`${visual.accent} text-xl`} />
            </div>
            <div className="min-w-0">
              <h3 className="font-medium leading-tight text-[1rem] truncate">
                {span.kind.kind === 'llm_call' ? span.kind.begin.model_id : span.kind.begin.tool_name}
              </h3>
              <div className="text-ink-soft text-[13px] truncate">
                <span className={`font-medium ${visual.accent}`}>{visual.label}</span>
                {order && ` ${order.turn}.${order.step}.${order.span}`} · {formatDuration(ms)} · {formatTime(span.started_at)}
              </div>
            </div>
          </div>
        </div>
        <div className="flex flex-wrap gap-x-3 gap-y-1 px-4 -mb-px">
          {DETAIL_TABS.map((t) => {
            if (t === 'events' && eventCount === 0) return null;
            if (t === 'tools' && toolSetRef == null) return null;
            if (t === 'context' && !isLlmCall) return null;
            const active = t === shownTab;
            return (
              <button
                type="button"
                key={t}
                aria-pressed={active}
                onClick={() => onTabChange(t)}
                className={`whitespace-nowrap py-2 font-medium text-[13px] border-b-2 transition-colors ${
                  active ? 'border-accent text-accent' : 'border-transparent text-ink-soft hover:text-ink'
                }`}
              >
                {labels[t]}
              </button>
            );
          })}
        </div>
      </div>

      <div key={span.id + shownTab} className="flex-1 min-h-0 overflow-y-auto p-4">
        {shownTab === 'io' &&
          (span.kind.kind === 'llm_call' ? (
            <LlmCallDetail span={span} messageLog={messageLog} focusIndex={focusedMessage} />
          ) : (
            <ToolCallDetail
              span={span}
              messageLog={messageLog}
              onJumpToLlm={onJumpToLlm}
              onDrillIn={onDrillIn}
            />
          ))}
        {shownTab === 'json' && <TraceJson value={span} />}
        {shownTab === 'meta' && <MetaTab span={span} order={order} />}
        {shownTab === 'tools' && toolSetRef != null && (
          <ToolsTab
            reference={toolSetRef}
            tools={toolSets.get(toolSetRef.hash)}
            loading={loadingToolSets.has(toolSetRef.hash)}
          />
        )}
        {shownTab === 'context' && isLlmCall && (
          <ContextTab
            context={spanContexts.get(span.id)}
            loading={loadingContexts.has(span.id)}
            onRetry={() => onRetryContext(span.id)}
            onJump={onJumpToPiece}
          />
        )}
        {shownTab === 'events' && <EventsTab events={events} />}
      </div>
    </div>
  );
}

// ── Step-level detail (no span selected) ─────────────────────────────

function StepDetail({
  rs,
  order,
  turnId,
  onSelectSpan,
}: {
  rs: ReplayStep;
  order: StepOrder | null;
  turnId: string;
  onSelectSpan: (turnId: string, spanId: string) => void;
}) {
  const { step, spans } = rs;
  const visual = stepVisual(step.kind.kind);
  const Icon = visual.icon;
  const ms = durationMs(step);
  const tokens = sumLlmTokens(spans);
  const failureReason =
    step.outcome.outcome === 'failed'
      ? step.outcome.reason
      : step.outcome.outcome === 'cancelled'
        ? `cancelled (${step.outcome.reason})`
        : null;

  return (
    <div className="flex-1 min-h-0 flex flex-col">
      <div className="flex items-center gap-3 min-w-0 p-4 border-b border-line bg-surface">
        <div className={`size-9 rounded-xl flex items-center justify-center shrink-0 ${visual.bg}`}>
          <Icon className={`${visual.accent} text-xl`} />
        </div>
        <div className="min-w-0">
          <h3 className="font-medium leading-tight text-[1rem] truncate">
            {order ? `${visual.label} ${order.turn}.${order.step}` : visual.label}
          </h3>
          <div className="text-ink-soft text-[13px] flex items-center gap-2">
            <OutcomeBadge state={step.outcome} /> • {formatDuration(ms)}
          </div>
        </div>
      </div>

      <div className="flex-1 min-h-0 overflow-y-auto p-4 space-y-5">
        <section>
          <h4 className="text-sm font-medium mb-2">Summary</h4>
          <div className="text-[13px] text-ink-soft break-all">{stepSummaryText(step, spans)}</div>
        </section>

        <section>
          <h4 className="text-sm font-medium mb-2">
            Usage
          </h4>
          <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-4 wrap-anywhere tabular-nums gap-y-2 text-[13px]">
            <dt className="font-medium text-ink-soft">Step ID</dt>
            <dd className="break-all">
              <code>{step.id}</code>
            </dd>
            {order && (
              <>
                <dt className="font-medium text-ink-soft">Order</dt>
                <dd>
                  {order.turn}.{order.step} · step {order.step} of {order.stepTotal}
                </dd>
              </>
            )}
            <dt className="font-medium text-ink-soft">Duration</dt>
            <dd>{formatDuration(ms)}</dd>
            <dt className="font-medium text-ink-soft">Input tokens</dt>
            <dd>{tokens.input.toLocaleString()}</dd>
            <dt className="font-medium text-ink-soft">Output tokens</dt>
            <dd>{tokens.output.toLocaleString()}</dd>
            {(tokens.cached > 0 || tokens.cacheCreate > 0) && (
              <>
                <dt className="font-medium text-ink-soft">Cache reads</dt>
                <dd>{tokens.cached.toLocaleString()}</dd>
                {tokens.cacheCreate > 0 && (
                  <>
                    <dt className="font-medium text-ink-soft">Cache writes</dt>
                    <dd>{tokens.cacheCreate.toLocaleString()}</dd>
                  </>
                )}
              </>
            )}
            <dt className="font-medium text-ink-soft">Total tokens</dt>
            <dd className="text-accent font-medium">{(tokens.input + tokens.output).toLocaleString()}</dd>
          </dl>
        </section>

        {failureReason != null && (
          <section>
            <h4 className="text-sm font-medium mb-2 text-err">
              Failure reason
            </h4>
            <div className="text-[13px] bg-err/5 border border-err/20 rounded-xl p-3 whitespace-pre-wrap break-all text-err">
              {failureReason}
            </div>
          </section>
        )}

        {spans.length > 0 && (
          <section>
            <h4 className="text-sm font-medium mb-2">
              Spans ({spans.length})
            </h4>
            <div className="space-y-2">
              {spans.map((s, i) => {
                const sv = spanVisualOf(s);
                const SvIcon = sv.icon;
                const title = s.kind.kind === 'llm_call' ? s.kind.begin.model_id : s.kind.begin.tool_name;
                const spanTokens = sumLlmTokens([s]);
                return (
                  <button
                    key={s.id}
                    type="button"
                    onClick={() => onSelectSpan(turnId, s.id)}
                    className="w-full text-left flex items-center gap-3 px-3 py-2 border border-line rounded-md bg-surface hover:bg-hover hover:shadow-card transition-all"
                  >
                    <span className="shrink-0 text-xs font-medium text-ink-soft tabular-nums">
                      {order ? `${order.turn}.${order.step}.${i + 1}` : `${i + 1}`}
                    </span>
                    <div className={`w-8 h-8 rounded-full border border-line flex items-center justify-center shrink-0 ${sv.bg}`}>
                      <SvIcon className={`${sv.accent} text-base`} />
                    </div>
                    <div className="flex-1 min-w-0">
                      <div className="font-medium text-[13px] truncate">{title}</div>
                      <div className="text-xs text-ink-soft">{sv.label}</div>
                    </div>
                    {spanTokens.input + spanTokens.output > 0 && (
                      <span className="shrink-0 text-xs text-ink-soft tabular-nums">
                        ↑{formatTok(spanTokens.input)} ↓{formatTok(spanTokens.output)}
                      </span>
                    )}
                    <OutcomeBadge state={s.outcome} />
                  </button>
                );
              })}
            </div>
          </section>
        )}
      </div>
    </div>
  );
}

// ── Turn-level summary (default detail) ───────────────────────────────

function TurnSummaryPanel({
  summary,
  trace,
  traceLoading,
  messageLog,
  turnMessages,
  externalAgent,
  turnIndex,
  interjections,
}: {
  summary: TraceTurnSummary | undefined;
  trace: TurnTrace | undefined;
  traceLoading: boolean;
  messageLog: SessionMessageRow[];
  /** Just this turn's slice of the transcript — the only input an external
   *  turn has, since it records no LLM span to read a prompt off. */
  turnMessages: SessionMessageRow[];
  externalAgent: ExternalAgentKind | null | undefined;
  turnIndex: number;
  interjections: SessionMessageRow[];
}) {
  const interjectionCount = interjections.length;
  if (!summary) {
    return <div className="flex-1 min-h-0 p-5 text-ink-soft italic text-[13px]">No turn available.</div>;
  }
  const { input, output, cached, cacheCreate } = turnTokens(summary, trace);
  const total = input + output;
  // An external turn has no LLM span to read the prompt off, so the task it was
  // given is the first user row of its own transcript — otherwise the panel
  // says "no user input recorded" over a transcript that opens with it.
  const inputText =
    trace && trace.steps.length > 0
      ? turnInputText(trace, messageLog)
      : transcriptInputText(turnMessages);
  const outputText = trace ? turnOutputText(trace) : null;
  let llmCount = 0;
  let toolCount = 0;
  if (trace) {
    for (const rs of trace.steps) {
      for (const span of rs.spans) {
        if (span.kind.kind === 'llm_call') llmCount += 1;
        else toolCount += 1;
      }
    }
  }
  const stepCount = trace?.steps.length ?? 0;
  const durMs = turnDurationMs(summary, trace);
  const queuedMs = turnQueuedMs(summary);

  return (
    <div className="flex-1 min-h-0 flex flex-col">
      <div className="border-b border-line bg-surface p-4">
        <div className="flex items-center gap-3 min-w-0">
          <div className="size-9 rounded-xl flex items-center justify-center shrink-0 bg-brand/10">
            <RiCpuLine className="text-accent text-xl" />
          </div>
          <div className="min-w-0">
            <h3 className="font-medium leading-tight text-[1rem] truncate">
              {turnIndex >= 0 ? `Turn #${turnIndex + 1}` : 'Turn overview'}
            </h3>
            <div className="text-ink-soft text-[13px] truncate">
              {externalAgent != null && `${externalAgentLabel(externalAgent)} · `}
              {summary.turn_status_kind}
              {trace
                ? ` • ${stepCount} ${stepCount === 1 ? 'step' : 'steps'} • ${formatDuration(durMs)}`
                : traceLoading
                  ? ' • loading…'
                  : ` • ${formatDuration(durMs)}`}
            </div>
            {summary.turn_input_kind === 'super_agent_run' && (
              <p className="mt-1 text-xs text-ink-soft">
                Cancelling this turn interrupts one attempt. The Work may retry.
                Cancel the Work in Personal Agent to stop future attempts.
              </p>
            )}
            {interjectionCount > 0 && (
              <div
                title="This turn folded in mid-turn user message(s) (steering)"
                className="mt-1 inline-flex items-center gap-1 rounded-lg bg-warn/10 px-1.5 py-0.5 text-xs font-medium text-warn"
              >
                <RiCornerDownLeftLine className="text-[13px]" />
                {interjectionCount} interjection{interjectionCount === 1 ? '' : 's'}
              </div>
            )}
          </div>
        </div>
      </div>

      <div className="flex-1 min-h-0 overflow-y-auto p-4 space-y-5">
        <section>
          <h4 className="text-sm font-medium mb-2">Input</h4>
          {inputText != null && inputText !== '' ? (
            <pre className="trace-block font-sans text-sm max-h-72 overflow-y-auto">
              {inputText}
            </pre>
          ) : traceLoading ? (
            <div className="text-ink-soft text-[13px] italic flex items-center gap-2">
              <RiLoader4Line className="animate-spin" /> Loading turn…
            </div>
          ) : (
            <div className="text-ink-soft text-[13px] italic">No user input recorded.</div>
          )}
        </section>

        {interjectionCount > 0 && (
          <section>
            <h4 className="flex items-center gap-1.5 text-sm font-medium mb-2 text-warn">
              <RiCornerDownLeftLine className="text-sm" />
              Interjections ({interjectionCount})
            </h4>
            <div className="space-y-2">
              {interjections.map((r) => (
                <div key={r.ordinal} className="rounded-xl bg-warn/5 p-3">
                  <div className="mb-1 text-xs text-warn">
                    {formatTime(r.created_at)}
                  </div>
                  <pre className="whitespace-pre-wrap wrap-anywhere text-sm text-ink font-sans max-h-48 overflow-y-auto">
                    {contentText(r.message.content) || '[no text]'}
                  </pre>
                </div>
              ))}
            </div>
          </section>
        )}

        <section>
          <h4 className="text-sm font-medium mb-2">Output</h4>
          {outputText != null && outputText !== '' ? (
            <pre className="trace-block font-sans text-sm max-h-72 overflow-y-auto">
              {outputText}
            </pre>
          ) : traceLoading ? (
            <div className="text-ink-soft text-[13px] italic flex items-center gap-2">
              <RiLoader4Line className="animate-spin" /> Loading turn…
            </div>
          ) : (
            <div className="text-ink-soft text-[13px] italic">
              {summary.turn_status_kind === 'completed' ? 'No output text.' : 'Awaiting final output…'}
            </div>
          )}
        </section>

        <section>
          <h4 className="text-sm font-medium mb-2">Activity</h4>
          <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-6 gap-y-2.5 rounded-xl border border-line p-3.5 text-[13px] wrap-anywhere tabular-nums">
            <dt className="font-medium text-ink-soft">Turn ID</dt>
            <dd className="break-all">
              <code>{summary.turn_id}</code>
            </dd>
            <dt className="font-medium text-ink-soft">Status</dt>
            <dd>{summary.turn_status_kind}</dd>
            <dt className="font-medium text-ink-soft">Duration</dt>
            <dd>{formatDuration(durMs)}</dd>
            {queuedMs !== null && queuedMs > 0 && (
              <>
                <dt className="font-medium text-ink-soft">Queued</dt>
                <dd>{formatDuration(queuedMs)}</dd>
              </>
            )}
            <dt className="font-medium text-ink-soft">Steps</dt>
            <dd>{stepCount}</dd>
            <dt className="font-medium text-ink-soft">LLM calls</dt>
            <dd>{llmCount}</dd>
            <dt className="font-medium text-ink-soft">Tool calls</dt>
            <dd>{toolCount}</dd>
            {interjectionCount > 0 && (
              <>
                <dt className="font-medium text-ink-soft">Interjections</dt>
                <dd className="text-warn font-medium">{interjectionCount}</dd>
              </>
            )}
            <dt className="font-medium text-ink-soft">Input tokens</dt>
            <dd>{input.toLocaleString()}</dd>
            <dt className="font-medium text-ink-soft">Output tokens</dt>
            <dd>{output.toLocaleString()}</dd>
            {(cached > 0 || cacheCreate > 0) && (
              <>
                <dt className="font-medium text-ink-soft">Cache reads</dt>
                <dd>{cached.toLocaleString()}</dd>
                {cacheCreate > 0 && (
                  <>
                    <dt className="font-medium text-ink-soft">Cache writes</dt>
                    <dd>{cacheCreate.toLocaleString()}</dd>
                  </>
                )}
              </>
            )}
            <dt className="font-medium text-ink-soft">Total tokens</dt>
            <dd className="text-accent font-medium">{total.toLocaleString()}</dd>
          </dl>
        </section>

        <section className="text-[13px] text-ink-soft italic">
          {externalAgent != null
            ? 'This backend runs its own loop out of process — the tree shows its transcript instead of a step tree. Select a row there for its full text.'
            : 'Select a step or span in the tree to inspect its inputs, outputs, and metadata.'}
        </section>
      </div>
    </div>
  );
}

/**
 * Detail for one row of an external agent's transcript — the counterpart of
 * `SpanDetailPanel` for a backend that records no spans. The transcript itself
 * lives in the tree; this is the full text of whichever row is selected.
 */
function TranscriptNodePanel({
  node,
  externalAgent,
}: {
  node: TranscriptNode;
  externalAgent: ExternalAgentKind | null | undefined;
}) {
  const visual = TRANSCRIPT_VISUALS[node.kind];
  const Icon = visual.icon;
  return (
    <div className="flex-1 min-h-0 flex flex-col">
      <div className="flex items-center gap-3 min-w-0 p-4 border-b border-line bg-surface">
        <div className={`size-9 rounded-xl flex items-center justify-center shrink-0 ${visual.bg}`}>
          <Icon className={`${visual.accent} text-xl`} />
        </div>
        <div className="min-w-0">
          <h3 className="font-medium leading-tight text-[1rem] truncate">{node.title}</h3>
          <div className="text-ink-soft text-[13px] truncate">
            {externalAgent != null ? `${externalAgentLabel(externalAgent)} · ` : ''}#{node.ordinal} ·{' '}
            {formatTime(node.created_at)}
          </div>
        </div>
      </div>
      <div className="flex-1 min-h-0 overflow-y-auto p-4 space-y-5">
        {node.tool ? (
          <>
            <section>
              <h4 className="text-sm font-medium mb-2">
                Params
              </h4>
              <pre className="trace-block max-h-80 overflow-y-auto">
                {safeJson(node.tool.input)}
              </pre>
            </section>
            <section>
              <h4 className="text-sm font-medium mb-2">
                Result
              </h4>
              {node.tool.output != null ? (
                <pre className="trace-block max-h-[32rem] overflow-y-auto">
                  {node.tool.output}
                </pre>
              ) : (
                <div className="text-ink-soft text-[13px] italic flex items-center gap-2">
                  <RiLoader4Line className="animate-spin" /> Still running…
                </div>
              )}
            </section>
          </>
        ) : (
          <section>
            <h4 className="text-sm font-medium mb-2">
              {visual.label}
            </h4>
            <pre className="trace-block">
              {node.text || '[no text]'}
            </pre>
          </section>
        )}
        <section className="text-[13px] text-ink-soft italic">
          This backend runs its own loop out of process, so baybo records its
          messages rather than a step/span tree.
        </section>
      </div>
    </div>
  );
}

function safeJson(value: unknown): string {
  if (value == null) return '[none]';
  try {
    return JSON.stringify(value, null, 2);
  } catch {
    return String(value);
  }
}

// ── Interjection index ───────────────────────────────────────────────

// Precomputed lookup over a session's transcript so the per-span interjection
// count is O(log N) instead of rebuilding + re-scanning the whole message log
// for every LLM span on every poll tick.
interface InterjectionIndex {
  // Interjection rows in ascending ordinal order (a small subset), carrying
  // just what the hydration window predicate needs.
  entries: { ordinal: number; supersededBy: number | null }[];
  // Every row's ordinal (ascending) paired with a running max of its parsed
  // created-at — the input for the hydration epoch guard.
  ordinals: number[];
  prefixMaxCreated: number[];
}

function buildInterjectionIndex(log: SessionMessageRow[]): InterjectionIndex {
  const ordered = [...log].sort((a, b) => a.ordinal - b.ordinal);
  const entries: { ordinal: number; supersededBy: number | null }[] = [];
  const ordinals: number[] = [];
  const prefixMaxCreated: number[] = [];
  let running = Number.NEGATIVE_INFINITY;
  for (const row of ordered) {
    const createdMs = new Date(row.created_at).getTime();
    if (createdMs > running) running = createdMs;
    ordinals.push(row.ordinal);
    prefixMaxCreated.push(running);
    if (row.message.source === 'user_interjection') {
      entries.push({ ordinal: row.ordinal, supersededBy: row.superseded_by ?? null });
    }
  }
  return { entries, ordinals, prefixMaxCreated };
}

// Max parsed created-at over rows with ordinal ≤ `lastOrdinal`. Excluding
// superseded rows never lowers this (a superseded row predates its
// higher-ordinal replacement), so it equals the max over the reconstructed
// prefix — exactly what the hydration epoch guard tests.
function maxCreatedUpToOrdinal(index: InterjectionIndex, lastOrdinal: number): number {
  const { ordinals, prefixMaxCreated } = index;
  let lo = 0;
  let hi = ordinals.length - 1;
  let found = -1;
  while (lo <= hi) {
    const mid = (lo + hi) >> 1;
    if (ordinals[mid] <= lastOrdinal) {
      found = mid;
      lo = mid + 1;
    } else {
      hi = mid - 1;
    }
  }
  return found >= 0 ? prefixMaxCreated[found] : Number.NEGATIVE_INFINITY;
}

// Count of `user_interjection` messages an LLM span's resolved input folds in,
// without rebuilding the message list. Mirrors `resolveInputMessages` /
// `hydratePersistedInput`: the epoch guard drops the whole input (count 0) when
// the reconstructed prefix holds a row created after the span started;
// otherwise it is (in-window prefix interjections) + (suffix ones).
function interjectionInputCount(
  input: LlmCallInputs,
  spanStartedAt: string,
  index: InterjectionIndex,
): number {
  if (Array.isArray(input)) {
    return input.filter((m) => m.source === 'user_interjection').length;
  }
  const lastOrdinal = input.last_ordinal;
  const spanStart = new Date(spanStartedAt).getTime();
  if (maxCreatedUpToOrdinal(index, lastOrdinal) > spanStart) return 0;
  let count = (input.suffix ?? []).filter((m) => m.source === 'user_interjection').length;
  for (const e of index.entries) {
    if (e.ordinal > lastOrdinal) break;
    if (e.supersededBy == null || e.supersededBy > lastOrdinal) count++;
  }
  return count;
}

// ── Page ─────────────────────────────────────────────────────────────

export function TraceSessionPage() {
  const { id } = useParams<{ id: string }>();
  const [params, setParams] = useSearchParams();
  return (
    <TraceSessionView
      key={id}
      sessionId={id ?? ''}
      searchParams={params}
      onSelectionChange={(next) => setParams(next, { replace: true })}
    />
  );
}

interface TraceSessionViewProps {
  sessionId: string;
  searchParams: URLSearchParams;
  onSelectionChange: (params: URLSearchParams) => void;
  embedded?: boolean;
}

export function TraceSessionView({ sessionId, searchParams, onSelectionChange, embedded }: TraceSessionViewProps) {
  const navigate = useNavigate();
  const isMock = useMockMode();
  const client = useAdminClient();
  const { logout } = useAuth();

  const [overview, setOverview] = useState<TraceOverview | null>(null);
  const [lineage, setLineage] = useState<LineageSession[]>([]);
  // Lets the throttled lineage poll see what it currently holds without making
  // its effect depend on the state it sets.
  const lineageRef = useRef<LineageSession[]>([]);
  const [turnTraces, setTurnTraces] = useState<Map<string, TurnTrace>>(() => new Map());
  const [visibleTurns, setVisibleTurns] = useState(() => new Set<string>());
  const [turnErrors, setTurnErrors] = useState(() => new Map<string, string>());
  const [jumpTarget, setJumpTarget] = useState<JumpTarget | null>(null);
  const [loadAll, setLoadAll] = useState(false);
  const [loadingTurns, setLoadingTurns] = useState<Set<string>>(() => new Set());
  const [toolSets, setToolSets] = useState<ToolSetCache>(() => new Map());
  const [loadingToolSets, setLoadingToolSets] = useState<Set<string>>(() => new Set());
  const [spanContexts, setSpanContexts] = useState<SpanContextCache>(() => new Map());
  const [loadingContexts, setLoadingContexts] = useState<Set<string>>(() => new Set());
  // Which input message the context breakdown sent the reader to. Deliberately
  // NOT a URL param: it is a scroll position inside one tab, not a selection
  // anything else needs to agree with, and parking it in the URL would leave a
  // stale highlight behind every later navigation.
  const [focusedMessage, setFocusedMessage] = useState<number | null>(null);
  const [userToggles, setUserToggles] = useState<Map<string, boolean>>(() => new Map());
  const [overviewLoading, setOverviewLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [refreshKey, setRefreshKey] = useState(0);
  const [filterRaw, setFilterRaw] = useState('');
  const [filter, setFilter] = useState('');
  const [failuresOnly, setFailuresOnly] = useState(false);
  // Legend group to highlight across the minimap + tree (null = show all).
  const [highlight, setHighlight] = useState<TraceGroup | null>(null);

  // Lets the overview poll read the transcript it currently holds (its cursor +
  // supersede watermark) without making the fetch effect depend on `overview`
  // (which it sets — that would re-fire itself every tick).
  const overviewRef = useRef<TraceOverview | null>(null);
  overviewRef.current = overview;

  const inFlight = useRef<Set<string>>(new Set());

  // Debounce the tree filter text (matches TracesPage/LogsPage cadence).
  useEffect(() => {
    const t = window.setTimeout(() => setFilter(filterRaw), 250);
    return () => window.clearTimeout(t);
  }, [filterRaw]);
  const filtering = failuresOnly || filter.trim() !== '';

  const turnIdParam = searchParams.get('turn');
  const stepIdParam = searchParams.get('step');
  const spanIdParam = searchParams.get('span');
  const msgIdParam = searchParams.get('msg');
  const tabParam = DETAIL_TABS.find((tab) => tab === searchParams.get('tab')) ?? 'io';

  // Reset per-session caches when the session id changes.
  //
  // Declared BEFORE the fetch effects on purpose: React runs effects in
  // declaration order, so a reset placed after them would clear what they just
  // wrote on the very first pass. That is invisible whenever a fetch is async
  // (its setState lands later) and fatal when one is not — mock mode resolves
  // synchronously, and the lineage it set was being wiped before it ever
  // rendered.
  useEffect(() => {
    setTurnTraces(new Map());
    setUserToggles(new Map());
    setLineage([]);
    lineageRef.current = [];
    lastLineageFetch.current = 0;
    inFlight.current = new Set();
  }, [sessionId]);

  // Fetch the overview (session messages + turn summaries). A same-session poll
  // pulls only the transcript delta above the cursor it already holds
  // (`since_ordinal`); a fresh session or cold start pulls the full page.
  // `turns` is always the full (tiny) array — replaced, never merged.
  useEffect(() => {
    let cancelled = false;

    type OverviewFetch =
      | { status: 'ok'; overview: TraceOverview }
      | { status: 'error'; message: string }
      | { status: 'aborted' }; // cancelled or 401 (already logged out)

    async function fetchPage(sinceOrdinal: number | undefined): Promise<OverviewFetch> {
      const { data, error: apiError, response } = await client.GET('/v1/traces/{session_id}', {
        params: {
          path: { session_id: sessionId },
          query: sinceOrdinal != null ? { since_ordinal: sinceOrdinal } : undefined,
        },
      });
      if (cancelled) return { status: 'aborted' };
      if (response.status === 401) {
        logout();
        return { status: 'aborted' };
      }
      if (apiError || !response.ok) {
        return {
          status: 'error',
          message: (apiError as { error?: string } | undefined)?.error ?? `HTTP Error ${response.status}`,
        };
      }
      return { status: 'ok', overview: data as unknown as TraceOverview };
    }

    async function loadOverview() {
      if (!sessionId) return;
      if (isMock) {
        setOverview(getMockTraceOverview(sessionId));
        setError(null);
        setOverviewLoading(false);
        return;
      }
      const held = overviewRef.current;
      const sinceOrdinal = pollCursor(held, sessionId);

      setOverviewLoading(true);
      setError(null);
      try {
        const first = await fetchPage(sinceOrdinal);
        if (first.status === 'aborted') return;
        if (first.status === 'error') {
          setError(first.message);
          return;
        }
        const merged = mergeOverviewPage(held, first.overview, sinceOrdinal);
        if (merged.action === 'reload') {
          const full = await fetchPage(undefined);
          if (full.status === 'aborted') return;
          if (full.status === 'error') {
            setError(full.message);
            return;
          }
          setOverview(full.overview);
          return;
        }
        setOverview(merged.overview);
      } catch (e) {
        if (cancelled) return;
        setError(e instanceof Error ? `Network error: ${e.message}` : 'Network error contacting gateway');
      } finally {
        if (!cancelled) setOverviewLoading(false);
      }
    }
    void loadOverview();
    return () => {
      cancelled = true;
    };
  }, [client, isMock, logout, sessionId, refreshKey]);

  // Subagent descendants. Refreshed off the same `refreshKey` tick as the
  // overview so a subagent spawned mid-turn appears without a manual reload —
  // but rate-limited to the SLOW tier, because it is the expensive call in the
  // family: the server walks the lineage with ~4 store round trips per
  // descendant, and the set of subagents changes on the timescale of a spawn,
  // not of a token. The overview keeps the fast tier; this rides along at most
  // once per `POLL_TERMINAL_MS`.
  const lastLineageFetch = useRef(0);
  useEffect(() => {
    let cancelled = false;
    async function loadLineage() {
      if (!sessionId) return;
      const now = Date.now();
      if (lineageRef.current.length > 0 && now - lastLineageFetch.current < POLL_TERMINAL_MS) return;
      lastLineageFetch.current = now;
      if (isMock) {
        const rows = getMockTraceLineage(sessionId);
        lineageRef.current = rows;
        setLineage(rows);
        return;
      }
      try {
        const { data, error: apiError, response } = await client.GET('/v1/traces/{session_id}/lineage', {
          params: { path: { session_id: sessionId } },
        });
        if (cancelled) return;
        if (response.status === 401) {
          logout();
          return;
        }
        // Non-fatal: the tree still renders the root session's own trace.
        if (apiError || !response.ok) return;
        const rows = (data as unknown as TraceLineage).sessions;
        lineageRef.current = rows;
        setLineage(rows);
      } catch {
        // Ditto — a lineage failure must not blank the page.
      }
    }
    void loadLineage();
    return () => {
      cancelled = true;
    };
  }, [client, isMock, logout, sessionId, refreshKey]);

  // Resolve an `LlmCall` span's tool-set reference. Keyed by content hash, so
  // one fetch serves every span of every session on this page — and the cache
  // deliberately survives a session switch, since the same hash is the same
  // set by construction.
  const fetchToolSet = useCallback(
    async (hash: string) => {
      const key = `tools:${hash}`;
      if (inFlight.current.has(key)) return;
      inFlight.current.add(key);
      setLoadingToolSets((prev) => new Set(prev).add(hash));
      try {
        if (isMock) {
          const mock = getMockToolSet(hash);
          if (mock) setToolSets((prev) => new Map(prev).set(hash, mock.tools));
          return;
        }
        const { data, error: apiError, response } = await client.GET('/v1/traces/tool-sets/{hash}', {
          params: { path: { hash } },
        });
        if (response.status === 401) {
          logout();
          return;
        }
        // A 404 means the set was never stored (or was pruned). Non-fatal —
        // the tab says so rather than the page failing.
        if (apiError || !response.ok) return;
        setToolSets((prev) => new Map(prev).set(hash, (data as unknown as LlmToolSet).tools));
      } catch {
        // Ditto: a tool-set fetch failure must not blank the panel.
      } finally {
        inFlight.current.delete(key);
        setLoadingToolSets((prev) => {
          const next = new Set(prev);
          next.delete(hash);
          return next;
        });
      }
    },
    [client, isMock, logout],
  );

  // Break down one call's context. Server-side because the split needs a
  // tokenizer, and the input it tokenizes is the ordinal-referenced slice the
  // client holds only as a pointer. Cached per span and fetched only when the
  // tab is opened — it resolves both of the references the turn tree leaves
  // alone, so it is the most expensive read on this page.
  const fetchSpanContext = useCallback(
    async (owner: string, spanId: string) => {
      const key = `context:${spanId}`;
      if (inFlight.current.has(key)) return;
      inFlight.current.add(key);
      setLoadingContexts((prev) => new Set(prev).add(spanId));
      try {
        if (isMock) {
          const mock = getMockSpanContext(spanId);
          setSpanContexts((prev) => new Map(prev).set(spanId, mock));
          return;
        }
        const { data, error: apiError, response } = await client.GET(
          '/v1/traces/{session_id}/spans/{span_id}/context',
          { params: { path: { session_id: owner, span_id: spanId } } },
        );
        if (response.status === 401) {
          logout();
          return;
        }
        // Non-fatal: the tab offers a retry rather than the page failing.
        if (apiError || !response.ok) return;
        setSpanContexts((prev) => new Map(prev).set(spanId, data as unknown as SpanContext));
      } catch {
        // Ditto.
      } finally {
        inFlight.current.delete(key);
        setLoadingContexts((prev) => {
          const next = new Set(prev);
          next.delete(spanId);
          return next;
        });
      }
    },
    [client, isMock, logout],
  );

  const forest = useMemo(() => buildForest(lineage), [lineage]);

  // The parent page owns only this session's turns. Subagents are links to
  // their own trace pages, so their turns never enter this selection index.
  const turnIndex = useMemo(() => {
    const map = new Map<string, { turn: TraceTurnSummary; sessionId: string }>();
    for (const t of overview?.turns ?? []) map.set(t.turn_id, { turn: t, sessionId: overview?.session_id ?? '' });
    return map;
  }, [overview]);

  // Derive the active turn id from URL ∩ known turns. Default to the oldest
  // turn of the session being viewed.
  const activeTurnId =
    turnIdParam != null && turnIndex.has(turnIdParam) ? turnIdParam : (overview?.turns[0]?.turn_id ?? '');
  const activeTurnEntry = activeTurnId ? turnIndex.get(activeTurnId) : undefined;
  const activeTurnSummary = activeTurnEntry?.turn;
  const activeTurnTrace = activeTurnId ? turnTraces.get(activeTurnId) : undefined;
  const messageLog = useMemo(() => overview?.session_messages ?? [], [overview]);
  const activeMessageLog = messageLog;
  const activeExternalAgent = overview?.external_agent;

  // The active turn's own slice of its session's transcript — the same
  // partition the tree renders, so a selected row resolves to the same node
  // the reader clicked.
  const activeTurnMessages = useMemo(() => {
    if (activeTurnId === '') return [];
    return partitionTranscript(activeMessageLog, overview?.turns ?? []).get(activeTurnId) ?? [];
  }, [activeTurnId, activeMessageLog, overview?.turns]);
  const interjectionIndex = useMemo(() => buildInterjectionIndex(messageLog), [messageLog]);

  const requests = useMemo(() => new TurnRequests(
    async (turnId, signal) => {
      if (isMock) return getMockTurnTrace(sessionId, turnId) ?? null;
      const { data, error: apiError, response } = await client.GET('/v1/traces/{session_id}/turns/{turn_id}', {
        params: { path: { session_id: sessionId, turn_id: turnId } },
        signal,
      });
      if (response.status === 401) logout();
      if (apiError || !response.ok) throw new Error(apiError?.error ?? 'HTTP ' + response.status);
      return data as unknown as TurnTrace;
    },
    (loading, batch, errors) => {
      setTurnErrors(errors);
      setLoadingTurns(loading);
      if (batch.size > 0) {
        setTurnTraces((prev) => {
          const next = new Map(prev);
          for (const [id, trace] of batch) next.set(id, trace);
          return next;
        });
      }
    },
  ), [client, isMock, logout, sessionId]);

  useEffect(() => () => requests.cancel(), [requests]);

  const retryTurn = useCallback((turnId: string) => {
    const turn = turnIndex.get(turnId)?.turn;
    if (turn) requests.retry({ turnId, status: turn.turn_status_kind });
  }, [requests, turnIndex]);

  const lastPoll = useRef<TraceOverview | null>(null);
  useEffect(() => {
    if (!overview || overview.external_agent != null) return;
    const poll = lastPoll.current !== overview;
    lastPoll.current = overview;
    const all = filtering || loadAll;
    const wanted = new Set(neededTurnIds(overview.turns, userToggles, activeTurnId, visibleTurns));
    const jobs: TurnRequest[] = [];
    for (const { turn_id: turnId, turn_status_kind: status } of overview.turns) {
      const cached = turnTraces.has(turnId);
      const live = isTurnLive(status);
      const finalize = cached && !live && !requests.hasStatus(turnId, status);
      if (!all && !wanted.has(turnId) && !finalize && !(cached && live)) continue;
      if (requests.hasError(turnId) && !poll) continue;
      if (!cached || finalize || (poll && live)) jobs.push({ turnId, status });
    }
    requests.schedule(jobs, activeTurnId);
  }, [activeTurnId, filtering, loadAll, overview, requests, turnTraces, userToggles, visibleTurns]);

  // Interjections folded into each turn (the [started, ended) window contains
  // the interjection row's created_at). Turns run sequentially → unambiguous.
  const interjectionsByTurn = useMemo(() => {
    const byTurn = new Map<string, SessionMessageRow[]>();
    const interjections = (overview?.session_messages ?? []).filter((r) => r.message.source === 'user_interjection');
    if (interjections.length === 0) return byTurn;
    for (const turn of overview?.turns ?? []) {
      const startIso = turn.started_at ?? turn.created_at;
      if (!startIso) continue;
      const start = new Date(startIso).getTime();
      const end = turn.ended_at != null ? new Date(turn.ended_at).getTime() : Number.POSITIVE_INFINITY;
      const rows = interjections.filter((r) => {
        const t = new Date(r.created_at).getTime();
        return t >= start && t < end;
      });
      if (rows.length > 0) byTurn.set(turn.turn_id, rows);
    }
    return byTurn;
  }, [overview]);

  const interjectionCountByTurn = useMemo(() => {
    const counts = new Map<string, number>();
    for (const [tid, rows] of interjectionsByTurn) counts.set(tid, rows.length);
    return counts;
  }, [interjectionsByTurn]);

  // LLM-call spans whose input first folds in a mid-turn interjection — marked
  // across EVERY loaded turn (the tree renders spans for any expanded turn, not
  // just the active one). The monotonic count resets per turn.
  const interjectionSpanIds = useMemo(() => {
    const ids = new Set<string>();
    // Root turns ONLY. `interjectionIndex` is built from this session's
    // transcript, and a span's `Persisted.last_ordinal` indexes the ordinals of
    // the session that RECORDED it — scoring a subagent's span against the
    // parent's ordinals compares two unrelated numbering spaces and would mark
    // arbitrary child iterations as steered.
    const rootTurnIds = new Set((overview?.turns ?? []).map((t) => t.turn_id));
    for (const [turnId, trace] of turnTraces) {
      if (!rootTurnIds.has(turnId)) continue;
      const llmSpans: Span[] = [];
      for (const rs of trace.steps) {
        for (const span of rs.spans) {
          if (span.kind.kind === 'llm_call') llmSpans.push(span);
        }
      }
      llmSpans.sort((a, b) => new Date(a.started_at).getTime() - new Date(b.started_at).getTime());
      let seen = 0;
      let first = true;
      for (const span of llmSpans) {
        if (span.kind.kind !== 'llm_call') continue;
        // Counted off the precomputed index, NOT by rebuilding the message list
        // per span — that was O(spans × transcript) on every poll tick.
        const count = interjectionInputCount(span.kind.begin.input_messages, span.started_at, interjectionIndex);
        // Seed the baseline from the turn's FIRST LLM input: interjections
        // already carried in from earlier turns (persisted transcripts replay the
        // whole history) are not new to this turn, so only a count that RISES
        // above the baseline marks the iteration this turn's steering entered.
        if (first) {
          seen = count;
          first = false;
        } else if (count > seen) {
          ids.add(span.id);
        }
        seen = Math.max(seen, count);
      }
    }
    return ids;
  }, [turnTraces, interjectionIndex, overview]);

  // Polling — visibility-aware, two-tier. A single `refreshKey` bump refetches
  // the overview; that cascades (via `neededIds`) into refetching live turns.
  //
  // A running subagent keeps the page on the slow polling tier so its jump row
  // can settle from running to completed. It no longer selects the fast tier:
  // the child trace is not rendered here, so there is no streamed child data
  // for the parent page to chase every two seconds.
  const liveChildren = useMemo(() => liveSessions(forest).length > 0, [forest]);
  const activeIsLive =
    (!!activeTurnSummary && (isTurnLive(activeTurnSummary.turn_status_kind) || traceHasPendingSpan(activeTurnTrace)));
  const anyTurnLive = [...turnIndex.values()].some((e) => isTurnLive(e.turn.turn_status_kind));
  const polling = activeIsLive || anyTurnLive || liveChildren;

  useEffect(() => {
    if (isMock || !polling) return;
    const tick = () => {
      if (document.visibilityState !== 'visible') return;
      setRefreshKey((k) => k + 1);
    };
    const cadence = activeIsLive ? POLL_ACTIVE_MS : POLL_TERMINAL_MS;
    const t = window.setInterval(tick, cadence);
    return () => window.clearInterval(t);
  }, [isMock, polling, activeIsLive]);

  // When the selection changes via URL — deep link, breadcrumb, jump-to-llm,
  // back/forward — drop any stale collapse override on its ancestors so the
  // selected node is revealed (the design's "URL-selected node auto-expands its
  // ancestors"). Keyed on the URL params only, NOT on turnTraces, so a poll
  // refetch never re-expands a node the user deliberately collapsed.
  useEffect(() => {
    setUserToggles((prev) => {
      const ancestors: string[] = [];
      if (turnIdParam != null) ancestors.push(turnIdParam);
      if (stepIdParam != null) ancestors.push(stepIdParam);
      if (spanIdParam != null) {
        const owning = findSpan(turnTraces.get(activeTurnId), spanIdParam)?.stepId;
        if (owning != null) ancestors.push(owning);
      }
      if (!ancestors.some((a) => prev.has(a))) return prev;
      const next = new Map(prev);
      for (const a of ancestors) next.delete(a);
      return next;
    });
    // `turnTraces` is read as a snapshot, deliberately NOT a dep: re-running on
    // every poll refetch would re-expand a node the user just collapsed.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [turnIdParam, stepIdParam, spanIdParam, activeTurnId]);

  const updateUrl = useCallback(
    (
      next: Partial<{
        turn: string | null;
        step: string | null;
        span: string | null;
        msg: string | null;
        child: string | null;
        tab: string | null;
      }>,
    ) => {
      const sp = new URLSearchParams(searchParams);
      for (const [k, v] of Object.entries(next)) {
        if (v == null || v === '') sp.delete(k);
        else sp.set(k, v);
      }
      onSelectionChange(sp);
    },
    [searchParams, onSelectionChange],
  );

  const handleToggle = useCallback((nodeId: string, currentlyOpen: boolean) => {
    // Persist the flip of the *displayed* state — the tree passes the current
    // open state so a default-expanded (failure-path) node collapses on click
    // and a default-collapsed node expands, both correctly.
    setUserToggles((prev) => new Map(prev).set(nodeId, !currentlyOpen));
  }, []);

  // Every selection handler clears the other selection kinds — the detail
  // panel shows exactly one thing, so leaving a stale `?msg` beside a fresh
  // `?span` would make the URL disagree with the highlighted row.
  const handleSelectTurn = useCallback(
    (turnId: string) => updateUrl({ turn: turnId, step: null, span: null, msg: null, child: null }),
    [updateUrl],
  );
  // A turn anchor is a "take me to this turn" action, so it must clear an active
  // filter — otherwise the filter can hide the very turn it just selected and the
  // tree shows nothing while the detail panel switches.
  const handleJumpToTurn = useCallback(
    (turnId: string) => {
      setFailuresOnly(false);
      setFilterRaw('');
      setFilter('');
      handleSelectTurn(turnId);
    },
    [handleSelectTurn],
  );

  const handleSelectStep = useCallback(
    (turnId: string, stepId: string) => updateUrl({ turn: turnId, step: stepId, span: null, msg: null, child: null }),
    [updateUrl],
  );
  const handleSelectSpan = useCallback(
    (turnId: string, spanId: string) =>
      updateUrl({ turn: turnId, span: spanId, step: null, msg: null, child: null, tab: tabParam }),
    [tabParam, updateUrl],
  );
  const handleSelectMessage = useCallback(
    (turnId: string, nodeId: string) =>
      updateUrl({ turn: turnId, msg: nodeId, step: null, span: null, child: null }),
    [updateUrl],
  );
  const handleJumpToLlm = useCallback(
    (llmSpanId: string) => {
      updateUrl({ span: llmSpanId, step: null });
      scrollToAnchor(traceSelector({ turnId: activeTurnId, spanId: llmSpanId }), 'center');
    },
    [activeTurnId, updateUrl],
  );

  // Child traces are separate pages; the parent tree renders only this jump.
  const handleDrillIntoChild = useCallback(
    (childSessionId: string) => navigate(`/traces/${encodeURIComponent(childSessionId)}${isMock ? '?mock=true' : ''}`),
    [navigate, isMock],
  );

  const handleManualRefresh = useCallback(() => setRefreshKey((k) => k + 1), []);

  // A pasted step/span id is "take me there", not a search term. The text
  // filter is the entry point on purpose: it already forces every turn's tree
  // to load, which is what lets an id resolve anywhere in the session rather
  // than only in the turn that happens to be open. Once it resolves, select
  // the node, scroll to it, and drop the filter so the tree comes back.
  useEffect(() => {
    // Two ways to name a node: its id (from a log line or a deep link), or the
    // hierarchical marker the tree prints: `#3`, `3.2`, or `3.2.1`.
    const byId = resolveJumpTarget(turnTraces, filterRaw);
    const byOrdinal = byId ? null : resolveOrdinalTarget(overview?.turns ?? [], turnTraces, filterRaw);
    const target = byId ?? byOrdinal;
    if (!target) return;
    setFilterRaw('');
    setFilter('');
    updateUrl({
      turn: target.turnId,
      span: target.spanId,
      step: target.spanId == null ? target.stepId : null,
      msg: null,
      child: null,
    });
    scrollToAnchor(traceSelector(target), 'center');
  }, [filterRaw, turnTraces, overview?.turns, updateUrl]);

  // The tool definitions behind the selected span's reference, fetched only
  // when its tab is open: one session's spans share a single set, so this is
  // one request per page visit — and zero for a reader who never looks.
  const selectedToolSetHash = useMemo(() => {
    if (tabParam !== 'tools' || spanIdParam == null) return null;
    const found = findSpan(activeTurnTrace, spanIdParam)?.span;
    if (found == null || found.kind.kind !== 'llm_call') return null;
    return found.kind.begin.tools?.hash ?? null;
  }, [activeTurnTrace, spanIdParam, tabParam]);

  useEffect(() => {
    if (selectedToolSetHash == null || toolSets.has(selectedToolSetHash)) return;
    void fetchToolSet(selectedToolSetHash);
  }, [selectedToolSetHash, toolSets, fetchToolSet]);

  // Same lazy shape for the context breakdown, keyed by span. A live span is
  // deliberately NOT refetched on the poll tick: it has no usage to report
  // yet, and re-tokenizing a growing transcript every two seconds would make
  // the most expensive read on the page the most frequent one.
  const selectedContextSpan = useMemo(() => {
    if (tabParam !== 'context' || spanIdParam == null || activeTurnEntry == null) return null;
    const found = findSpan(activeTurnTrace, spanIdParam)?.span;
    if (found == null || found.kind.kind !== 'llm_call') return null;
    return { owner: activeTurnEntry.sessionId, spanId: spanIdParam };
  }, [activeTurnEntry, activeTurnTrace, spanIdParam, tabParam]);

  useEffect(() => {
    if (selectedContextSpan == null || spanContexts.has(selectedContextSpan.spanId)) return;
    void fetchSpanContext(selectedContextSpan.owner, selectedContextSpan.spanId);
  }, [selectedContextSpan, spanContexts, fetchSpanContext]);

  // A message index belongs to one span's input; carrying it across a
  // selection change would highlight an unrelated message.
  useEffect(() => setFocusedMessage(null), [spanIdParam]);

  // Open the piece a "largest pieces" row names. The tool set is not a message
  // and has no position in the input, so it goes to the tab that does hold it.
  const handleJumpToPiece = useCallback(
    (segment: ScaledSegment) => {
      if (segment.part === 'tools') {
        updateUrl({ tab: 'tools' });
        return;
      }
      setFocusedMessage(segment.index);
      updateUrl({ tab: 'io' });
      // `start`, not `center`: centering puts the MIDDLE of the element at the
      // middle of the viewport, and a jumped-to message is exactly the one big
      // enough to be worth jumping to — a 40k-char tool result centred lands
      // the reader somewhere near its end. Its top edge is where it begins.
      //
      // Twice, because the card grows after it is found: revealing folded
      // history mounts the cards above it, and the target then opens its own
      // structured blocks and unclips its text. The first call gets there; the
      // second re-aligns once that settling has changed the scroll extent,
      // which otherwise clamps a near-the-bottom target short of its top.
      const anchor = `[data-msg-index="${segment.index}"]`;
      scrollToAnchor(anchor);
      window.setTimeout(() => scrollToAnchor(anchor), 120);
    },
    [updateUrl],
  );

  if (overviewLoading && !overview) {
    return (
      <div className="p-5 text-ink-soft text-[0.95rem] flex items-center gap-2">
        <RiLoader4Line className="animate-spin" /> Loading trace…
      </div>
    );
  }
  if (error != null && !overview) {
    return <AdminLoadError title="Could not load trace" message={error} onRetry={handleManualRefresh} />;
  }
  if (!overview) {
    return <div className="p-5 text-ink-soft">No trace.</div>;
  }

  const selectedSpan = spanIdParam != null ? (findSpan(activeTurnTrace, spanIdParam)?.span ?? null) : null;
  const selectedStepRs = !selectedSpan && stepIdParam != null ? findStep(activeTurnTrace, stepIdParam) : null;
  // The transcript row selected in this session's tree.
  const selectedMessage =
    !selectedSpan && !selectedStepRs && msgIdParam != null
      ? (buildTranscriptNodes(activeTurnMessages).find((n) => n.id === msgIdParam) ?? null)
      : null;
  const activeTurnIndex = activeTurnSummary ? overview.turns.indexOf(activeTurnSummary) : -1;

  return (
    <TraceWorkspace
      header={
        <>
          {embedded !== true && (
            <IconButton onClick={() => navigate(-1)} aria-label="Go back">
              <RiArrowLeftLine />
            </IconButton>
          )}
          <h2 className="shrink-0 text-base font-medium leading-none">
            Trace details
          </h2>
          <div className="flex-1 min-w-0 overflow-hidden flex items-center gap-3 text-ink-soft text-[13px]">
            <span className="inline-flex items-center gap-1 min-w-0">
              <RiNodeTree className="shrink-0 text-ok" />
              <span className="truncate font-mono text-xs select-all" title={overview.session_id}>{overview.session_id}</span>
            </span>
            {polling && !isMock && (
              <span className="shrink-0 text-info inline-flex items-center gap-1 font-medium">
                <RiLoader4Line className="animate-spin" /> live
              </span>
            )}
          </div>
          <Button
            onClick={handleManualRefresh}
            disabled={overviewLoading || isMock}
            className="shrink-0 !py-1.5 !px-3 !text-[13px] h-8 gap-1.5"
          >
            <RiRefreshLine className="text-base shrink-0" /> Refresh
          </Button>
        </>
      }
      overview={
        <>
          {error != null && (
            <div role="alert" className="bg-err/5 px-5 py-2 text-xs text-err">
              Showing the last loaded trace · {error}
              <button className="ml-3 underline" onClick={handleManualRefresh}>Retry</button>
            </div>
          )}
          <TraceOverviewBar
            onLoadAll={() => {
              setLoadAll(true);
              if (turnErrors.size > 0) handleManualRefresh();
            }}
            errors={turnErrors.size}
            overview={overview}
            turnTraces={turnTraces}
            loadingTurns={loadingTurns}
            highlight={highlight}
            onHighlight={setHighlight}
            selectedSpanId={selectedSpan?.id ?? null}
            selectedStepId={selectedStepRs?.step.id ?? null}
            selectedTurnId={activeTurnId}
            onJump={(target) => {
              setFailuresOnly(false);
              setFilterRaw('');
              setFilter('');
              setJumpTarget({ ...target });
              updateUrl({ turn: target.turnId, step: target.spanId != null ? null : target.stepId,
                span: target.spanId, child: null, msg: null, tab: 'io' });
              setUserToggles(prev => {
                const next = new Map(prev);
                next.delete(target.turnId);
                if (target.stepId != null) next.delete(target.stepId);
                return next;
              });
              scrollToAnchor(traceSelector(target), 'center');
            }}
          />
        </>
      }
      turns={overview.turns.length > 1 ? (
        <TurnAnchors
          overview={overview}
          turnTraces={turnTraces}
          messageLog={messageLog}
          activeTurnId={activeTurnId}
          onSelectTurn={handleJumpToTurn}
        />
      ) : null}
      details={
        turnErrors.has(activeTurnId) ? (
          <AdminLoadError
            title="Could not load turn details"
            message={turnErrors.get(activeTurnId)!}
            onRetry={() => retryTurn(activeTurnId)}
          />
        ) : activeTurnSummary && !activeTurnTrace && !activeExternalAgent ? (
          <div role="status" className="p-5 text-sm text-ink-soft">Loading turn…</div>
        ) : selectedSpan ? (
          <SpanDetailPanel
            span={selectedSpan}
            order={spanOrder(activeTurnTrace, selectedSpan.id, activeTurnIndex + 1)}
            messageLog={activeMessageLog}
            tab={tabParam}
            onTabChange={(t) => updateUrl({ tab: t })}
            onJumpToLlm={handleJumpToLlm}
            onDrillIn={handleDrillIntoChild}
            toolSets={toolSets}
            loadingToolSets={loadingToolSets}
            spanContexts={spanContexts}
            loadingContexts={loadingContexts}
            onRetryContext={(spanId) =>
              void fetchSpanContext(activeTurnEntry?.sessionId ?? sessionId, spanId)
            }
            focusedMessage={focusedMessage}
            onJumpToPiece={handleJumpToPiece}
          />
        ) : selectedStepRs ? (
          <StepDetail
            rs={selectedStepRs}
            order={stepOrder(activeTurnTrace, selectedStepRs.step.id, activeTurnIndex + 1)}
            turnId={activeTurnId}
            onSelectSpan={handleSelectSpan}
          />
        ) : selectedMessage ? (
          <TranscriptNodePanel node={selectedMessage} externalAgent={activeExternalAgent} />
        ) : (
          <TurnSummaryPanel
            summary={activeTurnSummary}
            trace={activeTurnTrace}
            traceLoading={loadingTurns.has(activeTurnId)}
            messageLog={activeMessageLog}
            turnMessages={activeTurnMessages}
            externalAgent={activeExternalAgent}
            turnIndex={activeTurnIndex}
            interjections={interjectionsByTurn.get(activeTurnId) ?? []}
          />
        )
      }
    >
      <TraceTree
        overview={overview}
        turnTraces={turnTraces}
        loadingTurns={loadingTurns}
        jumpTarget={jumpTarget}
        turnErrors={turnErrors}
        onRetryTurn={retryTurn}
        onVisible={setVisibleTurns}
        userToggles={userToggles}
        onToggle={handleToggle}
        selectedTurnId={activeTurnId}
        selectedStepId={selectedStepRs?.step.id ?? null}
        selectedSpanId={selectedSpan?.id ?? null}
        selectedMessageId={selectedMessage?.id ?? null}
        onSelectTurn={handleSelectTurn}
        onSelectStep={handleSelectStep}
        onSelectSpan={handleSelectSpan}
        onSelectMessage={handleSelectMessage}
        onOpenSession={handleDrillIntoChild}
        interjectionCountByTurn={interjectionCountByTurn}
        interjectionSpanIds={interjectionSpanIds}
        messageLog={messageLog}
        forest={forest}
        highlight={highlight}
        filterRaw={filterRaw}
        onFilterRawChange={setFilterRaw}
        failuresOnly={failuresOnly}
        onToggleFailures={() => setFailuresOnly((v) => !v)}
        filter={filter}
      />
    </TraceWorkspace>
  );
}
