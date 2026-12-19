/**
 * The unified trace navigator: a collapsible `Turn → Step → Span` tree that
 * replaces the old flat turn sidebar + step-card stream. Turns collapse to a
 * single row; the failure path (failed / stuck / pending nodes) auto-expands
 * and collapsed parents carry a red roll-up badge, so a complex trace is
 * navigable at a glance. See docs/todo/trace-tree-redesign.md.
 *
 * Filter state is owned by the page (controlled) so it can eager-load every
 * turn's step tree while a filter is active — a filter that searched only the
 * already-loaded turns would silently hide matches.
 */
import { createContext, useContext, useLayoutEffect, useMemo, useRef, useState } from 'react';
import type { KeyboardEvent as ReactKeyboardEvent } from 'react';
import {
  RiArrowDownSLine,
  RiArrowRightSLine,
  RiCornerDownLeftLine,
  RiExternalLinkLine,
  RiLoader4Line,
  RiChat3Line,
  RiNodeTree,
  RiFlowChart,
  RiBarChartHorizontalLine,
} from 'react-icons/ri';
import type {
  ExternalAgentKind,
  Step,
  LineageSession,
  ReplayStep,
  SessionMessageRow,
  Span,
  TraceOverview,
  TraceTurnSummary,
  TurnTrace,
} from '../../types/trace';
import { resolveToolCallOutput } from '../../types/trace';
import { SearchBox } from '../SearchBox';
import { FULL_VIEW, axisDuration, focusTime, pan, sessionWindow, timelinePosition, turnWindow, visibleBar } from './traceTimeline';
import type { Viewport } from './traceTimeline';
import { TimelineControls, TimelineRuler, useTimelineGestures } from './TimelineControls';
import { TraceRows, type TraceBlock } from './TraceRows';
import { traceSelector } from './scrollToAnchor';
import { callBranches } from './traceGraph';
import {
  CHILD_SESSION_VISUAL,
  durationMs,
  externalAgentLabel,
  formatDuration,
  formatTok,
  OutcomeBadge,
  stepSummaryText,
  stepVisual,
  sumLlmTokens,
  TRANSCRIPT_VISUALS,
  turnDurationMs,
  turnTokens,
} from './traceFormat';
import type { TraceGroup } from './traceFormat';
import { nodeGroup, spanToolName, spanVisualOf } from './traceFormat';
import type { TraceForest } from './traceForest';
import { sessionHasFailure, sessionIsLive } from './traceForest';
import type { TranscriptNode } from './transcriptModel';
import { buildTranscriptNodes, transcriptPreview, transcriptSearchText } from './transcriptModel';
import type { JumpTarget, TurnRollup } from './traceTreeModel';
import {
  attention,
  findSpan,
  findStep,
  isExternalAgentTurn,
  isTurnLive,
  partitionTranscript,
  resolveExpanded,
  turnLabels,
  turnRollup,
} from './traceTreeModel';

const INDENT_TURN = 8;
const INDENT_STEP = INDENT_TURN + 16;
const INDENT_SPAN = INDENT_STEP + 44;
const INDENT_CHILD_LINK = INDENT_SPAN + 18;

export interface TraceTreeProps {
  overview: TraceOverview;
  jumpTarget: JumpTarget | null;
  turnTraces: Map<string, TurnTrace>;
  loadingTurns: Set<string>;
  turnErrors: Map<string, string>;
  onRetryTurn: (id: string) => void;
  onVisible: (ids: Set<string>) => void;
  userToggles: Map<string, boolean>;
  /** Toggle a node's expansion. `currentlyOpen` is its displayed state, so the
   *  handler can flip it regardless of whether it was open by default. */
  onToggle: (id: string, currentlyOpen: boolean) => void;
  selectedTurnId: string | null;
  selectedStepId: string | null;
  selectedSpanId: string | null;
  /** Selected transcript row, as its `TranscriptNode.id`. */
  selectedMessageId: string | null;
  onSelectTurn: (turnId: string) => void;
  onSelectStep: (turnId: string, stepId: string) => void;
  onSelectSpan: (turnId: string, spanId: string) => void;
  onSelectMessage: (turnId: string, nodeId: string) => void;
  /** Open a subagent on its own trace page. Child traces are never inlined. */
  onOpenSession: (sessionId: string) => void;
  interjectionCountByTurn: Map<string, number>;
  interjectionSpanIds: Set<string>;
  /** Session transcript — needed to resolve transcript-backed tool outputs for
   *  the inline I/O preview. */
  messageLog: SessionMessageRow[];
  /** Subagent descendants, indexed by where they attach. */
  forest: TraceForest;
  /** Legend group to highlight; non-matching rows dim. `null` = no highlight. */
  highlight: TraceGroup | null;
  // Controlled filter (owned by the page):
  filterRaw: string;
  onFilterRawChange: (v: string) => void;
  failuresOnly: boolean;
  onToggleFailures: () => void;
  filter: string; // debounced value used for matching
}

// ── Text projections used for the text filter ────────────────────────

// Ids are part of every projection so a pasted step/span id narrows the tree
// to that one row (the page then selects and scrolls to it). Turn rows have
// carried their id since the start; steps and spans had no way to be found by
// the identifier every deep link, log line, and API response quotes.
function spanText(span: Span): string {
  const v = spanVisualOf(span).label;
  const what = span.kind.kind === 'llm_call' ? span.kind.begin.model_id : span.kind.begin.tool_name;
  return `${v} ${what} ${span.id}`;
}

function stepText(rs: ReplayStep): string {
  return `${stepVisual(rs.step.kind.kind).label} ${rs.step.kind.kind} ${stepSummaryText(rs.step, rs.spans)} ${rs.step.id}`;
}

function turnText(label: string, turn: TraceTurnSummary): string {
  return `${label} ${turn.turn_status_kind} ${turn.turn_id}`;
}

