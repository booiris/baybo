import type { Span, Step, TraceTurnSummary, TurnTrace } from '../../types/trace';

interface Gap {
  start: number;
  elapsed: number;
  duration: number;
}

export interface TimeAxis {
  gaps?: Gap[];
  start: number;
  end: number;
}

function interval(node: Span | Step | TraceTurnSummary, now: number): TimeAxis | null {
  if (node.started_at == null) return null;
  const start = Date.parse(node.started_at);
  const end = node.ended_at == null ? now : Date.parse(node.ended_at);
  if (!Number.isFinite(start) || !Number.isFinite(end)) return null;
  return { start, end: Math.max(start, end) };
}

// A per-turn axis keeps millisecond calls legible across long user pauses.
// Compute the bounds before filtering so hiding siblings never moves a bar.
export function turnWindow(turn: TraceTurnSummary, trace: TurnTrace | undefined, now: number) {
  let start = Infinity;
  let end = -Infinity;
  function include(node: TraceTurnSummary | Step | Span) {
    const range = interval(node, now);
    if (!range) return;
    start = Math.min(start, range.start);
    end = Math.max(end, range.end);
  }
  include(turn);
  for (const { step, spans } of trace?.steps ?? []) {
    include(step);
    for (const span of spans) include(span);
  }
  return start === Infinity ? null : { start, end };
}

export function axisDuration(axis: TimeAxis) {
  const last = axis.gaps?.at(-1);
  return last ? last.elapsed + (axis.end - last.start - last.duration) : axis.end - axis.start;
}

function lastGap(axis: TimeAxis, key: 'start' | 'elapsed', value: number) {
  const gaps = axis.gaps;
  if (!gaps) return;
  let lo = 0;
  let hi = gaps.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (gaps[mid][key] <= value) lo = mid + 1;
    else hi = mid;
  }
  return gaps[lo - 1];
}

function elapsedAt(time: number, axis: TimeAxis) {
  const gap = lastGap(axis, 'start', time);
  return gap ? gap.elapsed + Math.max(0, time - gap.start - gap.duration) : time - axis.start;
}

export function timelinePosition(node: Span | Step | TraceTurnSummary, axis: TimeAxis) {
  const time = interval(node, axis.end);
  if (!time) return null;
  const duration = Math.max(1, axisDuration(axis));
  const start = elapsedAt(time.start, axis);
  return {
    offset: time.start - axis.start,
    left: start / duration,
    width: (elapsedAt(time.end, axis) - start) / duration,
  };
}

export const MIN_IDLE_MS = 1000;

export function sessionWindow(
  turns: TraceTurnSummary[], traces: Map<string, TurnTrace>, now: number, foldIdle = false,
): TimeAxis | null {
  const ranges = turns.flatMap(turn => turnWindow(turn, traces.get(turn.turn_id), now) ?? []);
  if (ranges.length === 0) return null;
  ranges.sort((a, b) => a.start - b.start);
  const start = ranges[0].start;
  let end = start;
  let folded = 0;
  const gaps: Gap[] = [];
  for (const range of ranges) {
    const duration = range.start - end;
    if (foldIdle && duration >= MIN_IDLE_MS) {
      gaps.push({ start: end, elapsed: end - start - folded, duration });
      folded += duration;
    }
    end = Math.max(end, range.end);
  }
  return gaps.length > 0 ? { start, end, gaps } : { start, end };
}

export const MAX_ZOOM = 1024;
export const FULL_VIEW = { zoom: 1, start: 0 };
export type Viewport = typeof FULL_VIEW;

export function pan(zoom: number, start: number): Viewport {
  return { zoom, start: Math.max(0, Math.min(1 - 1 / zoom, start)) };
}

export function zoomAtCenter(view: Viewport, factor: number) {
  const zoom = Math.min(MAX_ZOOM, Math.max(1, view.zoom * factor));
  return pan(zoom, view.start + (1 / view.zoom - 1 / zoom) / 2);
}

export function zoomRange(view: Viewport, from: number, to: number) {
  const width = Math.abs(to - from) / view.zoom;
  const zoom = Math.min(MAX_ZOOM, 1 / width);
  return pan(zoom, view.start + (from + to) / (2 * view.zoom) - 0.5 / zoom);
}

export function focusTime(position: { left: number; width: number }) {
  const zoom = Math.min(MAX_ZOOM, Math.max(1, 0.6 / position.width));
  return pan(zoom, position.left + position.width / 2 - 0.5 / zoom);
}

export function visibleBar(position: { left: number; width: number }, view: Viewport) {
  const left = (position.left - view.start) * view.zoom;
  const right = left + position.width * view.zoom;
  if (right < 0 || left > 1) return null;
  return { left: Math.max(0, left), width: Math.min(1, right) - Math.max(0, left) };
}

export function timelineTicks(axis: TimeAxis, view: Viewport) {
  const duration = axisDuration(axis);
  const seconds = axis.end - axis.start >= 1000;
  const units = seconds ? duration / 1000 : duration;
  const step = units / (4 * view.zoom);
  const digits = step > 0 ? Math.max(0, Math.ceil(-Math.log10(step)) + 1) : 0;
  return Array.from({ length: 5 }, (_, i) => {
    const elapsed = duration * (view.start + i / (4 * view.zoom));
    const gap = lastGap(axis, 'elapsed', elapsed);
    const offset = gap ? gap.start - axis.start + gap.duration + elapsed - gap.elapsed : elapsed;
    const value = Number((seconds ? offset / 1000 : offset).toFixed(digits));
    return value === 0 ? '0' : value + (seconds ? 's' : 'ms');
  });
}
