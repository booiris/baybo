import type { Span, Step, TraceTurnSummary, TurnTrace } from '../../types/trace';

interface Window {
  start: number;
  end: number;
}

function interval(node: Span | Step | TraceTurnSummary, now: number): Window | null {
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

export function timelinePosition(node: Span | Step, range: Window) {
  const time = interval(node, range.end);
  if (!time) return null;
  const duration = Math.max(1, range.end - range.start);
  return {
    offset: time.start - range.start,
    left: (time.start - range.start) / duration,
    width: (time.end - time.start) / duration,
  };
}

export function sessionWindow(turns: TraceTurnSummary[], traces: Map<string, TurnTrace>, now: number) {
  let start = Infinity;
  let end = -Infinity;
  for (const turn of turns) {
    const range = turnWindow(turn, traces.get(turn.turn_id), now);
    if (!range) continue;
    start = Math.min(start, range.start);
    end = Math.max(end, range.end);
  }
  return start === Infinity ? null : { start, end };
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

export function visibleBar(position: { left: number; width: number }, view: Viewport) {
  const left = (position.left - view.start) * view.zoom;
  const right = left + position.width * view.zoom;
  if (right < 0 || left > 1) return null;
  return { left: Math.max(0, left), width: Math.min(1, right) - Math.max(0, left) };
}

export function timelineTicks(duration: number, view: Viewport) {
  const seconds = duration >= 1000;
  const units = seconds ? duration / 1000 : duration;
  const step = units / (4 * view.zoom);
  const digits = step > 0 ? Math.max(0, Math.ceil(-Math.log10(step)) + 1) : 0;
  return Array.from({ length: 5 }, (_, i) => {
    const value = Number((units * view.start + step * i).toFixed(digits));
    return value === 0 ? '0' : value + (seconds ? 's' : 'ms');
  });
}