// A one-line preview of what a span did: llm output or its emitted tool calls,
// and a tool call's output or params. A larger tool output rides as a transcript
// pointer, so it must be resolved against the message log — printing it raw
// would show a `$baybo_ref` object instead of the result.
function spanPreview(span: Span, messageLog: SessionMessageRow[]): string | null {
  if (span.kind.kind === 'llm_call') {
    const r = span.kind.result;
    if (r?.output_content != null && r.output_content !== '') return r.output_content;
    if (r?.tool_calls && r.tool_calls.length > 0) return '→ ' + r.tool_calls.map((t) => `${t.name}(…)`).join(', ');
    return null;
  }
  const r = span.kind.result;
  if (r) {
    const out = resolveToolCallOutput(r.output, messageLog, span.started_at);
    return typeof out === 'string' ? out : JSON.stringify(out);
  }
  try {
    return JSON.stringify(span.kind.begin.params);
  } catch {
    return null;
  }
}

// ── Small building blocks ────────────────────────────────────────────

function RollupBadge({ count }: { count: number | null }) {
  return (
    <span
      title={count === null ? 'contains a failure' : `${count} failure${count === 1 ? '' : 's'} in subtree`}
      className="shrink-0 inline-flex items-center gap-1 rounded-full bg-err/10 px-2 py-0.5 text-[11px] font-medium text-err"
    >
      <span className="inline-block w-1.5 h-1.5 rounded-full bg-err" />
      {count === null ? 'fail' : count}
    </span>
  );
}

function Chevron({ open, onClick }: { open: boolean; onClick: () => void }) {
  return (
    <button
      type="button"
      onClick={(e) => {
        e.stopPropagation();
        onClick();
      }}
      className="shrink-0 flex items-center justify-center h-5 w-5 text-ink-soft hover:text-ink cursor-pointer"
      aria-expanded={open}
      aria-label={open ? 'Collapse' : 'Expand'}
    >
      {open ? <RiArrowDownSLine /> : <RiArrowRightSLine />}
    </button>
  );
}

const TimeAxis = createContext<{
  range: NonNullable<ReturnType<typeof turnWindow>>;
  view: Viewport;
} | null>(null);

function Timing({ node, color }: { node: Step | Span; color: string }) {
  const axis = useContext(TimeAxis);
  const ms = durationMs(node);
  const position = axis && timelinePosition(node, axis.range);
  const bar = position && visibleBar(position, axis.view);
  const outcome = node.outcome.outcome;
  const failed = outcome === 'failed' || outcome === 'cancelled';
  const duration = formatDuration(ms);
  if (!axis) {
    return (
      <div className="shrink-0 flex items-center gap-1">
        {outcome !== 'ok' && <OutcomeBadge compact state={node.outcome} />}
        <span className="font-mono text-[11px] text-ink-soft text-right w-14 shrink-0">{duration}</span>
      </div>
    );
  }

  const start = position ? `+${formatDuration(position.offset)}` : 'Start time unavailable';
  const label = `${start} · ${duration} · ${outcome}`;
  return (
    <div className="trace-timing" title={label} aria-label={label} role="img">
      <div className="trace-time-grid">
        {bar && (
          <span
            className={`trace-time-bar ${failed ? 'bg-err' : color} ${outcome === 'pending' ? 'animate-pulse' : ''}`}
            style={{ left: `min(${bar.left * 100}%, 100% - 3px)`, width: `${bar.width * 100}%` }}
          />
        )}
      </div>
      <span className={`text-right tabular-nums text-[11px] ${failed ? 'text-err' : 'text-ink-soft'}`}>
        {duration}
      </span>
    </div>
  );
}

// Sibling-relative heat tint (Langfuse "%"): the slowest branch in each group
// glows red, the next tier amber. Only applied to unselected rows.
//
// `siblings` gates it: with a single child there is nothing to compare against —
// that row is trivially 100% of its group's max and would always glow red, which
// tints most of the tree and destroys the signal. Needs at least two siblings.
function heatTint(ms: number | null, maxMs: number, siblings: number): string {
  if (ms == null || maxMs <= 0 || siblings < 2) return '';
  const r = ms / maxMs;
  if (r >= 0.75) return 'bg-err/10';
  if (r >= 0.5) return 'bg-warn/10';
  return '';
}

function rowShell(selected: boolean, tint: string, dim = false, timeline = false): string {
  const bg = selected ? 'bg-selected text-ink' : `${tint || 'bg-transparent'} hover:bg-hover`;
  return `group w-full text-left flex items-center gap-1.5 pr-2 ${timeline ? 'rounded-sm' : 'py-1.5 rounded-md'} cursor-pointer transition-colors tabular-nums ${bg} ${
    dim ? 'opacity-25' : ''
  }`;
}

function rowInteractive(onSelect: () => void) {
  return {
    role: 'button' as const,
    tabIndex: 0,
    onClick: onSelect,
    onKeyDown: (e: ReactKeyboardEvent<HTMLDivElement>) => {
      if (e.target !== e.currentTarget) return;
      if (e.key === 'Enter' || e.key === ' ') {
        e.preventDefault();
        onSelect();
      }
    },
  };
}

// ── Span leaf row ────────────────────────────────────────────────────

/** The `#3` / `3.2` / `3.2.1` position marker. Rendered as its own dim column so it
 *  reads as an index rather than as part of the title. */
function OrderMark({ label }: { label: string }) {
  return <span className="shrink-0 min-w-7 text-right text-[11px] text-ink-soft tabular-nums">{label}</span>;
}

