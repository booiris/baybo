import { describe, expect, it } from 'vitest';
import { jsonRows } from './traceJsonRows';

const collapsed = { depth: 1, exceptions: new Set<string>() };
const span = { id: 's', args: { 'foo.bar': [false, null, 'Mixed Case'], retries: 0 } };

describe('JSON fields', () => {
  it('uses unambiguous paths and preserves falsy values', () => {
    const all = jsonRows(span, { ...collapsed, depth: Infinity }, '');
    expect(all.filter((row) => !row.expandable).map((row) => [row.path, row.label])).toEqual([
      ['$.id', '"s"'],
      ['$.args["foo.bar"][0]', 'false'],
      ['$.args["foo.bar"][1]', 'null'],
      ['$.args["foo.bar"][2]', '"Mixed Case"'],
      ['$.args.retries', '0'],
    ]);
  });

  it('finds fields, scalar values and exact paths beneath folded nodes', () => {
    for (const query of ['MiXeD', '$.args["foo.bar"][2]']) {
      expect(jsonRows(span, collapsed, query).map((row) => row.value)).toEqual(['Mixed Case']);
    }
    expect(jsonRows(span, collapsed, 'RETRIES')[0].value).toBe(0);
    expect(jsonRows(span, collapsed, '')).toHaveLength(3);
    expect(jsonRows(span, { depth: 1, exceptions: new Set(['$.args']) }, '')).toHaveLength(5);
  });

  it('searches a large array without expanding its siblings', () => {
    const data = { items: Array.from({ length: 10000 }, (_, i) => 'item-' + i) };
    expect(jsonRows(data, collapsed, '')).toHaveLength(2);
    expect(jsonRows(data, collapsed, 'item-9999').map((row) => row.path)).toEqual(['$.items[9999]']);
  });
});
