import { useCallback, useRef, useState, type ReactNode } from 'react';
import { RiArrowDownLine, RiArrowUpLine, RiExpandUpDownLine, RiLayoutColumnLine } from 'react-icons/ri';
import type { components, operations } from '../../api/schema';
import { useDismiss } from '../useDismiss';
import { Timestamp } from '../AdminTable';

export type TraceQuery = NonNullable<operations['list_traces']['parameters']['query']>;
type SortKey = NonNullable<TraceQuery['sort']>;
export type TraceOrder = { sort: SortKey; ascending: boolean };
export type TraceSummary = components['schemas']['TraceSessionSummary'];
type ColumnKey = SortKey | 'span_count' | 'input_tokens' | 'output_tokens' | 'cached_input_tokens';

interface Column {
  id: ColumnKey;
  label: string;
  width: number;
  render: (row: TraceSummary) => ReactNode;
}

const STATUS_BADGE_CLASS: Record<components['schemas']['TurnStatusKind'], string> = {
  pending: 'bg-hover text-ink-soft',
  in_progress: 'bg-info/10 text-info',
  stuck: 'bg-warn/10 text-warn',
  completed: 'bg-ok/10 text-ok',
  failed: 'bg-err/10 text-err',
  cancelled: 'bg-hover text-ink-soft',
};

const KIND_BADGE_CLASS: Record<components['schemas']['SessionKind'], string> = {
  user: 'bg-hover text-ink-soft',
  cron: 'bg-warn/15 text-warn',
  subagent: 'bg-brand/10 text-accent',
  issue: 'bg-info/15 text-info',
  super_agent_session: 'bg-info/15 text-info',
  super_agent_work: 'bg-info/15 text-info',
};

function formatNumber(n: number): string {
  if (n < 1_000) return n.toString();
  if (n < 1_000_000) return `${(n / 1_000).toFixed(1)}k`;
  return `${(n / 1_000_000).toFixed(2)}M`;
}
function KindBadge({ kind }: { kind: components['schemas']['SessionKind'] }) {
  return <span className={`status-badge ${KIND_BADGE_CLASS[kind]}`}>{kind}</span>;
}

function StatusBadge({ status }: { status?: components['schemas']['TurnStatus'] | null }) {
  if (!status) {
    return <span className="status-badge bg-hover text-ink-soft">no turns</span>;
  }
  const cls = STATUS_BADGE_CLASS[status.kind];
  return (
    <span className={`status-badge ${cls}`} title={status.reason ?? status.cancel_reason ?? undefined}>
      {status.kind.replace('_', ' ')}
    </span>
  );
}

const columns: Column[] = [
  {
    id: 'session_id',
    label: 'Session ID',
    width: 168,
    render: (row) => (
      <div>
        <code title={row.session_id} className="block truncate text-xs">
          {row.session_id}
        </code>
        <KindBadge kind={row.kind} />
      </div>
    ),
  },
  { id: 'created_at', label: 'Created', width: 106, render: (row) => <Timestamp iso={row.created_at} /> },
  { id: 'last_active', label: 'Last active', width: 116, render: (row) => <Timestamp iso={row.last_active} /> },
  { id: 'status', label: 'Status', width: 116, render: (row) => <StatusBadge status={row.latest_turn_status} /> },
  { id: 'turn_count', label: 'Turns', width: 78, render: (row) => row.turn_count },
  { id: 'span_count', label: 'Spans', width: 68, render: (row) => row.span_count },
  { id: 'input_tokens', label: 'Input', width: 70, render: (row) => formatNumber(row.input_tokens) },
  { id: 'output_tokens', label: 'Output', width: 74, render: (row) => formatNumber(row.output_tokens) },
  {
    id: 'cached_input_tokens',
    label: 'Cached',
    width: 85,
    render: (row) => (
      <>
        {formatNumber(row.cached_input_tokens)}
        {row.cache_creation_input_tokens > 0 && (
          <span className="block text-xs">(+{formatNumber(row.cache_creation_input_tokens)})</span>
        )}
      </>
    ),
  },
];