function SpanRow({
  span,
  order,
  selected,
  interjected,
  maxMs,
  siblings,
  heat,
  dim,
  onSelect,
}: {
  span: Span;
  /** Hierarchical position: `<turn>.<step>.<span>`, all 1-based. */
  order: string;
  selected: boolean;
  interjected: boolean;
  maxMs: number;
  siblings: number;
  dim: boolean;
  heat: boolean;
  onSelect: () => void;
}) {
  const timeline = useContext(TimeAxis) !== null;
  const visual = spanVisualOf(span);
  const ms = durationMs(span);
  const tokens = sumLlmTokens([span]);

  let title = '';
  let subtitle = visual.label;
  if (span.kind.kind === 'llm_call') {
    title = span.kind.begin.model_id;
    if (span.kind.result) {
      const cached = tokens.cached + tokens.cacheCreate;
      const parts = [`${tokens.input.toLocaleString()} in / ${tokens.output.toLocaleString()} out`];
      if (cached > 0) parts.push(`${cached.toLocaleString()} cached`);
      const toolCount = span.kind.begin.tools?.count ?? 0;
      if (toolCount > 0) parts.push(`${toolCount} tools`);
      subtitle = parts.join(' · ');
    } else {
      subtitle = 'in flight';
    }
  } else {
    title = span.kind.begin.tool_name;
    if (!span.kind.result) subtitle = 'in flight';
    else if (span.kind.result.success) subtitle = 'success';
    else
      subtitle = span.outcome.outcome === 'failed' && span.outcome.reason ? `failed: ${span.outcome.reason}` : 'failed';
  }

  const tint = heat && !selected ? heatTint(ms, maxMs, siblings) : '';

  return (
    <div
      {...rowInteractive(onSelect)}
      className={rowShell(selected, tint, dim, timeline)}
      style={{ paddingLeft: timeline ? 44 : INDENT_SPAN }}
      title={timeline ? `${order} · ${title} · ${subtitle}` : undefined}
    >
      {!timeline && <OrderMark label={order} />}
      <span title={visual.label} className={`grid size-5 place-items-center rounded-md shrink-0 ${visual.bg}`}>
        <visual.icon aria-label={visual.label} className={`text-sm ${visual.accent}`} />
      </span>
      <div className="flex-1 min-w-0">
        <div className="flex items-center gap-2 min-w-0">
          <span className="font-medium text-[13px] truncate" title={timeline ? undefined : title}>
            {title}
          </span>
          {interjected && (
            <span
              title="A mid-turn user interjection was folded into this iteration's input"
              className="shrink-0 inline-flex items-center gap-0.5 text-[11px] font-medium text-warn bg-warn/10 rounded px-1"
            >
              <RiCornerDownLeftLine className="text-xs" />
            </span>
          )}
          {span.parallel_group != null && span.parallel_group !== '' && (
            <span className="shrink-0 text-[11px] font-medium text-warn bg-warn/10 rounded px-1">‖</span>
          )}
        </div>
        <div className={timeline ? 'sr-only' : 'text-[11px] text-ink-soft truncate'} title={subtitle}>
          {subtitle}
        </div>
      </div>
      <Timing node={span} color={visual.cell} />
    </div>
  );
}

// ── Step row ─────────────────────────────────────────────────────────

function StepRow({
  rs,
  order,
  selected,
  open,
  hasSpans,
  maxMs,
  siblings,
  heat,
  dim,
  onToggle,
  onSelect,
}: {
  rs: ReplayStep;
  /** Hierarchical position: `<turn>.<step>`, both 1-based. */
  order: string;
  selected: boolean;
  open: boolean;
  hasSpans: boolean;
  maxMs: number;
  siblings: number;
  dim: boolean;
  heat: boolean;
  onToggle: () => void;
  onSelect: () => void;
}) {
  const timeline = useContext(TimeAxis) !== null;
  const visual = stepVisual(rs.step.kind.kind);
  const summary = stepSummaryText(rs.step, rs.spans);
  const ms = durationMs(rs.step);
  const tint = heat && !selected ? heatTint(ms, maxMs, siblings) : '';

  return (
    <div
      {...rowInteractive(onSelect)}
      className={rowShell(selected, tint, dim, timeline)}
      style={{ paddingLeft: timeline ? 4 : INDENT_STEP }}
      title={timeline ? `${order} · ${summary}` : undefined}
    >
      {hasSpans ? <Chevron open={open} onClick={onToggle} /> : <span className="shrink-0 w-5" />}
      {!timeline && <OrderMark label={order} />}
      <visual.icon aria-label={visual.label} className={`shrink-0 text-base ${visual.accent}`} />
      <div className="flex-1 min-w-0">
        <div className="font-medium text-[13px] truncate">{visual.label}</div>
        <div className={timeline ? 'sr-only' : 'text-[11px] text-ink-soft truncate'} title={summary}>
          {summary}
        </div>
      </div>
      <Timing node={rs.step} color={visual.cell} />
    </div>
  );
}

// ── Turn row ─────────────────────────────────────────────────────────

function TurnRow({
  turn,
  label,
  trace,
  loading,
  selected,
  open,
  rollup,
  interjections,
  onToggle,
  onSelect,
}: {
  turn: TraceTurnSummary;
  label: string;
  trace: TurnTrace | undefined;
  loading: boolean;
  selected: boolean;
  open: boolean;
  rollup: TurnRollup;
  interjections: number;
  onToggle: () => void;
  onSelect: () => void;
}) {
  const tokens = turnTokens(turn, trace);
  const dur = turnDurationMs(turn, trace);
  const live = isTurnLive(turn.turn_status_kind);

  return (
    <div {...rowInteractive(onSelect)} className={rowShell(selected, '')} style={{ paddingLeft: INDENT_TURN }}>
      <Chevron open={open} onClick={onToggle} />
      <RiChat3Line className="shrink-0 text-base text-accent" />
      <div className="flex-1 min-w-0">
        <div className="flex items-center gap-2 min-w-0">
          <span className="font-medium text-[13px]">{label}</span>
          <span className="text-xs text-ink-soft truncate">{turn.turn_status_kind.replaceAll('_', ' ')}</span>
          {live && <RiLoader4Line className="shrink-0 text-info animate-spin text-xs" />}
        </div>
        <div className="text-[11px] text-ink-soft">
          ↑{formatTok(tokens.input)} ↓{formatTok(tokens.output)}
        </div>
      </div>
      <div className="shrink-0 flex items-center gap-2">
        {interjections > 0 && (
          <span
            title="This turn folded in mid-turn user message(s) (steering)"
            className="inline-flex items-center gap-0.5 rounded-lg bg-warn/10 px-1 py-px text-[11px] font-medium text-warn"
          >
            <RiCornerDownLeftLine className="text-xs" />
            {interjections}
          </span>
        )}
        {loading && <RiLoader4Line className="text-ink-soft animate-spin text-xs" />}
        {rollup.hasFailure && <RollupBadge count={rollup.count} />}
        <span className="font-mono text-[11px] text-ink-soft min-w-14 whitespace-nowrap text-right">{formatDuration(dur)}</span>
      </div>
    </div>
  );
}

