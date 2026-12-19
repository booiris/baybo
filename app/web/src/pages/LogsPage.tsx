import { useCallback, useEffect, useRef, useState } from 'react';
import {
  RiLoader4Line,
  RiBroadcastLine,
  RiDownloadLine,
  RiEyeLine,
  RiRefreshLine,
} from 'react-icons/ri';
import { MockToggle, TablePagination, Timestamp } from '../components/AdminTable';
import { ModalDialog } from '../components/ModalDialog';
import { AdminLoadError } from '../components/AdminLoadError';
import { Button } from '../components/Button';
import { IconButton } from '../components/IconButton';
import { SearchBox } from '../components/SearchBox';
import { SelectBox } from '../components/SelectBox';
import { queryResult, useAdminQuery, type QueryResult } from '../api/useAdminQuery';
import { useAdminClient, useAuth } from '../api/auth';
import type { components } from '../api/schema';
import { useMockMode, MOCK_LOGS } from '../api/mock';

type LogEntry = components['schemas']['LogEntry'];
type LogPage = components['schemas']['LogsResponse'];
type ApiLogLevel = components['schemas']['LogLevel'];

// Default page size for logs
const DEFAULT_PAGE_SIZE = 50;
const PAGE_SIZE_OPTIONS = [20, 50, 100, 200, 500];

const LEVEL_META: Record<ApiLogLevel, string> = {
  error: 'bg-err/10 text-err',
  warn: 'bg-warn/10 text-warn',
  info: 'bg-info/10 text-info',
  debug: 'bg-hover text-ink-soft',
  trace: 'bg-hover text-ink-soft',
};

function LevelBadge({ level }: { level: ApiLogLevel }) {
  return <span className={`status-badge ${LEVEL_META[level]}`}>{level}</span>;
}

function triggerDownload(filename: string, mime: string, body: string): void {
  const blob = new Blob([body], { type: mime });
  const url = URL.createObjectURL(blob);
  const anchor = document.createElement('a');
  anchor.href = url;
  anchor.download = filename;
  document.body.appendChild(anchor);
  anchor.click();
  anchor.remove();
  URL.revokeObjectURL(url);
}

function logFilters(level: ApiLogLevel | 'all', filter: string) {
  return {
    ...(level === 'all' ? {} : { level }),
    ...(filter === '' ? {} : { q: filter }),
    since: new Date(Date.now() - 24 * 60 * 60 * 1000).toISOString(),
  };
}

const EMPTY_PAGE: LogPage = { items: [], total: 0 };

export function mergeLogPage(snapshot: LogPage = EMPTY_PAGE, tail: LogPage = EMPTY_PAGE, limit: number): LogPage {
  if (tail.total === 0) return snapshot;
  const ids = new Set(tail.items.map(entry => entry.id));
  const other = snapshot.items.filter(entry => !ids.has(entry.id));
  return {
    items: [...tail.items, ...other].slice(0, limit),
    total: snapshot.total + tail.total - (snapshot.items.length - other.length),
  };
}

