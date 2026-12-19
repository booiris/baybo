import { describe, expect, it } from 'vitest';
import type { Span } from '../../types/trace';
import { callBranches } from './traceGraph';

const model: Span = {
  id: 'm',
  step_id: 'step',
  started_at: new Date(0).toISOString(),
  outcome: { outcome: 'ok' },
  kind: { kind: 'llm_call', begin: { model_id: 'm', provider: 'p', input_messages: [] } },
};
function tool(id: string, parent?: string): Span {
  return {
    ...model,
    id,
    kind: {
      kind: 'tool_call',
      begin: {
        tool_name: 'read',
        params: {},
        triggered_by: parent == null ? null : { llm_span_id: parent, tool_use_id: id },
      },
    },
  };
}

describe('callBranches', () => {
  it('groups parallel calls by recorded origin even if a tool precedes the model', () => {
    const nodes = callBranches([tool('a', 'm'), model, tool('b', 'm'), tool('c'), tool('d', 'missing')], () => true);
    expect(nodes.map((node) => node.span.id)).toEqual(['m', 'c', 'd']);
    expect(nodes[0].children.map((node) => node.index)).toEqual([0, 2]);
  });

  it('keeps the path and original ordinal for a matching tool', () => {
    const nodes = callBranches([model, tool('a', 'm'), tool('b', 'm')], (span) => span.id === 'b');
    expect(nodes).toHaveLength(1);
    expect(nodes[0].span).toBe(model);
    expect(nodes[0].children.map((node) => node.index)).toEqual([2]);
    expect(callBranches([model], () => false)).toEqual([]);
  });
});
