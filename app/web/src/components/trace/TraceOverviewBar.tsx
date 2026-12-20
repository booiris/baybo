/**
 * A full-width "trace overview" strip above the tree — bench-web's FlowRail
 * glance header: a clickable sequence minimap (one cell per step/span across the
 * whole session, colour-coded by kind, red for failures), token totals, wall-
 * clock, and per-tool call counts. Clicking a cell selects that node and scrolls
 * the tree to it. Loaded trees supply cells, counts and tools. Unloaded turns
 * still contribute the token totals recorded in their summaries.
 */
import { useMemo, useState } from 'react';
import { RiArrowDownSLine, RiArrowRightSLine, RiTimeLine, RiSpeedUpLine } from 'react-icons/ri';
import type { LifecycleState, TraceOverview, TraceTurnSummary, TurnTrace } from '../../types/trace';
import type { TraceGroup } from './traceFormat';
import {
  durationMs,
  formatDuration,
  formatTok,
  nodeGroup,
  spanToolName,
  spanVisualOf,
  stepVisual,
  turnTokens,
  TRACE_LEGEND,
} from './traceFormat';
import { failureCount, turnFailed, type JumpTarget } from './traceTreeModel';

interface Cell {
  key: string;
  turnId: string;
  stepId: string;
  spanId: string | null;
  cellClass: string;
  failed: boolean;
  group: TraceGroup;
  label: string;
}

interface Aggregate {
  cells: Cell[];
  failures: JumpTarget[];
  slowest: (JumpTarget & { ms: number }) | null;
  loaded: number;
  stepCount: number;
  spanCount: number;
  toolCounts: [string, number][];
}

function isFail(outcome: LifecycleState['outcome']): boolean {
  return outcome === 'failed' || outcome === 'cancelled';
}

function buildAggregate(overview: TraceOverview, turnTraces: Map<string, TurnTrace>): Aggregate {
  const cells: Cell[] = [];
  const failures: JumpTarget[] = [];
  let slowest: Aggregate['slowest'] = null;
  let loaded = 0;
  const tools = new Map<string, number>();
  let stepCount = 0;
  let spanCount = 0;

  for (const turn of overview.turns) {
    const trace = turnTraces.get(turn.turn_id);
    const count = trace ? failureCount(trace, target => failures.push(target)) : 0;
    if (count === 0 && turnFailed(turn.turn_status_kind)) {
      failures.push({ turnId: turn.turn_id, stepId: null, spanId: null });
    }
    if (!trace) continue;
    loaded++;
    for (const rs of trace.steps) {
      stepCount += 1;
      for (const span of rs.spans) {
        const ms = durationMs(span);
        if (ms != null && (!slowest || ms > slowest.ms)) {
          slowest = { turnId: turn.turn_id, stepId: rs.step.id, spanId: span.id, ms };
        }
      }
      if (rs.step.kind.kind === 'llm_iteration') {
        for (const span of rs.spans) {
          spanCount += 1;
          const v = spanVisualOf(span);
          const failed = isFail(span.outcome.outcome);
          let label = v.label;
          if (span.kind.kind === 'llm_call') {
            label = span.kind.begin.model_id;
          } else {
            label = span.kind.begin.tool_name;
            tools.set(label, (tools.get(label) ?? 0) + 1);
          }
          cells.push({
            key: span.id,
            turnId: turn.turn_id,
            stepId: rs.step.id,
            spanId: span.id,
            cellClass: failed ? 'bg-err' : v.cell,
            failed,
            group: nodeGroup(v, span.outcome, spanToolName(span)),
            label,
          });
        }
      } else {
        spanCount += rs.spans.length;
        const v = stepVisual(rs.step.kind.kind);
        // Fail if the step OR any nested span failed — matches the tree's
        // roll-up (traceTreeModel.failureCount) so the overview's dots agree.
        const failed = isFail(rs.step.outcome.outcome) || rs.spans.some((s) => isFail(s.outcome.outcome));
        // Mirror the tree's row-click (onStepClick): a single-span step selects
        // that span, so the cell must carry the span id — otherwise clicking the
        // cell vs the row would select different nodes and the tree selection
        // wouldn't light this cell.
        const single = rs.spans.length === 1 ? rs.spans[0] : null;
        cells.push({
          key: rs.step.id,
          turnId: turn.turn_id,
          stepId: rs.step.id,
          spanId: single ? single.id : null,
          cellClass: failed ? 'bg-err' : v.cell,
          failed,
          group: failed ? 'failed' : v.group,
          label: v.label,
        });
      }
    }
  }

  const toolCounts = [...tools.entries()].sort((a, b) => (b[1] - a[1] !== 0 ? b[1] - a[1] : a[0].localeCompare(b[0])));
  return { cells, stepCount, spanCount, toolCounts, failures, slowest, loaded };
}

