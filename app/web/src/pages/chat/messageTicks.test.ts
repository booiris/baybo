import { expect, it } from 'vitest';
import { messageTickIndices, nearestTick } from './messageTicks';

it('gives every prompt a tick in short conversations', () => {
  expect(messageTickIndices(0)).toEqual([]);
  expect(messageTickIndices(1)).toEqual([0]);
  expect(messageTickIndices(20)).toEqual(Array.from({ length: 20 }, (_, i) => i));
});

it('keeps recent prompts consecutive and spreads larger gaps toward the oldest prompt', () => {
  for (const count of [21, 27, 50, 100, 1327]) {
    const ticks = messageTickIndices(count);
    expect(ticks).toHaveLength(20);
    expect(ticks[0]).toBe(0);
    expect(ticks.slice(-7)).toEqual(Array.from({ length: 7 }, (_, i) => count - 7 + i));
    const gaps = ticks.slice(1).map((tick, i) => tick - ticks[i]);
    expect(gaps[0]).toBeGreaterThan(1);
    expect(gaps).toEqual([...gaps].sort((a, b) => b - a));
    ticks.forEach((tick, i) => expect(nearestTick(ticks, tick)).toBe(i));
  }
});

it('keeps the tick count under the pointer as the history loads', () => {
  const ticks = messageTickIndices(100, 9);
  expect(ticks).toHaveLength(9);
  expect(ticks[0]).toBe(0);
  expect(ticks.slice(-3)).toEqual([97, 98, 99]);
  expect(nearestTick(ticks, ticks[1] - 1)).toBe(1);
  expect(nearestTick(ticks, 1)).toBe(0);
});