// ── Transcript row (external agent) ──────────────────────────────────

/**
 * One row of an external agent's transcript. An external run records no
 * step/span tree, so these rows ARE its trace — styled as span rows so a
 * claude/codex subagent reads like the rest of the tree rather than like a
 * chat log bolted on the side.
 */
function TranscriptRow({
  node,
  selected,
  showPreview,
  dim,
  onSelect,
}: {
  node: TranscriptNode;
  selected: boolean;
  showPreview: boolean;
  dim: boolean;
  onSelect: () => void;
}) {
  const visual = TRANSCRIPT_VISUALS[node.kind];
  const pending = node.tool != null && node.tool.output == null;
  const preview = transcriptPreview(node);

  return (
    <div>
      <div {...rowInteractive(onSelect)} className={rowShell(selected, '', dim)} style={{ paddingLeft: INDENT_STEP }}>
        <visual.icon aria-label={visual.label} className={`shrink-0 text-base ${visual.accent}`} />
        <div className="flex-1 min-w-0">
          <div className="flex items-center gap-2 min-w-0">
            <span className="font-medium text-[13px] truncate">{node.title}</span>
            {pending && <RiLoader4Line className="shrink-0 text-info animate-spin text-xs" />}
          </div>
          {!showPreview && preview !== '' && (
            <div className="text-xs text-ink-soft truncate">{preview.slice(0, 200)}</div>
          )}
        </div>
        <span className="shrink-0 text-xs text-ink-soft w-14 text-right">#{node.ordinal}</span>
      </div>
      {showPreview && preview !== '' && (
        <div
          className="pr-3 pb-1.5 text-xs text-ink-soft italic truncate border-b border-b-line"
          style={{ paddingLeft: INDENT_STEP }}
          title={preview.slice(0, 400)}
        >
          {preview.slice(0, 160)}
        </div>
      )}
    </div>
  );
}

// ── Child session row (subagent boundary) ────────────────────────────

/** A jump from a `spawn_subagent` span to the child's own trace page. */
function ChildSessionLink({
  child,
  failed,
  live,
  onOpen,
}: {
  child: LineageSession;
  failed: boolean;
  live: boolean;
  onOpen: () => void;
}) {
  const backend = child.external_agent != null ? externalAgentLabel(child.external_agent) : 'baybo';
  const turns = child.turns.length;

  return (
    <div {...rowInteractive(onOpen)} className={rowShell(false, '')} style={{ paddingLeft: INDENT_CHILD_LINK }}>
      <CHILD_SESSION_VISUAL.icon className={`shrink-0 text-base ${CHILD_SESSION_VISUAL.accent}`} />
      <div className="flex-1 min-w-0">
        <div className="flex items-center gap-2 min-w-0">
          <span className="font-medium text-[13px] truncate">{child.subagent_type ?? 'subagent'}</span>
          <span className="shrink-0 text-[11px] font-medium text-accent border border-brand rounded px-1">
            {backend}
          </span>
          {live && <RiLoader4Line className="shrink-0 text-info animate-spin text-xs" />}
        </div>
        <div className="text-xs text-ink-soft truncate">
          {turns} {turns === 1 ? 'turn' : 'turns'} · {child.session_id}
        </div>
      </div>
      <div className="shrink-0 flex items-center gap-2">
        {failed && <RollupBadge count={null} />}
        <span className="text-xs font-medium text-accent">Open trace</span>
        <RiExternalLinkLine className="text-ink-soft" />
      </div>
    </div>
  );
}

// A compact toggle button for the density controls.
function Toggle({
  on,
  onClick,
  children,
  title,
}: {
  on: boolean;
  onClick: () => void;
  children: string;
  title: string;
}) {
  return (
    <button
      type="button"
      aria-pressed={on}
      onClick={onClick}
      className="px-2 h-6 rounded-md text-xs font-medium text-ink-soft hover:bg-hover aria-pressed:bg-selected aria-pressed:text-accent"
      title={title}
    >
      {children}
    </button>
  );
}

// ── Tree ─────────────────────────────────────────────────────────────

/** Everything a root trace subtree needs that doesn't vary per node. */
interface TreeCtx {
  timeline: boolean;
  graph: boolean;
  sessionAxis: ReturnType<typeof turnWindow>;
  view: Viewport;
  turnTraces: Map<string, TurnTrace>;
  loadingTurns: Set<string>;
  turnErrors: Map<string, string>;
  onRetryTurn: (id: string) => void;
  onVisible: (ids: Set<string>) => void;
  userToggles: Map<string, boolean>;
  onToggle: (id: string, currentlyOpen: boolean) => void;
  selectedTurnId: string | null;
  selectedStepId: string | null;
  selectedSpanId: string | null;
  selectedMessageId: string | null;
  onSelectTurn: (turnId: string) => void;
  onSelectStep: (turnId: string, stepId: string) => void;
  onSelectSpan: (turnId: string, spanId: string) => void;
  onSelectMessage: (turnId: string, nodeId: string) => void;
  onOpenSession: (sessionId: string) => void;
  interjectionCountByTurn: Map<string, number>;
  interjectionSpanIds: Set<string>;
  highlight: TraceGroup | null;
  heat: boolean;
  preview: boolean;
  filtering: boolean;
  failuresOnly: boolean;
  q: string;
  matchers: {
    spanMatch: (span: Span) => boolean;
    stepVisible: (rs: ReplayStep) => boolean;
  };
  forest: TraceForest;
  /** Whether a subagent jump survives the current filter. */
  childVisible: (child: LineageSession) => boolean;
}

