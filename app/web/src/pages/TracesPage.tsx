import { useLayoutEffect, useEffect, useMemo, useRef, useState } from 'react';
import { Link, Outlet, useLocation, useOutletContext, useSearchParams } from 'react-router-dom';
import { RiLayoutRightLine, RiNodeTree, RiRefreshLine } from 'react-icons/ri';
import { MockToggle, TablePagination } from '../components/AdminTable';
import { useTraceColumns, type TraceQuery, type TraceOrder, type TraceSummary } from '../components/trace/TraceColumns';
import { TraceDrawer } from './TraceDrawer';
import { AdminLoadError } from '../components/AdminLoadError';
import { Button } from '../components/Button';
import { SearchBox } from '../components/SearchBox';
import { SelectBox } from '../components/SelectBox';
import { useAdminClient, useAuth } from '../api/auth';
import type { components } from '../api/schema';
import { useMockMode, MOCK_TRACE_SUMMARIES } from '../api/mock';

type TurnStatusKind = components['schemas']['TurnStatusKind'];
type SessionKind = components['schemas']['SessionKind'];

const PAGE_SIZE_OPTIONS = [20, 50, 100];
const DEFAULT_PAGE_SIZE = 20;
const MAX_SAVED_LISTS = 10;

// Smart-poll cadence: only re-fetch when the visible page contains an
// in-flight session. Static pages (everything terminal) just sit.
const ACTIVE_POLL_MS = 5_000;

const STATUS_OPTIONS: { value: 'all' | TurnStatusKind; label: string }[] = [
  { value: 'all', label: 'All Statuses' },
  { value: 'in_progress', label: 'In Progress' },
  { value: 'pending', label: 'Pending' },
  { value: 'stuck', label: 'Stuck' },
  { value: 'completed', label: 'Completed' },
  { value: 'failed', label: 'Failed' },
  { value: 'cancelled', label: 'Cancelled' },
];

const KIND_OPTIONS: { value: 'all' | SessionKind; label: string }[] = [
  { value: 'all', label: 'All Kinds' },
  { value: 'user', label: 'User' },
  { value: 'subagent', label: 'Subagent' },
  { value: 'cron', label: 'Cron' },
  { value: 'issue', label: 'Issue' },
  { value: 'super_agent_session', label: 'SuperAgentSession' },
  { value: 'super_agent_work', label: 'Worker' },
];

// Only genuinely in-flight kinds keep the list poll alive. `stuck` is
// excluded on purpose: a stuck row never advances on its own, so polling
// for it would run forever with nothing to observe.
const ACTIVE_KINDS: TurnStatusKind[] = ['pending', 'in_progress'];

function applyMockFilters(
  rows: TraceSummary[],
  status: 'all' | TurnStatusKind,
  kind: 'all' | SessionKind,
  query: string,
  order: TraceOrder,
  minTurns: number,
  since?: string,
  until?: string,
): TraceSummary[] {
  let out = rows.filter((row) => row.turn_count >= minTurns);
  if (status !== 'all') {
    out = out.filter((r) => r.latest_turn_status?.kind === status);
  }
  if (kind !== 'all') {
    out = out.filter((r) => r.kind === kind);
  }
  if (query) {
    const needle = query.toLowerCase();
    out = out.filter(
      (r) => r.session_id.toLowerCase().includes(needle) || r.title?.toLowerCase().includes(needle) === true,
    );
  }
  if (since != null && since !== '') {
    const t = new Date(since).getTime();
    out = out.filter((r) => new Date(r.last_active).getTime() >= t);
  }
  if (until != null && until !== '') {
    const t = new Date(until).getTime();
    out = out.filter((r) => new Date(r.last_active).getTime() < t);
  }
  const key = (row: TraceSummary) => (order.sort === 'status' ? (row.latest_turn_status?.kind ?? '') : row[order.sort]);
  return out.sort((a, b) => {
    const left = key(a);
    const right = key(b);
    const cmp = left < right ? -1 : left > right ? 1 : 0;
    if (cmp !== 0) return order.ascending ? cmp : -cmp;
    const recent = b.last_active.localeCompare(a.last_active);
    return recent !== 0 ? recent : a.session_id.localeCompare(b.session_id);
  });
}

interface ListPosition {
  filter: string;
  status: 'all' | TurnStatusKind;
  kind: 'all' | SessionKind;
  order: TraceOrder;
  minTurns: number;
  since: string;
  until: string;
  offset: number;
  pageSize: number;
  top: number;
  left: number;
}