const STORAGE_KEY = 'baybo.trace.hiddenColumns';
const DEFAULT_ORDER: TraceOrder = { sort: 'last_active', ascending: false };

function readHidden() {
  try {
    const saved: unknown = JSON.parse(localStorage.getItem(STORAGE_KEY) ?? '[]');
    if (Array.isArray(saved)) return columns.filter(({ id }) => saved.includes(id)).map(({ id }) => id);
  } catch {
    // Private windows may block storage.
  }
  return [];
}

function sortable(id: ColumnKey): id is SortKey {
  return id === 'session_id' || id === 'created_at' || id === 'last_active' || id === 'status' || id === 'turn_count';
}

function numeric(id: ColumnKey) {
  return id === 'turn_count' || !sortable(id);
}

export function useTraceColumns(initialOrder = DEFAULT_ORDER) {
  const [hidden, setHidden] = useState(readHidden);
  const [order, setOrder] = useState(initialOrder);
  const [open, setOpen] = useState(false);
  const root = useRef<HTMLDivElement>(null);
  const trigger = useRef<HTMLButtonElement>(null);
  const onDismiss = useCallback(() => setOpen(false), []);
  useDismiss({ open, root, trigger, onDismiss });

  function save(next: ColumnKey[]) {
    setHidden(next);
    if (next.includes(order.sort)) setOrder(DEFAULT_ORDER);
    try {
      localStorage.setItem(STORAGE_KEY, JSON.stringify(next));
    } catch {
      /* Session only. */
    }
  }

  const visible = columns.filter(({ id }) => !hidden.includes(id));
  const menu = (
    <div className="relative" ref={root}>
      <button
        type="button"
        ref={trigger}
        aria-expanded={open}
        className="inline-flex items-center gap-2 px-4 h-9 rounded-xl border border-line hover:bg-hover text-sm font-medium"
        onClick={() => setOpen(!open)}
      >
        <RiLayoutColumnLine /> Columns
      </button>
      {open && (
        <div
          role="group"
          aria-label="Visible columns"
          className="absolute right-0 top-full mt-2 bg-surface border border-line shadow-panel rounded-xl p-1.5 w-48 z-30"
        >
          {columns.map(({ id, label }) => (
            <label
              key={id}
              className="flex items-center gap-2 px-2 h-8 text-sm rounded-md hover:bg-hover cursor-pointer"
            >
              <input
                type="checkbox"
                className="accent-accent"
                checked={!hidden.includes(id)}
                onChange={(e) => save(e.target.checked ? hidden.filter((k) => k !== id) : [...hidden, id])}
              />
              {label}
            </label>
          ))}
          <button
            type="button"
            className="text-xs text-accent w-full h-8 border-t border-line mt-1"
            onClick={() => {
              save([]);
              setOrder(DEFAULT_ORDER);
            }}
          >
            Reset columns and sort
          </button>
        </div>
      )}
    </div>
  );

  const headers = visible.map(({ id, label, width }) => {
    const active = order.sort === id;
    const Icon = active ? (order.ascending ? RiArrowUpLine : RiArrowDownLine) : RiExpandUpDownLine;
    return (
      <th
        key={id}
        style={{ width }}
        className={numeric(id) ? 'text-right!' : ''}
        aria-sort={active ? (order.ascending ? 'ascending' : 'descending') : undefined}
      >
        {sortable(id) ? (
          <button
            type="button"
            onClick={() => setOrder({ sort: id, ascending: active ? !order.ascending : id === 'session_id' })}
            className={'inline-flex items-center gap-1 hover:text-ink ' + (active ? 'text-accent' : '')}
          >
            {label}
            <Icon />
          </button>
        ) : (
          label
        )}
      </th>
    );
  });
  const cells = (row: TraceSummary) =>
    visible.map(({ id, render }) => (
      <td key={id} className={numeric(id) ? 'text-right tabular-nums text-ink-soft' : ''}>
        {render(row)}
      </td>
    ));
  return { menu, headers, cells, order, minWidth: visible.reduce((total, col) => total + col.width, 180) };
}
