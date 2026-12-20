export interface JsonRow {
  path: string;
  key: string;
  depth: number;
  value: unknown;
  label: string;
  expandable: boolean;
  open: boolean;
}

export interface FoldState {
  depth: number;
  exceptions: Set<string>;
}

function fieldPath(parent: string, key: string, array: boolean) {
  if (array) return parent + '[' + key + ']';
  return parent + (/^[A-Za-z_$][\w$]*$/.test(key) ? '.' + key : '[' + JSON.stringify(key) + ']');
}

// Search walks collapsed branches too. Paths distinguish array indexes and
// object keys that contain punctuation or repeat in different branches.
export function jsonRows(root: unknown, fold: FoldState, search: string): JsonRow[] {
  const query = search.trim().toLowerCase();
  const rows: JsonRow[] = [];
  const stack = [{ path: '$', key: '$', value: root, depth: 0 }];
  while (stack.length > 0) {
    const node = stack.pop()!;
    const { value, key, depth, path } = node;
    if (value === undefined) continue;
    const group = value !== null && typeof value === 'object';
    const array = Array.isArray(value);
    const keys = group ? Object.keys(value) : [];
    const expandable = keys.length > 0;
    const open = expandable && depth < fold.depth !== fold.exceptions.has(path);
    const label = group ? (array ? '[' + keys.length + ']' : '{' + keys.length + '}') : JSON.stringify(value);
    if (
      query === '' ||
      key.toLowerCase().includes(query) ||
      path.toLowerCase() === query ||
      (!group && label.toLowerCase().includes(query))
    ) {
      rows.push({ ...node, label, expandable, open });
    }
    if (!open && !query) continue;
    for (let i = keys.length - 1; i >= 0; i--) {
      const name = keys[i];
      stack.push({
        key: name,
        depth: depth + 1,
        value: (value as Record<string, unknown>)[name],
        path: fieldPath(path, name, array),
      });
    }
  }
  return rows;
}