function transcriptText(node: TranscriptNode): string {
  return transcriptSearchText(node).toLowerCase();
}

function childText(child: LineageSession): string {
  return `${child.subagent_type ?? ''} ${child.external_agent ?? ''} ${child.session_id} subagent`.toLowerCase();
}

/** Whether any subagent hanging off this span survives the current filter. */
function spanHostsVisibleChild(spanId: string, ctx: TreeCtx): boolean {
  const kids = ctx.forest.bySpan.get(spanId);
  return kids != null && kids.some((c) => ctx.childVisible(c));
}

// ── Child-session jumps ──────────────────────────────────────────────

/** The subagent sessions attached at one point in the tree (a span, or a turn
 *  when the spawning span wasn't recorded). Their traces stay on their own
 *  pages; the parent renders only these links. */
function ChildSessionLinks({ children, ctx }: { children: LineageSession[] | undefined; ctx: TreeCtx }) {
  if (!children || children.length === 0) return null;
  return (
    <>
      {children.map((child) => {
        if (ctx.filtering && !ctx.childVisible(child)) return null;
        return (
          <div key={child.session_id} data-child-session-id={child.session_id}>
            <ChildSessionLink
              child={child}
              failed={sessionHasFailure(ctx.forest, child.session_id, ctx.turnTraces)}
              live={sessionIsLive(ctx.forest, child.session_id)}
              onOpen={() => ctx.onOpenSession(child.session_id)}
            />
          </div>
        );
      })}
    </>
  );
}

// ── One session's turns ──────────────────────────────────────────────

function SessionTurns({
  turns,
  messages,
  externalAgent,
  ctx,
}: {
  turns: TraceTurnSummary[];
  messages: SessionMessageRow[];
  externalAgent: ExternalAgentKind | null | undefined;
  ctx: TreeCtx;
}) {
  const labels = useMemo(() => turnLabels(turns), [turns]);
  // Transcript rows carry no turn id of their own, so the session's log is
  // split across its turns by timestamp once per session rather than per row.
  const transcripts = useMemo(() => partitionTranscript(messages, turns), [messages, turns]);

  const rows: TraceBlock[] = [];
  turns.forEach((turn, i) => {
    appendTurn(rows, turn, i + 1, labels[i].long, transcripts.get(turn.turn_id) ?? [], messages, externalAgent, ctx);
  });
  return <TraceRows rows={rows} onVisible={ctx.onVisible} />;
}

