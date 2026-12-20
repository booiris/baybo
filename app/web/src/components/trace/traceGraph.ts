import type { Span } from '../../types/trace';

interface CallNode {
  span: Span;
  index: number;
  children: CallNode[];
}

// Match by recorded provenance even when the gateway returns equal-time
// siblings out of order. Keep a filtered parent for a matching tool.
export function callBranches(spans: Span[], visible: (span: Span) => boolean) {
  const nodes: CallNode[] = spans.map((span, index) => ({ span, index, children: [] }));
  const models = new Map(
    nodes.filter((node) => node.span.kind.kind === 'llm_call').map((node) => [node.span.id, node]),
  );
  const roots: CallNode[] = [];
  for (const node of nodes) {
    const kind = node.span.kind;
    const id = kind.kind === 'tool_call' ? kind.begin.triggered_by?.llm_span_id : undefined;
    const model = id == null ? undefined : models.get(id);
    if (model) {
      if (visible(node.span)) model.children.push(node);
    } else {
      roots.push(node);
    }
  }
  return roots.filter((node) => node.children.length > 0 || visible(node.span));
}