export function LogsPage() {
  const isMock = useMockMode();
  const client = useAdminClient();
  const { token, baseUrl } = useAuth();

  const [filter, setFilter] = useState('');
  const [debouncedFilter, setDebouncedFilter] = useState('');
  const [level, setLevel] = useState<'all' | ApiLogLevel>('all');
  const [offset, setOffset] = useState(0);
  const [pageSize, setPageSize] = useState(DEFAULT_PAGE_SIZE);
  const [selected, setSelected] = useState<LogEntry | null>(null);
  const [live, setLive] = useState(true);
  const [liveConnected, setLiveConnected] = useState(false);
  const scrollRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (debouncedFilter === filter.trim()) return;
    const handle = window.setTimeout(() => {
      setDebouncedFilter(filter.trim());
      setOffset(0);
    }, 250);
    return () => window.clearTimeout(handle);
  }, [filter, debouncedFilter]);

  const load = useCallback(async (signal: AbortSignal): Promise<QueryResult<LogPage>> => {
    if (isMock) {
      const text = debouncedFilter.toLowerCase();
      const matches = MOCK_LOGS.filter(entry => (level === 'all' || entry.level === level)
        && (entry.target.toLowerCase().includes(text) || entry.message.toLowerCase().includes(text)));
      return { kind: 'ok', data: { items: matches.slice(offset, offset + pageSize), total: matches.length } };
    }
    return queryResult(await client.GET('/v1/logs', {
      params: { query: { ...logFilters(level, debouncedFilter), limit: pageSize, offset } },
      signal,
    }));
  }, [client, debouncedFilter, level, offset, pageSize, isMock]);
  const { data, error: loadError, loading, refresh, request } = useAdminQuery(load);

  // Streaming can start before the snapshot arrives. Keep a bounded tail
  // for this request so a slow response cannot overwrite newer entries.
  const [tail, setTail] = useState<{ request: typeof request; page: LogPage; warning?: string }>();
  const current = tail?.request === request ? tail : undefined;
  const error = loadError ?? current?.warning ?? null;
  const { items, total } = mergeLogPage(data, current?.page, pageSize);

  // Reset scroll on page change
  useEffect(() => {
    if (scrollRef.current) {
      scrollRef.current.scrollTop = 0;
    }
  }, [offset, pageSize]);

  // Live tail: subscribe to /v1/logs/stream while Live is on and we're
  // on page 1. EventSource can't carry an Authorization header, so the
  // token rides as a query param (the admin middleware accepts
  // `?token=...` as a fallback). Re-opened whenever the filter changes.
  useEffect(() => {
    setLiveConnected(false);
    if (isMock || !live || offset !== 0 || token === null || token === '') return;

    const params = new URLSearchParams({ ...logFilters(level, debouncedFilter), token });
    const base = baseUrl.replace(/\/$/, '');
    const url = `${base}/v1/logs/stream?${params.toString()}`;
    const es = new EventSource(url);

    let closed = false;
    es.addEventListener('open', () => { if (!closed) setLiveConnected(true); });

    es.addEventListener('log', (evt) => {
      if (closed) return;
      try {
        const entry = JSON.parse((evt as MessageEvent<string>).data) as LogEntry;
        setTail((prev) => {
          const active = prev?.request === request ? prev : undefined;
          const page = active?.page ?? EMPTY_PAGE;
          if (page.items.some(e => e.id === entry.id)) return prev;
          return { request, warning: active?.warning, page: {
            items: [entry, ...page.items].slice(0, pageSize),
            total: page.total + 1,
          } };
        });
      } catch {
        // Malformed payload — skip rather than tear the stream down.
      }
    });

    es.addEventListener('lagged', (evt) => {
      if (closed) return;
      const dropped = (evt as MessageEvent<string>).data;
      setTail(prev => ({
        request,
        page: prev?.request === request ? prev.page : EMPTY_PAGE,
        warning: `Live stream lagged behind — ${dropped} events were dropped. Refresh to resync.`,
      }));
    });

    es.addEventListener('error', () => {
      if (closed) return;
      setLiveConnected(false);
      // Browsers auto-reconnect EventSource on transient network
      // failures, so we don't tear it down here — the `open` handler
      // will flip `liveConnected` back on.
    });

    return () => {
      closed = true;
      es.close();
      setLiveConnected(false);
    };
  }, [request, live, offset, token, baseUrl, level, debouncedFilter, isMock, pageSize]);

  // Pagination away from page 1 implicitly drops the user out of live
  // mode — the stream only makes sense at the head of the list.
  useEffect(() => {
    if (offset !== 0 && live) setLive(false);
  }, [offset, live]);

  const handleExport = useCallback(() => {
    const body = JSON.stringify(items, null, 2);
    const stamp = new Date().toISOString().replace(/[:.]/g, '-');
    triggerDownload(`baybo-logs-${stamp}.json`, 'application/json', body);
  }, [items]);

  return (
    <div className="p-5 h-full flex flex-col overflow-hidden">
      <div className="admin-header">
        <h2>System logs</h2>
        <div className="flex gap-3">
          {import.meta.env.DEV && <MockToggle onChange={() => setOffset(0)} />}
          <Button 
            variant="primary" 
            onClick={handleExport} 
            disabled={items.length === 0}
            className="h-9"
          >
            <RiDownloadLine className="text-lg shrink-0" /> Export
          </Button>
        </div>
      </div>

      <div className="flex flex-wrap items-center gap-2 mb-4">
        <SearchBox
          placeholder="Filter by message or source..."
          value={filter}
          onChange={(e) => setFilter(e.target.value)}
          className="h-9"
        />
        <SelectBox
          aria-label="Log level"
          value={level}
          onChange={(e) => { setLevel(e.target.value as 'all' | ApiLogLevel); setOffset(0); }}
          className="h-9"
        >
          <option value="all">All Levels</option>
          <option value="error">Error</option>
          <option value="warn">Warn</option>
          <option value="info">Info</option>
          <option value="debug">Debug</option>
          <option value="trace">Trace</option>
        </SelectBox>

        <Button
          variant={live ? 'primary' : 'default'}
          onClick={() => setLive((v) => !v)}
          aria-pressed={live}
          disabled={offset !== 0 || isMock}
          className="h-9"
          title={
            isMock 
              ? 'Live tail disabled in mock mode'
              : offset !== 0
              ? 'Return to page 1 to enable live tail'
              : 'Stream new log records as they arrive'
          }
        >
          {live && !liveConnected && !isMock ? (
            <RiLoader4Line className="animate-spin text-lg shrink-0" />
          ) : (
            <RiBroadcastLine
              className={`text-lg shrink-0 ${live && liveConnected ? 'animate-pulse' : ''}`}
            />
          )}
          Live
        </Button>
        <Button
          onClick={refresh}
          disabled={loading || isMock}
          className="h-9"
        >
          <RiRefreshLine className="text-lg shrink-0" /> Refresh
        </Button>
      </div>

      {error !== null && items.length > 0 && (
        <div role="alert" className="mb-6 bg-err/5 border border-err/20 text-err rounded-xl px-4 py-3 text-sm break-words">
          {error}
        </div>
      )}

      <div className="table-panel">
        {error !== null && items.length === 0 ? (
          <AdminLoadError title="Couldn't load logs" message={error} onRetry={refresh} />
        ) : (
          <>
            <div ref={scrollRef} className="flex-1 overflow-auto overscroll-none">
              <table className="data-table table-fixed min-w-[720px]">
                <thead>
                  <tr>
                    <th className="w-[132px]">Timestamp</th>
                    <th className="w-[100px]">Level</th>
                    <th className="w-[24%]">Source</th>
                    <th>Message</th>
                    <th className="w-[90px] text-right">Action</th>
                  </tr>
                </thead>
                <tbody>
                  {items.length === 0 && !loading && (
                    <tr>
                      <td
                        colSpan={5}
                        className="px-6 py-10 text-center text-ink-soft text-sm"
                      >
                        No logs match the current filters.
                      </td>
                    </tr>
                  )}
                  {items.map((log) => (
                    <tr key={log.id}>
                      <td>
                        <Timestamp iso={log.timestamp} />
                      </td>
                      <td><LevelBadge level={log.level} /></td>
                      <td>
                        <code className="font-mono text-sm break-all">{log.target}</code>
                      </td>
                      <td>
                        <span className="text-sm break-words">{log.message}</span>
                      </td>
                      <td className="text-right">
                        <IconButton
                          aria-label="View log detail"
                          onClick={() => setSelected(log)}
                        >
                          <RiEyeLine />
                        </IconButton>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>

            <TablePagination
              label="logs"
              live={liveConnected}
              loading={loading}
              offset={offset}
              count={items.length}
              total={total}
              pageSize={pageSize}
              pageSizes={PAGE_SIZE_OPTIONS}
              onPageSize={(size) => { setPageSize(size); setOffset(0); }}
              onOffset={setOffset}
            />
          </>
        )}
      </div>

      {selected && <LogDetailModal entry={selected} onClose={() => setSelected(null)} />}
    </div>
  );
}

function LogDetailModal({ entry, onClose }: { entry: LogEntry; onClose: () => void }) {
  return (
    <ModalDialog label="Log details" onDismiss={onClose}>
      <header className="shrink-0 flex items-center justify-between px-6 py-4 border-b border-line">
        <div className="flex items-center gap-3 min-w-0">
          <LevelBadge level={entry.level} />
          <code className="font-mono text-sm break-all">{entry.target}</code>
        </div>
        <button
          type="button"
          onClick={onClose}
          className="text-[13px] font-medium text-ink-soft hover:text-ink cursor-pointer"
        >
          Close
        </button>
      </header>
      <div className="px-6 py-4 space-y-4 overflow-y-auto min-h-0">
        <Timestamp iso={entry.timestamp} inline />
        <pre className="whitespace-pre-wrap break-words font-mono text-sm bg-canvas border border-line rounded-md px-4 py-3">
          {entry.message}
        </pre>
        {entry.fields.length > 0 && (
          <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-2 text-[13px]">
            {entry.fields.map((f, i) => (
              <div key={`${f.name}-${i}`} className="contents">
                <dt className="font-medium text-ink-soft">{f.name}</dt>
                <dd className="break-words">{f.value}</dd>
              </div>
            ))}
          </dl>
        )}
      </div>
    </ModalDialog>
  );
}
