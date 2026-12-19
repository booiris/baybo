import { describe, expect, it } from 'vitest';
import type { Step, TraceTurnSummary, TurnTrace } from '../../types/trace';
import { FULL_VIEW, MAX_ZOOM, pan, sessionWindow, timelinePosition, timelineTicks, turnWindow, visibleBar, zoomAtCenter } from './traceTimeline';

const iso = (ms: number) => new Date(ms).toISOString();
const turn: TraceTurnSummary = {
  session_id: 's1', turn_id: 't1', turn_input_kind: 'user_chat', turn_status_kind: 'completed',
  created_at: iso(0), started_at: iso(100), ended_at: iso(500),
  input_tokens: 1, output_tokens: 2, cached_input_tokens: 0, cache_creation_input_tokens: 0,
};

const step: Step = {
  turn_id: turn.turn_id, id: 's1', kind: { kind: 'llm_iteration' },
  started_at: iso(200), ended_at: iso(400), outcome: { outcome: 'ok' },
};

describe('trace timeline', () => {
  it('preserves offsets and overlaps on the same turn axis', () => {
    const axis = turnWindow(turn, undefined, 1000)!;
    expect(timelinePosition(step, axis)).toEqual({ offset: 100, left: 0.25, width: 0.5 });
    const concurrent = { ...step, started_at: iso(300) };
    expect(timelinePosition(concurrent, axis)).toEqual({ offset: 200, left: 0.5, width: 0.25 });
  });

  it('includes nested spans and uses the same clock for in-flight calls on legacy turns', () => {
    const trace: TurnTrace = {
      ...turn,
      steps: [{ step, spans: [{
        id: 'span', step_id: step.id, started_at: iso(250), ended_at: null,
        kind: { kind: 'llm_call', begin: { model_id: 'm', provider: 'p', input_messages: [] } },
        outcome: { outcome: 'pending' },
      }] }],
    };
    const axis = turnWindow({ ...turn, started_at: null, ended_at: null }, trace, 600)!;
    expect(axis).toEqual({ start: 200, end: 600 });
    expect(timelinePosition(trace.steps[0].spans[0], axis)?.width).toBe(0.875);
  });

  it('handles invalid timestamps and zero-duration turns without invalid CSS', () => {
    expect(turnWindow({ ...turn, started_at: 'invalid' }, undefined, 0)).toBeNull();
    const axis = turnWindow({ ...turn, started_at: iso(200), ended_at: iso(200) }, undefined, 0)!;
    expect(timelinePosition({ ...step, ended_at: iso(200) }, axis)).toEqual({ offset: 0, left: 0, width: 0 });
    expect(timelinePosition({ ...step, ended_at: 'invalid' }, axis)).toBeNull();
  });
});

describe('timeline viewport', () => {
  it('aligns ruler ticks to quarters of the visible time window', () => {
    expect(timelineTicks(2400, FULL_VIEW)).toEqual(['0', '0.6s', '1.2s', '1.8s', '2.4s']);
    expect(timelineTicks(800, pan(2, 0.25))).toEqual(['200ms', '300ms', '400ms', '500ms', '600ms']);
    expect(new Set(timelineTicks(10, pan(MAX_ZOOM, 0.5))).size).toBe(5);
  });

  it('retains gaps between turns and includes live turns without loaded steps', () => {
    const live = { ...turn, turn_id: 't2', started_at: iso(800), ended_at: null };
    const axis = sessionWindow([live, turn], new Map(), 1100)!;
    expect(axis).toEqual({ start: 100, end: 1100 });
    expect(timelinePosition(step, axis)).toEqual({ left: 0.1, width: 0.2, offset: 100 });
    expect(sessionWindow([], new Map(), 0)).toBeNull();
  });

  it('centers zoom, clamps panning and returns to the original scale', () => {
    const zoomed = zoomAtCenter(FULL_VIEW, 2);
    expect(zoomed).toEqual({ zoom: 2, start: 0.25 });
    expect(pan(2, -1).start).toBe(0);
    expect(pan(2, 0.8).start).toBe(0.5);
    expect(zoomAtCenter(zoomed, 0.5)).toEqual(FULL_VIEW);
    expect(zoomAtCenter(zoomed, MAX_ZOOM).zoom).toBe(MAX_ZOOM);
  });

  it('clips bars without pinning offscreen calls to the viewport edges', () => {
    const view = pan(2, 0.25);
    expect(visibleBar({ left: 0, width: 1 }, view)).toEqual({ left: 0, width: 1 });
    expect(visibleBar({ left: 0.5, width: 0.5 }, view)).toEqual({ left: 0.5, width: 0.5 });
    expect(visibleBar({ left: 0.5, width: 0 }, view)).toEqual({ left: 0.5, width: 0 });
    expect(visibleBar({ left: 0, width: 0.125 }, view)).toBeNull();
    expect(visibleBar({ left: 0.8, width: 0.1 }, view)).toBeNull();
  });
});