function appendTurn(
  rows: TraceBlock[],
  turn: TraceTurnSummary,
  turnOrder: number,
  label: string,
  transcriptRows: SessionMessageRow[],
  messages: SessionMessageRow[],
  externalAgent: ExternalAgentKind | null | undefined,
  ctx: TreeCtx,
) {
  const trace = ctx.turnTraces.get(turn.turn_id);
  const error = ctx.turnErrors.get(turn.turn_id);
  const loading = ctx.loadingTurns.has(turn.turn_id);
  const rollup = turnRollup(turn, trace);

  // With the session-level marker in hand there is nothing to wait for: an
  // external run's step tree is never going to arrive, so its transcript
  // renders immediately — including while it is still running, which is the
  // whole point of the marker.
  const external = isExternalAgentTurn(trace, turn.turn_status_kind, externalAgent);
  const nodes = external ? buildTranscriptNodes(transcriptRows) : [];

  const maxStepMs = ctx.heat && trace ? trace.steps.reduce((max, rs) => Math.max(max, durationMs(rs.step) ?? 0), 1) : 1;
  const turnChildren = ctx.forest.byTurn.get(turn.turn_id);

  let showAllChildren = false;
  if (ctx.filtering) {
    const turnShallow =
      (!ctx.failuresOnly || rollup.hasFailure) && (!ctx.q || turnText(label, turn).toLowerCase().includes(ctx.q));
    const deepSteps = trace ? trace.steps.some(ctx.matchers.stepVisible) : false;
    const deepTranscript = !ctx.failuresOnly && !!ctx.q && nodes.some((n) => transcriptText(n).includes(ctx.q));
    // Children hang off a SPAN in every trace written since `parent_span_id`
    // existed, so counting only the turn-attached fallback bucket missed
    // essentially all of them — a turn whose only match was its subagent got
    // filtered away with it.
    const spanChildren = trace?.steps.some((rs) => rs.spans.some((sp) => spanHostsVisibleChild(sp.id, ctx))) ?? false;
    const deepTurnChildren = (turnChildren ?? []).some((c) => ctx.childVisible(c));
    const turnDeep = deepSteps || deepTranscript || deepTurnChildren || spanChildren;
    // `!!trace` stands for "we know what is in this turn". An external turn is
    // known to hold no tree at all and is never fetched, so requiring one would
    // make "failures only" render a failed external subagent as an empty row.
    const known = external || !!trace;
    const statusOnly = ctx.failuresOnly && !ctx.q && rollup.hasFailure && known && !deepSteps;
    if (!(turnShallow || turnDeep || statusOnly || loading || error != null)) return;
    showAllChildren = statusOnly;
  }

  const axis = ctx.timeline && !external ? (ctx.sessionAxis ?? turnWindow(turn, trace, Date.now())) : null;
  const turnOpen = resolveExpanded(turn.turn_id, ctx.userToggles, true);
  const turnSelected =
    ctx.selectedTurnId === turn.turn_id &&
    ctx.selectedStepId == null &&
    ctx.selectedSpanId == null &&
    ctx.selectedMessageId == null;

  rows.push({
    key: turn.turn_id,
    turnId: turn.turn_id,
    selected: turnSelected,
    height: axis && turnOpen ? 80 : 48,
    render: () => (
      <div data-turn-id={turn.turn_id} className={ctx.graph ? 'trace-graph-turn' : axis ? 'trace-time-turn' : 'trace-turn'}>
        <TurnRow
          turn={turn}
          label={label}
          trace={trace}
          loading={loading}
          selected={turnSelected}
          open={turnOpen}
          rollup={rollup}
          interjections={ctx.interjectionCountByTurn.get(turn.turn_id) ?? 0}
          onToggle={() => ctx.onToggle(turn.turn_id, turnOpen)}
          onSelect={() => ctx.onSelectTurn(turn.turn_id)}
        />
        {turnOpen && (
          <>
            {axis && trace && trace.steps.length > 0 && (
              <TimelineRuler axis={axis} view={ctx.view} />
            )}
            {error != null && (
              <div className="ml-8 flex items-center gap-2 py-1 text-xs text-err">
                <span className="truncate" title={error}>{trace ? 'Refresh failed' : 'Turn unavailable'} · {error}</span>
                <button type="button" className="shrink-0 underline" onClick={() => ctx.onRetryTurn(turn.turn_id)}>
                  Retry
                </button>
              </div>
            )}
            {loading && !trace && !external && (
              <div
                className="flex items-center gap-2 py-1.5 text-ink-soft text-xs italic"
                style={{ paddingLeft: INDENT_STEP }}
              >
                <RiLoader4Line className="animate-spin" /> Loading turn…
              </div>
            )}

            {external && nodes.length === 0 && (
              <div
                className="flex items-center gap-2 py-1.5 text-ink-soft text-xs italic"
                style={{ paddingLeft: INDENT_STEP }}
              >
                {isTurnLive(turn.turn_status_kind)
                  ? 'external agent · waiting for its first message…'
                  : 'external agent · no transcript recorded'}
              </div>
            )}

            {!external && !!trace && trace.steps.length === 0 && (
              <div className="py-1.5 text-ink-soft text-xs italic" style={{ paddingLeft: INDENT_STEP }}>
                {isTurnLive(turn.turn_status_kind) ? 'no steps recorded yet…' : 'no steps recorded'}
              </div>
            )}
          </>
        )}
      </div>
    ),
  });
  if (!turnOpen) return;

  for (const node of nodes) {
    if (ctx.filtering && !showAllChildren && (ctx.failuresOnly || (ctx.q && !transcriptText(node).includes(ctx.q))))
      continue;
    const visual = TRANSCRIPT_VISUALS[node.kind];
    const selected = ctx.selectedMessageId === node.id && ctx.selectedTurnId === turn.turn_id;
    rows.push({
      key: turn.turn_id + '-' + node.id,
      selected,
      height: 48,
      render: () => (
        <TranscriptRow
          node={node}
          selected={selected}
          showPreview={ctx.preview}
          dim={ctx.highlight != null && visual.group !== ctx.highlight}
          onSelect={() => ctx.onSelectMessage(turn.turn_id, node.id)}
        />
      ),
    });
  }
  if (nodes.length > 0 && isTurnLive(turn.turn_status_kind)) {
    rows.push({
      key: 'live-' + turn.turn_id,
      height: 28,
      render: () => (
        <div
          className="flex items-center gap-2 py-1.5 text-info text-xs font-medium"
          style={{ paddingLeft: INDENT_STEP }}
        >
          <RiLoader4Line className="animate-spin" /> running…
        </div>
      ),
    });
  }
  trace?.steps.forEach((rs, stepIndex) => {
    // A step that hosts a surviving subagent must stay, or the child
    // is unreachable behind an ancestor the filter dropped.
    const stepHostsChild = ctx.filtering && rs.spans.some((sp) => spanHostsVisibleChild(sp.id, ctx));
    if (ctx.filtering && !showAllChildren && !ctx.matchers.stepVisible(rs) && !stepHostsChild) {
      return;
    }
    const hasSpans = rs.spans.length > 0;
    const stepOpen = resolveExpanded(rs.step.id, ctx.userToggles, true);
    const stepSelected =
      ctx.selectedStepId === rs.step.id ||
      (!stepOpen && ctx.selectedSpanId != null && rs.spans.some((s) => s.id === ctx.selectedSpanId));
    const onStepClick = () =>
      rs.spans.length === 1
        ? ctx.onSelectSpan(turn.turn_id, rs.spans[0].id)
        : ctx.onSelectStep(turn.turn_id, rs.step.id);
    const maxSpanMs = ctx.heat ? rs.spans.reduce((max, span) => Math.max(max, durationMs(span) ?? 0), 1) : 1;
    const visible = (span: Span) =>
      !ctx.filtering || showAllChildren || ctx.matchers.spanMatch(span) || spanHostsVisibleChild(span.id, ctx);
    const stepRow = () => (
      <StepRow
        rs={rs}
        order={`${turnOrder}.${stepIndex + 1}`}
        selected={stepSelected}
        open={stepOpen}
        hasSpans={hasSpans}
        maxMs={maxStepMs}
        siblings={trace.steps.length}
        heat={ctx.heat}
        dim={ctx.highlight != null && nodeGroup(stepVisual(rs.step.kind.kind), rs.step.outcome) !== ctx.highlight}
        onToggle={() => ctx.onToggle(rs.step.id, stepOpen)}
        onSelect={onStepClick}
      />
    );
    const renderSpan = (span: Span, spanIndex: number) => {
      const pv = ctx.preview ? spanPreview(span, messages) : null;
      return (
        <div key={span.id} data-span-id={span.id}>
          <SpanRow
            span={span}
            order={`${turnOrder}.${stepIndex + 1}.${spanIndex + 1}`}
            selected={ctx.selectedSpanId === span.id}
            interjected={ctx.interjectionSpanIds.has(span.id)}
            maxMs={maxSpanMs}
            siblings={rs.spans.length}
            heat={ctx.heat}
            dim={
              ctx.highlight != null && nodeGroup(spanVisualOf(span), span.outcome, spanToolName(span)) !== ctx.highlight
            }
            onSelect={() => ctx.onSelectSpan(turn.turn_id, span.id)}
          />
          {pv != null && pv !== '' && (
            <div
              className="pr-3 pb-1.5 text-xs text-ink-soft italic truncate border-b border-b-line"
              style={{ paddingLeft: INDENT_SPAN }}
              title={pv.slice(0, 400)}
            >
              {pv.slice(0, 160)}
            </div>
          )}
          <ChildSessionLinks children={ctx.forest.bySpan.get(span.id)} ctx={ctx} />
        </div>
      );
    };
    if (ctx.graph) {
      rows.push({
        key: rs.step.id,
        selected: stepSelected || rs.spans.some((sp) => sp.id === ctx.selectedSpanId),
        height: stepOpen && hasSpans ? 175 : 90,
        render: () => {
          const roots = stepOpen ? callBranches(rs.spans, visible) : [];
          return (
            <div key={rs.step.id} data-step-id={rs.step.id} className="trace-graph-step">
              <div className="trace-graph-branch">
                <div className="trace-graph-root">{stepRow()}</div>
                {roots.length > 0 && (
                  <div className="trace-graph-fork">
                    {roots.map(({ span, index, children }) => (
                      <div className="trace-graph-branch" key={span.id}>
                        {renderSpan(span, index)}
                        {children.length > 0 && (
                          <div className="trace-graph-fork">
                            {children.map((child) => (
                              <div className="trace-graph-branch" key={child.span.id}>
                                {renderSpan(child.span, child.index)}
                              </div>
                            ))}
                          </div>
                        )}
                      </div>
                    ))}
                  </div>
                )}
              </div>
            </div>
          );
        },
      });
      return;
    }
    const time = axis && { range: axis, view: ctx.view };
    rows.push({
      key: rs.step.id,
      selected: stepSelected,
      height: time ? 32 : 48,
      render: () => (
        <TimeAxis.Provider value={time}>
          <div className={time ? 'trace-time-row' : 'trace-turn'}>
            <div data-step-id={rs.step.id}>{stepRow()}</div>
          </div>
        </TimeAxis.Provider>
      ),
    });
    if (!stepOpen) return;
    rs.spans.forEach((span, index) => {
      if (!visible(span)) return;
      rows.push({
        key: span.id,
        selected: span.id === ctx.selectedSpanId,
        height: (time ? 32 : 48) + (ctx.preview ? 22 : 0),
        render: () => (
          <TimeAxis.Provider value={time}>
            <div className={time ? 'trace-time-row' : 'trace-turn'}>{renderSpan(span, index)}</div>
          </TimeAxis.Provider>
        ),
      });
    });
  });
  if (turnChildren) {
    rows.push({
      key: 'children-' + turn.turn_id,
      height: 48,
      render: () => <ChildSessionLinks children={turnChildren} ctx={ctx} />,
    });
  }
}

