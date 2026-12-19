import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { TurnRequests, type TurnRequest } from './turnRequests';
import type { TurnTrace } from '../../types/trace';

const turns: TurnRequest[] = Array.from({ length: 120 }, (_, index) => ({
  turnId: String(index),
  status: 'pending',
}));

beforeEach(() => {
  vi.useFakeTimers();
});
afterEach(() => {
  vi.useRealTimers();
});

describe('turn loading', () => {
  it('bounds parallelism, jumps the queue for the selection and batches completed turns', async () => {
    const publish = vi.fn<(loading: Set<string>, batch: Map<string, TurnTrace>) => void>();
    const calls: string[] = [];
    const pool = new TurnRequests(async (turnId) => {
      calls.push(turnId);
      await new Promise((resolve) => setTimeout(resolve, 1));
      return { turn_id: turnId, session_id: 's', turn_input_kind: 'user_chat', turn_status_kind: 'pending', steps: [] };
    }, publish);
    pool.schedule(turns);
    pool.schedule(turns, '119');
    expect(calls).toHaveLength(6);
    await vi.advanceTimersByTimeAsync(1);
    expect(calls[6]).toBe('119');
    await vi.runAllTimersAsync();
    expect(new Set(calls).size).toBe(turns.length);
    expect(calls).toHaveLength(turns.length);
    expect(pool.hasStatus('119', 'pending')).toBe(true);
    expect(publish.mock.calls.length).toBeLessThan(5);
    expect(publish.mock.calls.flatMap(([, batch]) => [...batch.keys()])).toHaveLength(turns.length);
  });

  it('cancels requests and pending renders when leaving a session', async () => {
    const publish = vi.fn<(loading: Set<string>, batch: Map<string, TurnTrace>) => void>();
    const signals: AbortSignal[] = [];
    const pool = new TurnRequests(async (_, signal) => {
      signals.push(signal);
      return null;
    }, publish);
    pool.schedule(turns);
    pool.cancel();
    await vi.runAllTimersAsync();
    expect(signals).toHaveLength(6);
    expect(signals.every((signal) => signal.aborted)).toBe(true);
    expect(publish).not.toHaveBeenCalled();
  });
});
