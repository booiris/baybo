const MAX_TICKS = 20;

export function messageTickIndices(messageCount: number, limit = MAX_TICKS): number[] {
  const count = Math.min(messageCount, limit);
  if (count === 0) return [];
  const indices = [0];
  const recent = Math.ceil(count / 3);
  let skipped = messageCount - count;
  for (let i = 1; i < count; i++) {
    // Reserve consecutive ticks for the newest third. Weight the older
    // gaps by n, n-1, …, 1, rounding extra skips toward the oldest end.
    const gapsLeft = count - recent - i + 1;
    const extra = gapsLeft > 0 ? Math.ceil(2 * skipped / (gapsLeft + 1)) : 0;
    indices.push(indices[i - 1] + 1 + extra);
    skipped -= extra;
  }
  return indices;
}

export function nearestTick(indices: number[], messageIndex: number): number {
  return indices.reduce((best, index, i) =>
    Math.abs(index - messageIndex) < Math.abs(indices[best] - messageIndex) ? i : best,
  0);
}