export function TraceTree(props: TraceTreeProps) {
  const {
    overview,
    turnTraces,
    loadingTurns,
    turnErrors,
    onRetryTurn,
    onVisible,
    userToggles,
    onToggle,
    selectedTurnId,
    selectedStepId,
    selectedSpanId,
    selectedMessageId,
    onSelectTurn,
    onSelectStep,
    onSelectSpan,
    onSelectMessage,
    onOpenSession,
    interjectionCountByTurn,
    interjectionSpanIds,
    messageLog,
    highlight,
    filterRaw,
    onFilterRawChange,
    failuresOnly,
    onToggleFailures,
    filter,
    forest,
  } = props;

  // Density controls — local UI state; they don't affect data loading.
  const [mode, setMode] = useState<'Tree' | 'Timeline' | 'Graph'>('Tree');
  const viewport = useRef<HTMLDivElement>(null);
  const lastMode = useRef(mode);
  useLayoutEffect(() => {
    const changed = lastMode.current !== mode;
    lastMode.current = mode;
    if (!changed && mode !== 'Graph') return;
    if (selectedTurnId == null || (selectedSpanId == null && selectedStepId == null)) return;
    const selector = traceSelector({ turnId: selectedTurnId, spanId: selectedSpanId, stepId: selectedStepId });
    viewport.current?.querySelector(selector)?.scrollIntoView({ block: 'nearest', inline: 'nearest' });
  }, [mode, selectedTurnId, selectedSpanId, selectedStepId]);
  const timeline = mode === 'Timeline';
  const [view, setView] = useState(FULL_VIEW);
  const [session, setSession] = useState(false);
  const [foldIdle, setFoldIdle] = useState(true);
  const gestures = useTimelineGestures({ view, onChange: setView });
  const sessionAxis = useMemo(
    () => (timeline ? sessionWindow(overview.turns, turnTraces, Date.now(), foldIdle) : null),
    [timeline, foldIdle, overview.turns, turnTraces],
  );
  const turn = overview.turns.find(t => t.turn_id === selectedTurnId);
  const trace = turn && turnTraces.get(turn.turn_id);
  const selected = selectedSpanId != null
    ? findSpan(trace, selectedSpanId)?.span
    : selectedStepId != null ? findStep(trace, selectedStepId)?.step : undefined;
  const ownAxis = timeline && turn ? turnWindow(turn, trace, Date.now()) : null;
  const axis = session ? sessionAxis : ownAxis;
  const position = axis && turn && timelinePosition(selected ?? turn, axis);
  // Keep the zoomed session window anchored when live time grows on a poll.
  const duration = session && sessionAxis ? axisDuration(sessionAxis) : 0;
  const lastDuration = useRef(duration);
  useLayoutEffect(() => {
    const previous = lastDuration.current;
    lastDuration.current = duration;
    if (previous > 0 && duration > 0 && previous !== duration) {
      setView(old => old.zoom === 1 ? old : pan(old.zoom, old.start * previous / duration));
    }
  }, [duration]);

  const lastJump = useRef(props.jumpTarget);
  useLayoutEffect(() => {
    const target = props.jumpTarget;
    if (!target || lastJump.current === target) return;
    // Router selection can commit a render after the overview button was pressed.
    if (target.turnId !== selectedTurnId || target.spanId !== selectedSpanId ||
        (target.spanId == null && target.stepId !== selectedStepId)) return;
    lastJump.current = target;
    if (position) setView(focusTime(position));
  }, [props.jumpTarget, position, selectedTurnId, selectedSpanId, selectedStepId]);
  const [heat, setHeat] = useState(false);
  const [preview, setPreview] = useState(false);

  const q = filter.trim().toLowerCase();
  const filtering = q.length > 0 || failuresOnly;

  const matchers = useMemo(() => {
    const spanMatch = (span: Span) =>
      (!failuresOnly || attention(span.outcome)) && (!q || spanText(span).toLowerCase().includes(q));
    const stepSelfMatch = (rs: ReplayStep) =>
      (!failuresOnly || attention(rs.step.outcome)) && (!q || stepText(rs).toLowerCase().includes(q));
    const stepVisible = (rs: ReplayStep) => stepSelfMatch(rs) || rs.spans.some(spanMatch);
    return { spanMatch, stepVisible };
  }, [q, failuresOnly]);

  const childVisibleCache = new Map<string, boolean>();
  const ctx: TreeCtx = {
    timeline,
    graph: mode === 'Graph',
    sessionAxis: session ? sessionAxis : null,
    view,
    childVisible: (child) => {
      const cached = childVisibleCache.get(child.session_id);
      if (cached !== undefined) return cached;
      const textOk = q === '' || childText(child).includes(q);
      const failOk = !failuresOnly || sessionHasFailure(ctx.forest, child.session_id, turnTraces);
      const visible = textOk && failOk;
      childVisibleCache.set(child.session_id, visible);
      return visible;
    },
    turnTraces,
    loadingTurns,
    turnErrors,
    onRetryTurn,
    onVisible,
    userToggles,
    onToggle,
    selectedTurnId,
    selectedStepId,
    selectedSpanId,
    selectedMessageId,
    onSelectTurn,
    onSelectStep,
    onSelectSpan,
    onSelectMessage,
    onOpenSession,
    interjectionCountByTurn,
    interjectionSpanIds,
    highlight,
    heat,
    preview,
    filtering,
    failuresOnly,
    q,
    matchers,
    forest,
  };

  const subagents = forest.byId.size;
  const turnCount = overview.turns.length;

  return (
    <div className="@container flex-1 min-w-0 bg-surface flex flex-col z-10">
      <div className="px-3 py-2 border-b border-line flex flex-col gap-1.5">
        <div className="flex items-center gap-2 flex-wrap">
          <SearchBox
            className="h-8 min-w-0! @max-md:basis-full border-transparent! rounded-md! bg-canvas! focus-within:ring-1 focus-within:ring-accent"
            aria-label="Filter or jump to a trace node"
            placeholder="Search or jump…"
            value={filterRaw}
            onChange={(e) => onFilterRawChange(e.target.value)}
          />
          <div className="flex p-0.5 rounded-lg bg-hover">
            {(['Tree', 'Timeline', 'Graph'] as const).map((option) => (
              <button
                type="button"
                key={option}
                className="inline-flex items-center gap-1.5 h-7 px-2.5 rounded-md text-xs text-ink-soft aria-pressed:bg-surface aria-pressed:text-ink aria-pressed:shadow-card"
                aria-pressed={mode === option}
                onClick={() => setMode(option)}
              >
                {option === 'Tree' ? (
                  <RiNodeTree />
                ) : option === 'Graph' ? (
                  <RiFlowChart />
                ) : (
                  <RiBarChartHorizontalLine />
                )}
                {option}
              </button>
            ))}
          </div>
        </div>
        <div className="flex flex-wrap items-center gap-1">
          <Toggle on={failuresOnly} onClick={onToggleFailures} title="Show only the failure path">
            Failures
          </Toggle>
          <Toggle on={heat} onClick={() => setHeat((v) => !v)} title="Tint rows by latency, relative to their siblings">
            Heat
          </Toggle>
          <Toggle
            on={preview}
            onClick={() => setPreview((v) => !v)}
            title="Show a one-line input/output preview under each span"
          >
            I/O
          </Toggle>
          <div className="ml-auto text-[11px] text-ink-soft">
            {timeline ? (
              <TimelineControls
                view={view}
                onChange={setView}
                session={session}
                foldIdle={foldIdle}
                onFoldIdle={() => {
                  setFoldIdle(value => !value);
                  setView(FULL_VIEW);
                }}
                onFocus={position ? () => setView(focusTime(position)) : undefined}
                onScope={next => {
                  setSession(next);
                  const range = next && sessionAxis && turn ? timelinePosition(turn, sessionAxis) : null;
                  setView(range && range.width < 0.1 ? focusTime(range) : FULL_VIEW);
                }}
              />
            ) : (
              <>
                {turnCount} {turnCount === 1 ? 'turn' : 'turns'}
                {subagents > 0 && ` · ${subagents} subagent${subagents === 1 ? '' : 's'}`}
                {filtering && ' · filtered'}
              </>
            )}
          </div>
        </div>
      </div>

      <div ref={viewport} {...(timeline ? gestures : {})} className="flex-1 overflow-y-auto p-1.5">
        <SessionTurns turns={overview.turns} messages={messageLog} externalAgent={overview.external_agent} ctx={ctx} />
      </div>
    </div>
  );
}