// Keep the query in memory while navigating within the trace viewer.
export function TraceHistory() {
  const [positions] = useState(() => new Map<string, ListPosition>());
  return <Outlet context={positions} />;
}

export function TracesPage() {
  const isMock = useMockMode();
  const [searchParams] = useSearchParams();
  const { key } = useLocation();
  const positions = useOutletContext<Map<string, ListPosition>>();
  const [saved] = useState(() => positions.get(key));
  const table = useRef<HTMLDivElement>(null);
  const restore = useRef(saved);
  const [previewId, setPreviewId] = useState<string | null>(null);
  const pageEdge = useRef<'first' | 'last' | null>(null);
  const currentRow = useRef<HTMLButtonElement>(null);
  const [loadedOffset, setLoadedOffset] = useState(saved?.offset ?? 0);
  const client = useAdminClient();
  const { logout } = useAuth();

  const { order, menu, headers, cells, minWidth } = useTraceColumns(saved?.order);
  const [minTurns, setMinTurns] = useState(saved?.minTurns ?? 1);
  const [filter, setFilter] = useState(saved?.filter ?? '');
  const [debouncedFilter, setDebouncedFilter] = useState(saved?.filter ?? '');
  const [status, setStatus] = useState<'all' | TurnStatusKind>(saved?.status ?? 'all');
  const [kind, setKind] = useState<'all' | SessionKind>(saved?.kind ?? 'all');
  const [since, setSince] = useState<string>(saved?.since ?? '');
  const [until, setUntil] = useState<string>(saved?.until ?? '');

  const [offset, setOffset] = useState(saved?.offset ?? 0);
  const [pageSize, setPageSize] = useState(saved?.pageSize ?? DEFAULT_PAGE_SIZE);
  const [items, setItems] = useState<TraceSummary[]>([]);
  const [total, setTotal] = useState(0);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [refreshKey, setRefreshKey] = useState(0);

  // Debounce the session-id filter.
  useEffect(() => {
    const handle = window.setTimeout(() => setDebouncedFilter(filter), 250);
    return () => window.clearTimeout(handle);
  }, [filter]);

  const criteria = useMemo(() => ({ filter: debouncedFilter, status, kind, pageSize, since, until, order, minTurns }),
    [debouncedFilter, status, kind, pageSize, since, until, order, minTurns]);
  const [previousCriteria, setPreviousCriteria] = useState(criteria);
  if (previousCriteria !== criteria) {
    setPreviousCriteria(criteria);
    setItems([]);
    setTotal(0);
    setLoading(true);
    setOffset(0);
  }

  useLayoutEffect(() => {
    const node = table.current;
    if (!node || loading || error != null) return;
    if (restore.current) {
      node.scrollTop = restore.current.top;
      node.scrollLeft = restore.current.left;
      restore.current = undefined;
    }
    return () => {
      positions.set(key, { ...criteria, offset: loadedOffset, top: node.scrollTop, left: node.scrollLeft });
      if (positions.size > MAX_SAVED_LISTS) positions.delete(positions.keys().next().value!);
    };
  }, [criteria, loadedOffset, key, loading, error, positions]);

  useEffect(() => {
    let canceled = false;
    function fail(message: string) {
      if (!pageEdge.current) {
        setItems([]);
        setTotal(0);
        setPreviewId(null);
      }
      setError(message);
    }
    function acceptPage(rows: TraceSummary[], count: number) {
      setLoadedOffset(offset);
      setItems(rows);
      setTotal(count);
      if (pageEdge.current != null) {
        const row = pageEdge.current === 'first' ? rows[0] : rows.at(-1);
        setPreviewId(row?.session_id ?? null);
        pageEdge.current = null;
      } else {
        setPreviewId((id) => (rows.some((row) => row.session_id === id) ? id : null));
      }
    }
    async function fetchData() {
      if (isMock) {
        const filtered = applyMockFilters(
          MOCK_TRACE_SUMMARIES,
          status,
          kind,
          debouncedFilter.trim(),
          order,
          minTurns,
          since || undefined,
          until || undefined,
        );
        acceptPage(filtered.slice(offset, offset + pageSize), filtered.length);
        setLoading(false);
        setError(null);
        return;
      }

      setLoading(true);
      setError(null);
      const query: TraceQuery = {
        ...order,
        limit: pageSize,
        offset,
      };
      if (minTurns > 1) query.min_turns = minTurns;
      if (status !== 'all') query.status = status;
      if (kind !== 'all') query.kind = kind;
      if (debouncedFilter.trim()) query.q = debouncedFilter.trim();
      if (since) query.since = new Date(since).toISOString();
      if (until) query.until = new Date(until).toISOString();

      try {
        const {
          data,
          error: apiError,
          response,
        } = await client.GET('/v1/traces', {
          params: { query },
        });
        if (canceled) return;
        if (response.status === 401) {
          logout();
          return;
        }
        if (apiError || !response.ok) {
          fail(apiError?.error ?? `HTTP Error ${response.status}`);
          return;
        }
        acceptPage(data.items, data.total);
      } catch (e) {
        if (canceled) return;
        fail(e instanceof Error ? `Network error: ${e.message}` : 'Network error contacting gateway');
      } finally {
        if (!canceled) setLoading(false);
      }
    }
    void fetchData();
    return () => {
      canceled = true;
    };
  }, [
    client,
    debouncedFilter,
    order,
    minTurns,
    status,
    kind,
    since,
    until,
    logout,
    offset,
    pageSize,
    refreshKey,
    isMock,
  ]);

  // Smart polling: tick every ACTIVE_POLL_MS only when at least one
  // visible row is in a non-terminal state, and only while the tab is
  // visible.
  const hasActive = useMemo(
    () => items.some((it) => it.latest_turn_status != null && ACTIVE_KINDS.includes(it.latest_turn_status.kind)),
    [items],
  );

  useEffect(() => {
    if (isMock || !hasActive || previewId != null) return;
    const tick = () => {
      if (document.visibilityState === 'visible') {
        setRefreshKey((k) => k + 1);
      }
    };
    const timer = window.setInterval(tick, ACTIVE_POLL_MS);
    return () => {
      window.clearInterval(timer);
    };
  }, [hasActive, isMock, previewId]);

  const previewIndex = items.findIndex((row) => row.session_id === previewId);
  const preview = previewIndex < 0 ? undefined : items[previewIndex];

  function movePreview(direction: -1 | 1) {
    if (loading || previewIndex < 0) return;
    const index = previewIndex + direction;
    const adjacent = index < 0 ? undefined : items.at(index);
    if (adjacent) {
      pageEdge.current = null;
      setOffset(loadedOffset);
      setPreviewId(adjacent.session_id);
    } else if (direction === 1 ? loadedOffset + items.length < total : loadedOffset > 0) {
      pageEdge.current = direction === 1 ? 'first' : 'last';
      const next = loadedOffset + direction * pageSize;
      if (next === offset) setRefreshKey((key) => key + 1);
      else setOffset(next);
    }
  }

  function closePreview() {
    if (pageEdge.current != null) {
      setOffset(loadedOffset);
      pageEdge.current = null;
    }
    setPreviewId(null);
    const button = currentRow.current;
    requestAnimationFrame(() => button?.focus());
  }

  const buildDetailHref = (id: string) => {
    const next = new URLSearchParams(searchParams);
    return `/traces/${encodeURIComponent(id)}${next.toString() ? `?${next}` : ''}`;
  };

  return (
    <div className="h-full flex flex-col overflow-hidden bg-surface">
      <div className="flex items-center justify-between h-14 px-5 border-b border-line">
        <h2 className="flex items-center gap-2 text-base font-medium">
          <RiNodeTree className="text-ok" /> Traces
        </h2>
        <div className="flex gap-3">
          {menu}
          {import.meta.env.DEV && <MockToggle onChange={() => setOffset(0)} />}
          <Button onClick={() => setRefreshKey((k) => k + 1)} disabled={loading || isMock} className="h-9">
            <RiRefreshLine className="text-lg shrink-0" /> Refresh
          </Button>
        </div>
      </div>

      <div className="flex flex-wrap items-center gap-2 px-4 py-3">
        <SearchBox
          aria-label="Search by session ID or saved title"
          placeholder="Search ID or saved title…"
          value={filter}
          onChange={(e) => setFilter(e.target.value)}
          className="h-9"
        />
        <SelectBox
          aria-label="Status"
          value={status}
          onChange={(e) => setStatus(e.target.value as 'all' | TurnStatusKind)}
          className="h-9"
        >
          {STATUS_OPTIONS.map((opt) => (
            <option key={opt.value} value={opt.value}>
              {opt.label}
            </option>
          ))}
        </SelectBox>
        <SelectBox
          aria-label="Session kind"
          value={kind}
          onChange={(e) => setKind(e.target.value as 'all' | SessionKind)}
          className="h-9"
        >
          {KIND_OPTIONS.map((opt) => (
            <option key={opt.value} value={opt.value}>
              {opt.label}
            </option>
          ))}
        </SelectBox>
        <SelectBox
          aria-label="Minimum turns"
          className="h-9"
          value={minTurns}
          onChange={(e) => setMinTurns(Number(e.target.value))}
        >
          <option value={1}>Any length</option>
          {[2, 5, 10, 25, 50, 100].map((n) => (
            <option key={n} value={n}>
              {n}+ turns
            </option>
          ))}
        </SelectBox>
        <div className="flex flex-wrap items-center gap-2">
          <label className="flex items-center gap-2 text-[13px] font-medium text-ink-soft">
            From
            <input
              type="datetime-local"
              value={since}
              onChange={(e) => setSince(e.target.value)}
              className="border border-line rounded-xl px-2 h-9 text-[13px] bg-surface"
            />
          </label>
          <label className="flex items-center gap-2 text-[13px] font-medium text-ink-soft">
            To
            <input
              type="datetime-local"
              value={until}
              onChange={(e) => setUntil(e.target.value)}
              className="border border-line rounded-xl px-2 h-9 text-[13px] bg-surface"
            />
          </label>
          {(since || until) && (
            <Button
              onClick={() => {
                setSince('');
                setUntil('');
              }}
              className="h-9"
            >
              Clear range
            </Button>
          )}
        </div>
      </div>

      {error != null && !preview ? (
        <AdminLoadError title="Could not load traces" message={error} onRetry={() => setRefreshKey((k) => k + 1)} />
      ) : (
        <div className="table-panel rounded-none border-x-0 border-b-0">
          <div ref={table} className="flex-1 overflow-auto overscroll-none">
            <table className="data-table [&_td]:py-2 table-fixed" style={{ minWidth }}>
              <thead>
                <tr>
                  <th>Name</th>
                  {headers}
                </tr>
              </thead>
              <tbody>
                {items.length === 0 && !loading && (
                  <tr>
                    <td colSpan={headers.length + 1} className="px-6 py-10 text-center text-ink-soft text-sm">
                      No sessions found.
                    </td>
                  </tr>
                )}
                {items.map((row) => (
                  <tr
                    key={row.session_id}
                    className="cursor-pointer group aria-current:bg-selected"
                    aria-current={previewId === row.session_id}
                    onClick={() => {
                      if (window.getSelection()?.type === 'Range') return;
                      setPreviewId(row.session_id);
                    }}
                  >
                    <td>
                      <div className="flex items-center gap-2">
                        <button
                          type="button"
                          ref={previewId === row.session_id ? currentRow : undefined}
                          aria-haspopup="dialog"
                          aria-label={`Preview ${row.title ?? row.session_id}`}
                          title="Preview trace"
                          className="shrink-0 rounded p-1 text-ink-soft hover:bg-selected hover:text-accent"
                          onClick={(event) => {
                            event.stopPropagation();
                            setPreviewId(row.session_id);
                          }}
                        >
                          <RiLayoutRightLine />
                        </button>
                        <Link
                          to={buildDetailHref(row.session_id)}
                          onClick={(event) => event.stopPropagation()}
                          className="block truncate font-medium group-hover:text-accent"
                          title={row.title ?? row.session_id}
                        >
                          {(row.title ?? '').trim() || 'Untitled session'}
                        </Link>
                      </div>
                    </td>
                    {cells(row)}
                  </tr>
                ))}
              </tbody>
            </table>
          </div>

          <TablePagination
            label="sessions"
            live={hasActive && !isMock}
            loading={loading}
            offset={offset}
            count={items.length}
            total={total}
            pageSize={pageSize}
            pageSizes={PAGE_SIZE_OPTIONS}
            onPageSize={setPageSize}
            onOffset={setOffset}
          />
        </div>
      )}
      {preview && (
        <TraceDrawer
          sessionId={preview.session_id}
          title={preview.title ?? preview.session_id}
          position={loadedOffset + previewIndex + 1}
          total={total}
          loading={loading}
          error={error}
          onMove={movePreview}
          onClose={closePreview}
          href={buildDetailHref(preview.session_id)}
        />
      )}
    </div>
  );
}
