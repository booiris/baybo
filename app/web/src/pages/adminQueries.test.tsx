import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import type { ReactNode } from 'react';
import { MemoryRouter } from 'react-router-dom';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { AdminAuthProvider } from '../api/auth';
import type { components } from '../api/schema';
import { installMemoryLocalStorage } from '../test/memoryStorage';
import { AnalyticsPage } from './AnalyticsPage';
import { CronPage } from './CronPage';
import { LogsPage } from './LogsPage';

const timestamp = '2026-07-14T12:00:00.000Z';
const job: components['schemas']['CronJob'] = {
  id: 'digest',
  user_id: 'owner',
  channel: 'tui',
  title: 'Active job',
  prompt: 'Hello',
  timezone: 'UTC',
  status: 'enabled',
  schedule: { kind: 'cron', expr: '0 9 * * *' },
  created_at: timestamp,
  updated_at: timestamp,
  deleted_at: null,
};
const analytics: components['schemas']['AnalyticsResponse'] = {
  since: timestamp,
  until: '2026-07-15T12:00:00.000Z',
  by_model: [],
  by_reason: [],
  by_reasoning_effort: [],
  daily: [],
  total_cache_creation_input_tokens: 0,
  total_cached_input_tokens: 0,
  total_record_count: 1,
  total_input_tokens: 987,
  total_output_tokens: 0,
  total_cost_micro_usd: 0,
};
const log: components['schemas']['LogEntry'] = {
  id: 1,
  message: 'Old message',
  level: 'info',
  target: 'tests',
  fields: [],
  timestamp,
};

function mount(page: ReactNode, fetch: (request: Request) => Promise<Response>) {
  vi.stubGlobal('fetch', fetch);
  render(
    <MemoryRouter>
      <AdminAuthProvider>{page}</AdminAuthProvider>
    </MemoryRouter>,
  );
}

beforeEach(() => {
  installMemoryLocalStorage();
  window.localStorage.setItem('baybo.admin.token', 'mock');
  window.localStorage.setItem('baybo.admin.base_url', 'http://localhost');
});
afterEach(() => {
  // React may flush pending chart effects while unmounting.
  cleanup();
  vi.unstubAllGlobals();
});

it('never gives a live job a restore action, including while the recycle bin request is pending or fails', async () => {
  let resolve!: (response: Response) => void;
  const delayed = new Promise<Response>((done) => {
    resolve = done;
  });
  mount(<CronPage />, async (req) =>
    new URL(req.url).searchParams.get('deleted') === 'true' ? delayed : Response.json({ items: [job] }),
  );
  expect(await screen.findByText(job.title)).toBeVisible();
  fireEvent.change(screen.getByLabelText('Job list view'), { target: { value: 'deleted' } });
  expect(screen.queryByText(job.title)).toBeNull();
  expect(screen.queryByLabelText('Restore cron job')).toBeNull();
  resolve(Response.json({ error: 'Unavailable' }, { status: 503 }));
  expect(await screen.findByRole('alert')).toHaveTextContent('Unavailable');
  expect(screen.queryByText(/Recycle bin is empty/)).toBeNull();
  expect(screen.queryByLabelText('Restore cron job')).toBeNull();
});

it('drops the previous range on failure, and retries the selected dates', async () => {
  vi.stubGlobal('ResizeObserver', class { observe() {} disconnect() {} });
  const fetch = vi
    .fn()
    .mockResolvedValueOnce(Response.json(analytics))
    .mockRejectedValueOnce(new Error('offline'))
    .mockResolvedValueOnce(Response.json({ ...analytics, total_input_tokens: 42 }));
  mount(<AnalyticsPage />, fetch);
  expect(await screen.findByText('987')).toBeVisible();
  fireEvent.change(screen.getByLabelText('Date range'), { target: { value: '7' } });
  expect(await screen.findByRole('alert')).toHaveTextContent('offline');
  expect(screen.queryByText('987')).toBeNull();
  fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
  expect(await screen.findByText('42')).toBeVisible();
  const params = new URL((fetch.mock.calls[2][0] as Request).url).searchParams;
  expect(Date.parse(params.get('until') ?? '') - Date.parse(params.get('since') ?? '')).toBe(7 * 86400000);
});

it('ignores late responses even if a transport ignores abort', async () => {
  let resolve!: (response: Response) => void;
  const delayed = new Promise<Response>((done) => {
    resolve = done;
  });
  const fetch = vi
    .fn()
    .mockReturnValueOnce(delayed)
    .mockResolvedValueOnce(Response.json({ items: [] }));
  mount(<CronPage />, fetch);
  fireEvent.change(screen.getByLabelText('Job list view'), { target: { value: 'deleted' } });
  expect(await screen.findByText('Recycle bin is empty.')).toBeVisible();
  expect((fetch.mock.calls[0][0] as Request).signal.aborted).toBe(true);
  await act(async () => {
    resolve(Response.json({ items: [job] }));
    await delayed;
  });
  expect(screen.queryByLabelText('Restore cron job')).toBeNull();
});

it('merges early live records once and ignores events from the previous log filter', async () => {
  const sources: EventTarget[] = [];
  vi.stubGlobal(
    'EventSource',
    class extends EventTarget {
      constructor() {
        super();
        sources.push(this);
      }
      close() {}
    },
  );
  let resolve!: (response: Response) => void;
  const delayed = new Promise<Response>((done) => {
    resolve = done;
  });
  mount(<LogsPage />, async (req) =>
    new URL(req.url).searchParams.has('level') ? Response.json({ error: 'offline' }, { status: 503 }) : delayed,
  );
  const emit = (id: number, message: string) =>
    sources[0].dispatchEvent(new MessageEvent('log', { data: JSON.stringify({ ...log, id, message }) }));
  act(() => {
    emit(1, log.message);
    emit(2, 'New record');
    emit(2, 'New record');
  });
  resolve(Response.json({ items: [log], total: 1 }));
  expect(await screen.findByText('1–2 of 2 logs')).toBeVisible();
  expect(screen.getAllByText('New record')).toHaveLength(1);
  fireEvent.change(screen.getByLabelText('Log level'), { target: { value: 'error' } });
  expect(await screen.findByRole('alert')).toHaveTextContent('offline');
  act(() => {
    emit(3, 'Late event');
  });
  expect(screen.queryByText(/New record|Old message|Late event/)).toBeNull();
  expect(screen.getByRole('button', { name: 'Export' })).toBeDisabled();
});