// Wall-clock across the session: earliest start → latest end, using `now` as the
// upper bound while any turn is still running (so it doesn't under-report or
// vanish mid-session, matching the header's live per-turn duration).
function overallDuration(turns: TraceTurnSummary[]): number | null {
  let minS = Infinity;
  let maxE = -Infinity;
  let running = false;
  for (const j of turns) {
    if (j.started_at == null) continue;
    minS = Math.min(minS, new Date(j.started_at).getTime());
    if (j.ended_at != null) maxE = Math.max(maxE, new Date(j.ended_at).getTime());
    else running = true;
  }
  if (minS === Infinity) return null;
  const end = running ? Date.now() : maxE;
  if (end === -Infinity) return null;
  return Math.max(0, end - minS);
}

function Stat({ label, value }: { label: string; value: string }) {
  return (
    <span className="inline-flex items-baseline gap-1.5 tabular-nums">
      <span className="text-xs text-ink-soft">{label}</span>
      <span className="font-mono text-xs text-ink">{value}</span>
    </span>
  );
}

export function TraceOverviewBar({
  overview,
  turnTraces,
  loadingTurns,
  highlight,
  onHighlight,
  selectedSpanId,
  selectedStepId,
  selectedTurnId,
  onJump,
  onLoadAll,
  errors,
}: {
  overview: TraceOverview;
  turnTraces: Map<string, TurnTrace>;
  loadingTurns: Set<string>;
  /** Legend group to highlight; non-matching cells dim. `null` = no highlight. */
  highlight: TraceGroup | null;
  onHighlight: (g: TraceGroup | null) => void;
  selectedSpanId: string | null;
  selectedStepId: string | null;
  selectedTurnId: string;
  onJump: (target: JumpTarget) => void;
  onLoadAll: () => void;
  errors: number;
}) {
  const [open, setOpen] = useState(false);

  const { cells, stepCount, spanCount, toolCounts, failures, slowest, loaded } = useMemo(
    () => buildAggregate(overview, turnTraces),
    [overview, turnTraces],
  );

  const tokens = useMemo(() => {
    let input = 0;
    let output = 0;
    let cached = 0;
    for (const j of overview.turns) {
      const t = turnTokens(j, turnTraces.get(j.turn_id));
      input += t.input;
      output += t.output;
      cached += t.cached + t.cacheCreate;
    }
    return { input, output, cached };
  }, [overview, turnTraces]);

  const dur = overallDuration(overview.turns);
  const partial = !overview.external_agent && loaded < overview.turns.length;
  const current = failures.findIndex(target =>
    target.turnId === selectedTurnId && target.spanId === selectedSpanId &&
    (target.spanId != null || target.stepId === selectedStepId)
  );
  const next = failures.at(current + 1) ?? failures.at(0);

  return (
    <div className="shrink-0 border-b border-line bg-surface px-5 pb-2.5 max-h-[30%] overflow-y-auto">
      <div className="flex items-center gap-x-3 gap-y-2 flex-wrap">
        <button
          type="button"
          aria-expanded={open}
          onClick={() => setOpen((v) => !v)}
          className="flex items-center gap-1 text-[13px] font-medium hover:text-accent"
        >
          {open ? <RiArrowDownSLine /> : <RiArrowRightSLine />}
          Overview
        </button>
        {dur !== null && (
          <span className="flex items-center gap-1.5 text-xs font-medium tabular-nums" title="Session duration">
            <RiTimeLine className="text-sm text-ink-soft" />
            {formatDuration(dur)}
          </span>
        )}
        <span className="flex items-center gap-3 border-l border-line pl-3">
          <Stat label="Input" value={formatTok(tokens.input)} />
          <Stat label="Output" value={formatTok(tokens.output)} />
          {tokens.cached > 0 && <Stat label="Cached" value={formatTok(tokens.cached)} />}
        </span>
        {!overview.external_agent && (
          <span className="flex items-center gap-3 border-l border-line pl-3">
            {loaded > 0 && <>
              <Stat label="Steps" value={String(stepCount)} />
              <Stat label="Spans" value={String(spanCount)} />
            </>}
            {partial && (
              <button type="button" className="text-xs text-accent hover:underline"
                title="Counts cover loaded turns only. Load all turns for a full comparison."
                onClick={onLoadAll}>
                {loaded}/{overview.turns.length} turns · Load all
              </button>
            )}
          </span>
        )}
        {errors > 0 && <span className="text-xs text-err">{errors} unavailable</span>}
        {slowest && (
          <button type="button" onClick={() => onJump(slowest)}
            title={partial ? 'Jump to slowest loaded call' : 'Jump to slowest call'}
            className="flex items-center gap-1.5 rounded-md bg-canvas px-2 py-1 text-xs text-ink-soft hover:bg-hover">
            <RiSpeedUpLine className="text-sm" />
            Slowest{partial ? ' loaded' : ''} <span className="font-medium tabular-nums text-ink">{formatDuration(slowest.ms)}</span>
          </button>
        )}
        {next && (
          <button
            type="button"
            title="Jump to the next failure"
            onClick={() => onJump(next)}
            className="rounded-md bg-err/10 px-2 py-1 text-xs font-medium text-err hover:bg-err/15"
          >
            {failures.length} {failures.length === 1 ? 'failure' : 'failures'} →
          </button>
        )}
        {loadingTurns.size > 0 && (
          <span className="text-[11px] text-ink-soft italic">loading {loadingTurns.size}…</span>
        )}
      </div>

      {open && (
        <div className="mt-2 flex flex-wrap items-center gap-x-4 gap-y-1">
          <div className="empty:hidden flex flex-wrap min-w-0 gap-[3px] max-h-20 overflow-y-auto p-1">
            {cells.map((c) => {
              const selected =
                c.spanId != null ? c.spanId === selectedSpanId : c.stepId === selectedStepId;
              return (
                <button
                  key={c.key}
                  type="button"
                  title={`${c.label}${c.failed ? ' · failed' : ''}`}
                  aria-current={selected}
                  onClick={() => onJump(c)}
                  className={`h-4 w-3 rounded-[3px] hover:opacity-70 transition-opacity ${
                    c.cellClass
                  } ${selected ? 'ring-2 ring-ink ring-offset-1' : ''} ${
                    highlight != null && c.group !== highlight ? 'opacity-20' : ''
                  }`}
                />
              );
            })}
          </div>
          <div className="flex items-center gap-x-1 gap-y-1 flex-wrap text-xs text-ink-soft">
            {TRACE_LEGEND.map((l) => {
              const on = highlight === l.group;
              return (
                <button
                  key={l.group}
                  aria-pressed={on}
                  type="button"
                  onClick={() => onHighlight(on ? null : l.group)}
                  title={on ? `Showing all — click to clear` : `Highlight ${l.label} nodes`}
                  className={`inline-flex items-center gap-1.5 rounded-lg px-1.5 py-1 transition-colors ${
                    on ? 'bg-selected text-accent font-medium' : 'hover:bg-hover'
                  }`}
                >
                  <span className={`inline-block size-2 rounded-full ${l.cell}`} />
                  {l.label}
                </button>
              );
            })}
            {highlight != null && (
              <button
                type="button"
                onClick={() => onHighlight(null)}
                className="font-medium text-accent-hover hover:underline cursor-pointer"
              >
                Clear
              </button>
            )}
          </div>
        </div>
      )}

      {open && toolCounts.length > 0 && (
        <div className="mt-1.5 flex items-center gap-2">
          <span className="text-xs text-ink-soft shrink-0">Tools</span>
          <div className="flex gap-1.5 overflow-x-auto">
            {toolCounts.map(([name, count]) => (
              <span
                key={name}
                className="inline-flex shrink-0 items-center gap-2 rounded-lg px-2 py-1 text-xs bg-canvas"
              >
                <span className="text-ink font-medium">{name}</span>
                <span className="text-ink-soft">{count}</span>
              </span>
            ))}
          </div>
        </div>
      )}
    </div>
  );
}
