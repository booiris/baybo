import { useCallback, useEffect, useState, type ChangeEvent } from 'react';
import {
  RiAlarmLine,
  RiRefreshLine,
  RiEyeLine,
  RiTimeLine,
  RiLoader4Line,
  RiDeleteBinLine,
  RiPauseLine,
  RiPlayLine,
  RiArrowGoBackLine,
  RiPencilLine,
  RiSaveLine,
} from 'react-icons/ri';
import { MockToggle, TablePagination } from '../components/AdminTable';
import { ModalDialog } from '../components/ModalDialog';
import { AdminLoadError } from '../components/AdminLoadError';
import { Button } from '../components/Button';
import { IconButton } from '../components/IconButton';
import { SelectBox } from '../components/SelectBox';
import { SearchBox } from '../components/SearchBox';
import { useAdminClient, useAuth } from '../api/auth';
import { useAdminQuery, networkMessage, responseErrorMessage, queryResult, type QueryResult } from '../api/useAdminQuery';
import type { AdminClient } from '../api/client';
import type { components } from '../api/schema';
import { useMockMode, MOCK_CRONS } from '../api/mock';

type CronPreflight = components['schemas']['CronPreflight'];
const DEFAULT_CHECK_TIMEOUT = 15;
const MAX_CHECK_TIMEOUT = 60;
type CronJob = components['schemas']['CronJob'];
type CronStatus = components['schemas']['CronStatus'];
type CronSchedule = components['schemas']['CronSchedule'];
type UpdateCronRequest = components['schemas']['UpdateCronRequest'];

// Default page size for cron jobs
const DEFAULT_PAGE_SIZE = 20;
const PAGE_SIZE_OPTIONS = [10, 20, 50, 100];

const MOCK_BLOCKED = 'Cron mutations are disabled in mock mode.';

const fieldLabel = 'block text-xs font-medium text-ink-soft mb-1';

const modalNotice =
  'flex items-start gap-2 bg-canvas border border-line rounded-md px-3 py-2 text-[13px] leading-snug';

const STATUS_BADGE_STYLE: Record<CronStatus, string> = {
  enabled: 'bg-ok/10 text-ok',
  disabled: 'bg-hover text-ink-soft',
  executed: 'bg-brand text-ink',
};

/** Which list the page is showing: the live jobs, or the recycle bin. */
export type CronView = 'live' | 'deleted';

/** The bodyless `POST /v1/cron/{id}/<action>` routes. */
export type CronAction = 'pause' | 'resume' | 'restore';

export type CronListOutcome =
  | { kind: 'ok'; items: CronJob[] }
  | { kind: 'unauthorized' }
  | { kind: 'failed'; message: string };

export type CronMutationOutcome =
  | { kind: 'ok' }
  | { kind: 'unauthorized' }
  | { kind: 'failed'; message: string };

/** An edit answers with the job it produced, so nothing has to be guessed here. */
export type CronUpdateOutcome =
  | { kind: 'ok'; job: CronJob }
  | { kind: 'unauthorized' }
  | { kind: 'failed'; message: string };

/** The dialog painted over the page, if any. */
export type CronModal = 'detail' | 'edit' | 'trash' | null;

/**
 * Which slot paints a mutation failure. A modal's overlay covers the page-level
 * banner, so a failure raised while a modal is open has to render *inside* that
 * modal — painted on the page it would sit under the scrim, unreadable.
 */
export function mutationErrorSlot(
  message: string | null,
  openModal: CronModal,
): 'none' | 'page' | Exclude<CronModal, null> {
  if (message === null || message.length === 0) return 'none';
  return openModal ?? 'page';
}

/**
 * A paused job resumes, a running one pauses; an executed one-shot has nothing
 * left to schedule, so it offers neither.
 */
export function toggleActionFor(status: CronStatus): 'pause' | 'resume' | null {
  if (status === 'enabled') return 'pause';
  if (status === 'disabled') return 'resume';
  return null;
}

export async function fetchCronJobs(client: AdminClient, view: CronView, signal?: AbortSignal): Promise<CronListOutcome> {
  try {
    const result = queryResult(await client.GET('/v1/cron', {
      params: { query: { deleted: view === 'deleted' } },
      signal,
    }));
    if (result.kind !== 'ok') return result;
    return { kind: 'ok', items: result.data.items };
  } catch (e) {
    return { kind: 'failed', message: networkMessage(e) };
  }
}

async function runMutation(
  call: () => Promise<{ error?: components['schemas']['ErrorBody']; response: Response }>,
): Promise<CronMutationOutcome> {
  try {
    const { error, response } = await call();
    if (response.status === 401) return { kind: 'unauthorized' };
    if (error !== undefined || !response.ok) {
      return { kind: 'failed', message: responseErrorMessage(error, response.status) };
    }
    return { kind: 'ok' };
  } catch (e) {
    return { kind: 'failed', message: networkMessage(e) };
  }
}

/** Soft delete: the row moves to the recycle bin, it does not disappear. */
export function deleteCronJob(client: AdminClient, id: string): Promise<CronMutationOutcome> {
  return runMutation(() => client.DELETE('/v1/cron/{id}', { params: { path: { id } } }));
}

export function actOnCronJob(
  client: AdminClient,
  id: string,
  action: CronAction,
): Promise<CronMutationOutcome> {
  switch (action) {
    case 'pause':
      return runMutation(() => client.POST('/v1/cron/{id}/pause', { params: { path: { id } } }));
    case 'resume':
      // 400 when a one-shot's moment has already passed — the caller surfaces it.
      return runMutation(() => client.POST('/v1/cron/{id}/resume', { params: { path: { id } } }));
    case 'restore':
      return runMutation(() => client.POST('/v1/cron/{id}/restore', { params: { path: { id } } }));
  }
}

/**
 * Edit a job in place, keeping its id and its history. The body is a patch: a
 * field it leaves out is left untouched. The gateway answers with the edited
 * job — `next_trigger_at` included, recomputed from now when the schedule or
 * the timezone moved. It refuses a patch that sets nothing and an `at` that has
 * already passed (400), and a job in the recycle bin (404); the caller surfaces
 * all three.
 */
export async function updateCronJob(
  client: AdminClient,
  id: string,
  patch: UpdateCronRequest,
): Promise<CronUpdateOutcome> {
  try {
    const { data, error, response } = await client.PATCH('/v1/cron/{id}', {
      params: { path: { id } },
      body: patch,
    });
    if (response.status === 401) return { kind: 'unauthorized' };
    if (error !== undefined || !response.ok) {
      return { kind: 'failed', message: responseErrorMessage(error, response.status) };
    }
    return { kind: 'ok', job: data };
  } catch (e) {
    return { kind: 'failed', message: networkMessage(e) };
  }
}

/** The edit modal's boxes. The patch is the diff between this and the job. */
export interface CronEditForm {
  command: string;
  secretEnv: string;
  workdir: string;
  timeout: string;
  title: string;
  prompt: string;
  timezone: string;
  scheduleKind: CronSchedule['kind'];
  /** 5-field cron expression; carries the schedule when the kind is `cron`. */
  expr: string;
  /** A `datetime-local` value in the viewer's own zone; used when the kind is `at`. */
  at: string;
}

function pad(n: number): string {
  return String(n).padStart(2, '0');
}

/** An instant → the value a `datetime-local` box shows, in the viewer's own zone. */
export function isoToLocalInput(iso: string): string {
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return '';
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

/** That box's value → the instant the gateway stores. Null when it is not a time. */
function isoFromLocalInput(value: string): string | null {
  const ms = Date.parse(value);
  return Number.isNaN(ms) ? null : new Date(ms).toISOString();
}

export function jobToEditForm(job: CronJob): CronEditForm {
  return {
    command: job.preflight?.command ?? '',
    secretEnv: job.preflight?.secret_env?.join(', ') ?? '',
    workdir: job.preflight?.workdir ?? '',
    timeout: String(job.preflight?.timeout_seconds ?? DEFAULT_CHECK_TIMEOUT),
    title: job.title,
    prompt: job.prompt,
    timezone: job.timezone,
    scheduleKind: job.schedule.kind,
    expr: job.schedule.kind === 'cron' ? job.schedule.expr : '',
    at: job.schedule.kind === 'at' ? isoToLocalInput(job.schedule.time) : '',
  };
}

/** A box left blank that the gateway would only refuse. Save stays disabled. */
export function cronEditIncomplete(form: CronEditForm): boolean {
  if (!form.timezone.trim() || !form.prompt.trim()) return true;
  if (form.scheduleKind === 'cron' && form.command.trim() && !validTimeout(form.timeout)) return true;
  return form.scheduleKind === 'cron'
    ? !form.expr.trim()
    : isoFromLocalInput(form.at) === null;
}

function validTimeout(timeout: string): boolean {
  const n = Number(timeout);
  return Number.isInteger(n) && n > 0 && n <= MAX_CHECK_TIMEOUT;
}

function preflightFromForm(form: CronEditForm): CronPreflight {
  const names = form.secretEnv.split(/[,\s]+/).filter(Boolean);
  return {
    command: form.command,
    secret_env: names.length > 0 ? names : undefined,
    workdir: form.workdir || undefined,
    timeout_seconds: Number(form.timeout),
  };
}

function editedSchedule(initial: CronEditForm, form: CronEditForm): CronSchedule | null {
  if (form.scheduleKind === 'cron') {
    const expr = form.expr.trim();
    if (!expr || (initial.scheduleKind === 'cron' && expr === initial.expr.trim())) return null;
    return { kind: 'cron', expr };
  }
  const time = isoFromLocalInput(form.at);
  // Compared as instants, not as text: the box holds only minutes, so a job whose
  // `at` carries seconds must still read as untouched when nobody touched it.
  if (time === null || (initial.scheduleKind === 'at' && time === isoFromLocalInput(initial.at))) {
    return null;
  }
  return { kind: 'at', time };
}

/**
 * The PATCH body — only the boxes the user actually moved. Leaving an untouched
 * field out is what keeps the edit from re-arming a schedule nobody changed:
 * re-sending the same expression would still recompute the next fire from now.
 */
export function cronEditPatch(job: CronJob, form: CronEditForm): UpdateCronRequest {
  const initial = jobToEditForm(job);
  const patch: UpdateCronRequest = {};
  if (form.title !== initial.title) patch.title = form.title;
  if (form.prompt !== initial.prompt) patch.prompt = form.prompt;
  if (form.timezone.trim() !== initial.timezone) patch.timezone = form.timezone.trim();
  const schedule = editedSchedule(initial, form);
  if (schedule) patch.schedule = schedule;
  if (form.scheduleKind === 'at' || !form.command.trim()) {
    if (job.preflight) patch.preflight = null;
  } else if (form.command !== initial.command || form.workdir !== initial.workdir
    || form.timeout !== initial.timeout || form.secretEnv !== initial.secretEnv) {
    patch.preflight = preflightFromForm(form);
  }
  return patch;
}

function formatTimestamp(iso: string | null | undefined): string {
  if (iso === null || iso === undefined || iso.length === 0) return '-';
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  return d.toLocaleString('sv-SE', {
    dateStyle: 'short',
    timeStyle: 'short',
  });
}

export function CronPage() {
  const isMock = useMockMode();
  const client = useAdminClient();
  const { logout } = useAuth();

  const [view, setView] = useState<CronView>('live');
  const [filter, setFilter] = useState('');
  const [debouncedFilter, setDebouncedFilter] = useState('');
  const [statusFilter, setStatusFilter] = useState<'all' | CronStatus>('all');
  const [channelFilter, setChannelFilter] = useState<'all' | string>('all');
  const [scheduleKindFilter, setScheduleKindFilter] = useState<'all' | 'cron' | 'at'>('all');

  const [offset, setOffset] = useState(0);
  const [pageSize, setPageSize] = useState(DEFAULT_PAGE_SIZE);
  const [selected, setSelected] = useState<CronJob | null>(null);
  const [editing, setEditing] = useState<CronJob | null>(null);
  const [pendingDeleteId, setPendingDeleteId] = useState<string | null>(null);
  const [mutating, setMutating] = useState(false);
  const [mutationError, setMutationError] = useState<string | null>(null);

  const deletedView = view === 'deleted';

  // Topmost first — that is the dialog a failure has to render inside.
  const openModal: CronModal = pendingDeleteId !== null
    ? 'trash'
    : editing !== null
      ? 'edit'
      : selected !== null
        ? 'detail'
        : null;
  const errorSlot = mutationErrorSlot(mutationError, openModal);

  // Debounce the filter input
  useEffect(() => {
    const handle = window.setTimeout(() => setDebouncedFilter(filter), 250);
    return () => window.clearTimeout(handle);
  }, [filter]);

  // Reset offset on filter change
  useEffect(() => {
    setOffset(0);
  }, [debouncedFilter, statusFilter, channelFilter, scheduleKindFilter, pageSize, view]);

  const load = useCallback(async (signal: AbortSignal): Promise<QueryResult<CronJob[]>> => {
    if (isMock) {
      return { kind: 'ok', data: MOCK_CRONS.filter((job) => Boolean(job.deleted_at) === (view === 'deleted')) };
    }
    const result = await fetchCronJobs(client, view, signal);
    return result.kind === 'ok' ? { kind: 'ok', data: result.items } : result;
  }, [client, view, isMock]);
  const { data: allItems = [], loading, error, refresh } = useAdminQuery(load);

  // Client-side filtering
  const filteredItems = allItems.filter(item => {
    if (statusFilter !== 'all' && item.status !== statusFilter) return false;
    if (channelFilter !== 'all' && item.channel !== channelFilter) return false;
    if (scheduleKindFilter !== 'all' && item.schedule.kind !== scheduleKindFilter) return false;

    if (debouncedFilter.trim()) {
      const q = debouncedFilter.toLowerCase().trim();
      const matchId = item.id.toLowerCase().includes(q);
      const matchTitle = item.title.toLowerCase().includes(q);
      const matchPrompt = item.prompt.toLowerCase().includes(q);
      if (!matchId && !matchTitle && !matchPrompt) return false;
    }

    return true;
  });

  // Unique channels for filter dropdown
  const availableChannels = Array.from(new Set(allItems.map(i => i.channel))).sort();

  // Client-side pagination
  const total = filteredItems.length;
  const pageOffset = Math.min(offset, Math.max(0, Math.ceil(total / pageSize) - 1) * pageSize);
  const items = filteredItems.slice(pageOffset, pageOffset + pageSize);
  const mutate = async (id: string, run: () => Promise<CronMutationOutcome>): Promise<void> => {
    if (isMock) {
      setMutationError(MOCK_BLOCKED);
      return;
    }
    setMutating(true);
    setMutationError(null);
    const outcome = await run();
    setMutating(false);
    if (outcome.kind === 'unauthorized') {
      logout();
      return;
    }
    if (outcome.kind === 'failed') {
      setMutationError(outcome.message);
      return;
    }
    setPendingDeleteId(null);
    // The row's status / list membership just changed server-side: drop the
    // detail modal's stale copy and refetch rather than patching in place.
    setSelected((cur) => (cur?.id === id ? null : cur));
    refresh();
  };

  const handleDelete = (id: string): Promise<void> => mutate(id, () => deleteCronJob(client, id));

  const handleAction = (id: string, action: CronAction): Promise<void> =>
    mutate(id, () => actOnCronJob(client, id, action));

  const handleEditSave = async (id: string, patch: UpdateCronRequest): Promise<void> => {
    if (isMock) {
      setMutationError(MOCK_BLOCKED);
      return;
    }
    setMutating(true);
    setMutationError(null);
    const outcome = await updateCronJob(client, id, patch);
    setMutating(false);
    if (outcome.kind === 'unauthorized') {
      logout();
      return;
    }
    if (outcome.kind === 'failed') {
      // Stays in the edit modal: the boxes keep what the user typed, and the
      // refusal renders next to them instead of under the modal's overlay.
      setMutationError(outcome.message);
      return;
    }
    setEditing(null);
    // The edit answered with the job it produced, so the detail view behind this
    // modal takes it as-is; the list still refetches for the row.
    setSelected((cur) => (cur?.id === outcome.job.id ? outcome.job : cur));
    refresh();
  };

  const openEditor = (job: CronJob) => {
    setMutationError(null);
    setEditing(job);
  };

  const statusBadge = (status: CronStatus) => (
    <span
      className={`status-badge ${STATUS_BADGE_STYLE[status]}`}
    >
      <span>{status}</span>
    </span>
  );

  const scheduleDisplay = (
    schedule: components['schemas']['CronSchedule'],
    timezone: string,
  ) => {
    if (schedule.kind === 'cron') {
      return (
        <div>
          <code className="text-xs">{schedule.expr}</code>
          <div className="text-xs text-ink-soft">{timezone}</div>
        </div>
      );
    }
    return formatTimestamp(schedule.time);
  };

  return (
    <div className="p-5 h-full flex flex-col overflow-hidden">
      <div className="admin-header">
        <h2>Cron jobs</h2>
        <div className="flex gap-3">
          {import.meta.env.DEV && <MockToggle />}
          <Button
            onClick={refresh}
            disabled={loading || isMock || mutating}
            className="h-9"
          >
            <RiRefreshLine className="text-lg shrink-0" /> Refresh
          </Button>
        </div>
      </div>

      <div className="flex flex-wrap items-center gap-2 mb-4">
        <SelectBox
          aria-label="Job list view"
          disabled={mutating}
          value={view}
          onChange={(e: ChangeEvent<HTMLSelectElement>) => {
            setMutationError(null);
            setChannelFilter('all');
            setView(e.target.value as CronView);
          }}
          className="h-9 min-w-[160px]"
        >
          <option value="live">Live Jobs</option>
          <option value="deleted">Recycle Bin</option>
        </SelectBox>

        <SearchBox
          placeholder="Filter by ID or message..."
          value={filter}
          onChange={(e) => setFilter(e.target.value)}
          className="h-9"
        />

        <SelectBox
          aria-label="Job status"
          value={statusFilter}
          onChange={(e: ChangeEvent<HTMLSelectElement>) => setStatusFilter(e.target.value as any)}
          className="h-9"
        >
          <option value="all">All Status</option>
          <option value="enabled">Enabled</option>
          <option value="disabled">Disabled</option>
          <option value="executed">Executed</option>
        </SelectBox>

        <SelectBox
          aria-label="Schedule type"
          value={scheduleKindFilter}
          onChange={(e: ChangeEvent<HTMLSelectElement>) => setScheduleKindFilter(e.target.value as any)}
          className="h-9"
        >
          <option value="all">All Types</option>
          <option value="cron">Recurring (Cron)</option>
          <option value="at">One-shot (At)</option>
        </SelectBox>

        <SelectBox
          aria-label="Job channel"
          value={channelFilter}
          onChange={(e: ChangeEvent<HTMLSelectElement>) => setChannelFilter(e.target.value)}
          className="h-9 min-w-[140px]"
        >
          <option value="all">All Channels</option>
          {availableChannels.map(ch => (
            <option key={ch} value={ch}>{ch.toUpperCase()}</option>
          ))}
        </SelectBox>
      </div>

      {/* Row-level pause / resume have no modal of their own; the confirm, detail
          and edit modals each render their own copy of this while open, since a
          banner painted here would sit under their overlay. */}
      {errorSlot === 'page' && (
        <div className="mb-6 bg-err/5 border border-err/20 text-err rounded-xl px-4 py-3 text-sm break-words">
          {mutationError}
        </div>
      )}

      <div className="table-panel">
        {error !== null ? (
          <AdminLoadError title={deletedView ? "Couldn't load the recycle bin" : "Couldn't load cron jobs"} message={error} onRetry={refresh} />
        ) : (
          <>
            <div className="flex-1 overflow-auto overscroll-none">
              <table className="data-table table-fixed min-w-[850px]">
                <thead>
                  <tr>
                    <th className="w-[18%]">Job</th>
                    <th className="w-[86px] xl:w-[105px]">Status</th>
                    <th className="w-[108px] xl:w-[168px]">Schedule</th>
                    <th className="w-[74px] xl:w-[95px]">Channel</th>
                    <th>Prompt</th>
                    <th className="w-[94px] xl:w-[116px]">Created At</th>
                    <th className="w-[94px] xl:w-[116px]">
                      {deletedView ? 'Deleted At' : 'Next Trigger'}
                    </th>
                    <th className="w-[144px] xl:w-[164px] text-right">Actions</th>
                  </tr>
                </thead>
                <tbody>
                  {items.length === 0 && !loading && (
                    <tr>
                      <td
                        colSpan={8}
                        className="px-6 py-10 text-center text-ink-soft text-sm"
                      >
                        {deletedView ? 'Recycle bin is empty.' : 'No cron jobs found.'}
                      </td>
                    </tr>
                  )}
                  {items.map((job) => {
                    const toggle = toggleActionFor(job.status);
                    return (
                      <tr key={job.id}>
                        <td>
                          {/* Jobs created before titles existed fall back to their prompt. */}
                          <span className="text-sm font-medium line-clamp-2" title={job.title || job.prompt}>
                            {job.title || job.prompt}
                          </span>
                          <code className="block truncate text-xs text-ink-soft" title={job.id}>{job.id}</code>
                        </td>
                        <td>{statusBadge(job.status)}</td>
                        <td>{scheduleDisplay(job.schedule, job.timezone)}</td>
                        <td>
                          <span className="text-sm font-medium">{job.channel}</span>
                        </td>
                        <td>
                          <span className="line-clamp-2" title={job.prompt}>{job.prompt}</span>
                        </td>
                        <td>
                          <div className="text-ink-soft text-[13px] leading-snug">
                            {formatTimestamp(job.created_at)}
                          </div>
                        </td>
                        <td>
                          <div className="text-ink-soft text-[13px] leading-snug">
                            {formatTimestamp(deletedView ? job.deleted_at : job.next_trigger_at)}
                          </div>
                        </td>
                        <td className="text-right">
                          <div className="inline-flex xl:gap-1 [&>button]:size-8">
                            <IconButton
                              aria-label="View job detail"
                              onClick={() => setSelected(job)}
                            >
                              <RiEyeLine />
                            </IconButton>
                            {deletedView ? (
                              <IconButton
                                aria-label="Restore cron job"
                                title="Restore from the recycle bin"
                                onClick={() => {
                                  void handleAction(job.id, 'restore');
                                }}
                                disabled={isMock || mutating}
                                className="!border-ok !text-ok hover:!bg-ok/10"
                              >
                                <RiArrowGoBackLine />
                              </IconButton>
                            ) : (
                              <>
                                <IconButton
                                  aria-label="Edit cron job"
                                  title="Edit: prompt, title, schedule or timezone"
                                  onClick={() => openEditor(job)}
                                  disabled={isMock || mutating}
                                >
                                  <RiPencilLine />
                                </IconButton>
                                {toggle && (
                                  <IconButton
                                    aria-label={toggle === 'pause' ? 'Pause cron job' : 'Resume cron job'}
                                    title={
                                      toggle === 'pause'
                                        ? 'Pause: stop firing until resumed'
                                        : 'Resume: next trigger recomputed from now'
                                    }
                                    onClick={() => {
                                      void handleAction(job.id, toggle);
                                    }}
                                    disabled={isMock || mutating}
                                  >
                                    {toggle === 'pause' ? <RiPauseLine /> : <RiPlayLine />}
                                  </IconButton>
                                )}
                                {/* A built-in job has a config switch and a
                                    pause button; the server refuses to delete
                                    it, so offering the affordance would only
                                    produce a 400. */}
                                {job.builtin !== true && (
                                  <IconButton
                                    aria-label="Move cron job to recycle bin"
                                    title="Move to the recycle bin"
                                    onClick={() => {
                                      setMutationError(null);
                                      setPendingDeleteId(job.id);
                                    }}
                                    disabled={isMock || mutating}
                                    className="!border-err !text-err hover:!bg-err/10"
                                  >
                                    <RiDeleteBinLine />
                                  </IconButton>
                                )}
                              </>
                            )}
                          </div>
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>

            <TablePagination
              label="jobs"
              empty={deletedView ? 'Recycle bin is empty' : 'No cron jobs'}
              loading={loading}
              offset={pageOffset}
              count={items.length}
              total={total}
              pageSize={pageSize}
              pageSizes={PAGE_SIZE_OPTIONS}
              onPageSize={setPageSize}
              onOffset={setOffset}
            />
          </>
        )}
      </div>

      {selected && (
        <CronDetailModal
          job={selected}
          submitting={mutating}
          error={errorSlot === 'detail' ? mutationError : null}
          onClose={() => {
            setMutationError(null);
            setSelected(null);
          }}
          onEdit={selected.deleted_at !== null && selected.deleted_at !== undefined
            ? undefined
            : () => openEditor(selected)}
          onTrash={
            (selected.deleted_at !== null && selected.deleted_at !== undefined)
              || selected.builtin === true
              ? undefined
              : () => {
                  setMutationError(null);
                  setPendingDeleteId(selected.id);
                }
          }
          onRestore={
            selected.deleted_at !== null && selected.deleted_at !== undefined
              ? () => {
                  void handleAction(selected.id, 'restore');
                }
              : undefined
          }
        />
      )}
      {editing && (
        <CronEditModal
          key={editing.id}
          job={editing}
          submitting={mutating}
          error={errorSlot === 'edit' ? mutationError : null}
          onClose={() => {
            setMutationError(null);
            setEditing(null);
          }}
          onSave={(patch) => {
            void handleEditSave(editing.id, patch);
          }}
        />
      )}
      {pendingDeleteId !== null && (
        <TrashConfirmModal
          id={pendingDeleteId}
          submitting={mutating}
          error={errorSlot === 'trash' ? mutationError : null}
          onCancel={() => {
            setPendingDeleteId(null);
            setMutationError(null);
          }}
          onConfirm={() => {
            void handleDelete(pendingDeleteId);
          }}
        />
      )}
    </div>
  );
}

function CronDetailModal({
  job,
  submitting,
  error,
  onClose,
  onEdit,
  onTrash,
  onRestore,
}: {
  job: CronJob;
  submitting: boolean;
  error: string | null;
  onClose: () => void;
  onEdit?: () => void;
  onTrash?: () => void;
  onRestore?: () => void;
}) {
  return (
    <ModalDialog label="Cron job detail" busy={submitting} onDismiss={onClose}>
      <header className="shrink-0 flex items-center justify-between gap-6 px-6 py-4 border-b border-line">
        <div className="flex items-center gap-3 min-w-0">
          <h3 className="font-medium shrink-0">Cron Job Detail</h3>
          <code className="font-mono text-sm bg-hover px-2 py-0.5 rounded border border-line truncate">{job.id}</code>
        </div>
        <div className="flex items-center gap-4 shrink-0">
          {onEdit && (
            <button
              type="button"
              onClick={onEdit}
              disabled={submitting}
              className="text-[13px] font-medium text-ink-soft hover:text-ink cursor-pointer inline-flex items-center gap-1"
            >
              <RiPencilLine className="text-base" /> Edit
            </button>
          )}
          {onRestore && (
            <button
              type="button"
              onClick={onRestore}
              disabled={submitting}
              className="text-[13px] font-medium text-ok hover:text-ok/80 cursor-pointer inline-flex items-center gap-1"
            >
              <RiArrowGoBackLine className="text-base" /> Restore
            </button>
          )}
          {onTrash && (
            <button
              type="button"
              onClick={onTrash}
              disabled={submitting}
              className="text-[13px] font-medium text-err hover:text-err/80 cursor-pointer inline-flex items-center gap-1"
            >
              <RiDeleteBinLine className="text-base" /> Move to Bin
            </button>
          )}
          <button
            type="button"
            onClick={onClose}
            data-initial-focus
            disabled={submitting}
            className="text-[13px] font-medium text-ink-soft hover:text-ink cursor-pointer"
          >
            Close
          </button>
        </div>
      </header>
      <div className="px-6 py-4 space-y-4 overflow-y-auto min-h-0">
        {error !== null && (
          <div role="alert" className="bg-err/5 border border-err/20 text-err rounded-xl px-4 py-3 text-sm break-words">
            {error}
          </div>
        )}
        <div className="grid grid-cols-2 gap-4">
          <div>
            <label className={fieldLabel}>User ID</label>
            <div className="font-mono text-sm break-all">{job.user_id}</div>
          </div>
          <div>
            <label className={fieldLabel}>Channel</label>
            <div className="font-medium text-sm">{job.channel}</div>
          </div>
          <div>
            <label className={fieldLabel}>Created At</label>
            <div className="text-sm">{formatTimestamp(job.created_at)}</div>
          </div>
          <div>
            <label className={fieldLabel}>Last Triggered</label>
            <div className="text-sm">{formatTimestamp(job.last_triggered_at)}</div>
          </div>
          <div>
            <label className={fieldLabel}>Timezone</label>
            <div className="text-sm">{job.timezone}</div>
          </div>
          {job.deleted_at !== null && job.deleted_at !== undefined && (
            <div>
              <label className={fieldLabel}>Deleted At</label>
              <div className="text-sm">{formatTimestamp(job.deleted_at)}</div>
            </div>
          )}
        </div>

        <div>
          <label className={fieldLabel}>Prompt</label>
          <div className="bg-canvas border border-line rounded-md px-4 py-3 text-sm break-words">
            {job.prompt}
          </div>
        </div>

        {job.preflight && (
          <div>
            <div className={fieldLabel}>Bash preflight</div>
            <pre className="admin-field whitespace-pre-wrap break-all">{job.preflight.command}</pre>
            <p className="mt-1 text-xs text-ink-soft">
              work/{job.preflight.workdir} · {job.preflight.timeout_seconds ?? DEFAULT_CHECK_TIMEOUT}s
            </p>
            {job.preflight.secret_env && (
              <p className="mt-1 break-all text-xs text-ink-soft">
                Vault secrets · {job.preflight.secret_env.join(', ')}
              </p>
            )}
          </div>
        )}

        {job.origin_session_id !== null && job.origin_session_id !== undefined && (
          <div>
            <label className={fieldLabel}>Origin Session</label>
            <code className="font-mono text-[13px] break-all">{job.origin_session_id}</code>
          </div>
        )}
      </div>
    </ModalDialog>
  );
}

function TestPreflight({ form, disabled }: { form: CronEditForm; disabled: boolean }) {
  const client = useAdminClient();
  const mock = useMockMode();
  const { logout } = useAuth();
  const [pending, setPending] = useState(false);
  const [result, setResult] = useState<{ key: string; text: string } | null>(null);
  const body = preflightFromForm(form);
  const key = JSON.stringify(body);
  async function runCheck() {
    setPending(true);
    setResult(null);
    try {
      const { data, error, response } = await client.POST('/v1/cron/preflight/test', { body });
      if (response.status === 401) { logout(); return; }
      const text = data
        ? [data.decision, data.exit_code != null && 'exit ' + data.exit_code,
            data.duration_ms + ' ms'].filter(Boolean).join(' · ') + (data.output != null ? '\n' + data.output : '')
        : responseErrorMessage(error, response.status);
      setResult({ key, text });
    } catch (e) {
      setResult({ key, text: networkMessage(e) });
    } finally {
      setPending(false);
    }
  }
  return (
    <div>
      <Button type="button" onClick={() => void runCheck()}
        disabled={disabled || mock || pending || !validTimeout(form.timeout)}>
        {pending ? 'Testing…' : 'Test preflight'}
      </Button>
      {result?.key === key && (
        <pre role="status" className="mt-2 max-h-36 overflow-auto whitespace-pre-wrap break-all rounded-md bg-canvas p-2 text-xs">
          {result.text}
        </pre>
      )}
    </div>
  );
}

function CronEditModal({
  job,
  submitting,
  error,
  onClose,
  onSave,
}: {
  job: CronJob;
  submitting: boolean;
  error: string | null;
  onClose: () => void;
  onSave: (patch: UpdateCronRequest) => void;
}) {
  const [form, setForm] = useState<CronEditForm>(() => jobToEditForm(job));

  const patch = cronEditPatch(job, form);
  const changed = Object.keys(patch);
  const blocked =
    submitting
    || changed.length === 0
    || cronEditIncomplete(form);
  const reschedules = patch.schedule !== undefined || patch.timezone !== undefined;

  const set = <K extends keyof CronEditForm>(key: K, value: CronEditForm[K]) =>
    setForm((f) => ({ ...f, [key]: value }));

  return (
    <ModalDialog label="Edit cron job" busy={submitting} onDismiss={onClose}>
      <header className="shrink-0 flex items-center justify-between gap-6 px-6 py-4 border-b border-line">
        <div className="flex items-center gap-3 min-w-0">
          <h3 className="font-medium shrink-0">Edit Cron Job</h3>
          <code className="font-mono text-sm bg-hover px-2 py-0.5 rounded border border-line truncate">
            {job.id}
          </code>
        </div>
        <button
          type="button"
          onClick={onClose}
          disabled={submitting}
          className="text-[13px] font-medium text-ink-soft hover:text-ink cursor-pointer shrink-0"
        >
          Close
        </button>
      </header>

      <div className="px-6 py-4 space-y-4 overflow-y-auto min-h-0">
        {error !== null && (
          <div role="alert" className="bg-err/5 border border-err/20 text-err rounded-xl px-4 py-3 text-sm break-words">
            {error}
          </div>
        )}

        {job.status === 'disabled' && (
          <div className={modalNotice}>
            <RiPauseLine className="text-base shrink-0 mt-0.5 text-ink-soft" />
            <span>
              This job is <strong className="font-medium">paused</strong>, and saving keeps
              it paused — an edit never restarts a job. Resume it when you want it running again.
            </span>
          </div>
        )}
        {job.status === 'executed' && (
          <div className={modalNotice}>
            <RiAlarmLine className="text-base shrink-0 mt-0.5 text-ink-soft" />
            <span>
              This one-shot has already fired. Give it a one-shot time in the future to arm it
              again — it keeps its id and its past runs.
            </span>
          </div>
        )}

        {job.builtin === true && (
          <div className="rounded-md border border-line bg-surface-2 px-3 py-2 text-[13px] text-ink-soft">
            This job is part of Baybo. Its schedule is yours to change; its name
            and instruction are the runtime's, and the server refuses edits to
            them. Switch it off for good in <code>baybo.json</code>.
          </div>
        )}

        <div className="grid grid-cols-2 gap-4">
          <div className="col-span-2">
            <label className={fieldLabel} htmlFor="cron-edit-title">
              Title
            </label>
            <input
              id="cron-edit-title"
              className="admin-field"
              value={form.title}
              disabled={submitting || job.builtin === true}
              onChange={(e) => set('title', e.target.value)}
              placeholder="e.g. Morning digest"
            />
          </div>

          <div>
            <label className={fieldLabel} htmlFor="cron-edit-kind">
              Schedule Type
            </label>
            <SelectBox
              id="cron-edit-kind"
              className="w-full h-10 !border !text-sm"
              value={form.scheduleKind}
              disabled={submitting}
              onChange={(e: ChangeEvent<HTMLSelectElement>) =>
                set('scheduleKind', e.target.value as CronSchedule['kind'])
              }
            >
              <option value="cron">Recurring (Cron)</option>
              <option value="at">One-shot (At)</option>
            </SelectBox>
          </div>

          <div>
            <label className={fieldLabel} htmlFor="cron-edit-timezone">
              Timezone
            </label>
            <input
              id="cron-edit-timezone"
              className="admin-field h-10"
              value={form.timezone}
              disabled={submitting}
              onChange={(e) => set('timezone', e.target.value)}
              placeholder="e.g. Asia/Shanghai"
            />
          </div>

          <div className="col-span-2">
            {form.scheduleKind === 'cron' ? (
              <>
                <label className={fieldLabel} htmlFor="cron-edit-expr">
                  Cron Expression
                </label>
                <input
                  id="cron-edit-expr"
                  className="admin-field"
                  value={form.expr}
                  disabled={submitting}
                  onChange={(e) => set('expr', e.target.value)}
                  placeholder="0 9 * * *"
                />
                <p className="mt-1 text-xs text-ink-soft">
                  Five fields, evaluated in the job's timezone.
                </p>
              </>
            ) : (
              <>
                <label className={fieldLabel} htmlFor="cron-edit-at">
                  Fires At
                </label>
                <input
                  id="cron-edit-at"
                  type="datetime-local"
                  className="admin-field"
                  value={form.at}
                  disabled={submitting}
                  onChange={(e) => set('at', e.target.value)}
                />
                <p className="mt-1 text-xs text-ink-soft">
                  A single moment, in your local time. A time that has already passed is refused.
                </p>
              </>
            )}
          </div>
        </div>

        <div>
          <label className={fieldLabel} htmlFor="cron-edit-prompt">
            Prompt
          </label>
          <textarea
            id="cron-edit-prompt"
            className="admin-field resize-y"
            rows={4}
            value={form.prompt}
            disabled={submitting || job.builtin === true}
            onChange={(e) => set('prompt', e.target.value)}
            placeholder="What the job should do when it fires"
          />
        </div>

        {job.builtin !== true && form.scheduleKind === 'cron' && (
          <fieldset className="space-y-3 border-t border-line pt-4" disabled={submitting}>
            <div>
              <label htmlFor="cron-preflight-command" className={fieldLabel}>Bash preflight (optional)</label>
              <textarea id="cron-preflight-command" rows={2} className="admin-field font-mono resize-y"
                placeholder="bash scripts/check.sh" value={form.command}
                onChange={e => set('command', e.target.value)} />
              <p className="mt-1 text-xs text-ink-soft">
                Exit 10 skips the run. Exit 0 sends stdout to the agent. Errors also wake the agent.
                Tests and scheduled checks run directly on the gateway host and can modify files and use the network. Clear the command to remove the check.
              </p>
            </div>
            {form.command.trim() && (
              <>
                <div className="grid grid-cols-2 gap-4">
                  <label className={fieldLabel}>Directory under work/
                    <input className="admin-field mt-1" placeholder="." value={form.workdir}
                      onChange={e => set('workdir', e.target.value)} />
                  </label>
                  <label className={fieldLabel}>Timeout (1–{MAX_CHECK_TIMEOUT} seconds)
                    <input type="number" min={1} max={MAX_CHECK_TIMEOUT} className="admin-field mt-1"
                      value={form.timeout} onChange={e => set('timeout', e.target.value)} />
                  </label>
                </div>
                <label className={fieldLabel}>Vault secret names (optional)
                  <input className="admin-field mt-1 font-mono" autoComplete="off" spellCheck={false}
                    placeholder="MEMO_SERVER_URL, MEMO_ACCESS_TOKEN" value={form.secretEnv}
                    onChange={e => set('secretEnv', e.target.value)} />
                </label>
                <p className="text-xs text-ink-soft">
                  Enter names only, separated by commas. Tests and scheduled checks receive their current values as environment variables.
                </p>
                <TestPreflight form={form} disabled={submitting} />
              </>
            )}
          </fieldset>
        )}
        {job.preflight && form.scheduleKind === 'at' && (
          <div className={modalNotice}>Saving a one-shot schedule removes the Bash preflight.</div>
        )}

        {reschedules && job.status !== 'disabled' && (
          <div className={modalNotice}>
            <RiTimeLine className="text-base shrink-0 mt-0.5 text-ink-soft" />
            <span>
              The next fire time is recomputed from now — the runs this job missed are never made
              up.
            </span>
          </div>
        )}
      </div>

      <footer className="shrink-0 flex items-center justify-end gap-2 px-6 py-3 border-t border-line bg-canvas">
        <span className="mr-auto text-xs text-ink-soft">
          {changed.length === 0 ? 'No changes yet' : `Sends only: ${changed.join(', ')}`}
        </span>
        <Button
          type="button"
          onClick={onClose}
          disabled={submitting}
          className="!py-1 !px-3 !text-[13px] h-9"
        >
          Cancel
        </Button>
        <Button
          type="button"
          variant="primary"
          onClick={() => onSave(patch)}
          disabled={blocked}
          className="!py-1 !px-3 !text-[13px] h-9 gap-1.5"
        >
          {submitting ? (
            <RiLoader4Line className="animate-spin text-base shrink-0" />
          ) : (
            <RiSaveLine className="text-base shrink-0" />
          )}
          Save Changes
        </Button>
      </footer>
    </ModalDialog>
  );
}

function TrashConfirmModal({
  id,
  submitting,
  error,
  onCancel,
  onConfirm,
}: {
  id: string;
  submitting: boolean;
  error: string | null;
  onCancel: () => void;
  onConfirm: () => void;
}) {
  return (
    <ModalDialog label="Move to recycle bin" compact busy={submitting} onDismiss={onCancel}>
      <header className="shrink-0 px-6 py-4 border-b border-line">
        <h3 className="font-medium">Move to Recycle Bin</h3>
      </header>
      <div className="px-6 py-4 space-y-3 overflow-y-auto min-h-0">
        <p className="text-[0.95rem]">
          Move cron job{' '}
          <code className="font-mono text-[13px] bg-hover px-1 rounded border border-line">
            {id}
          </code>
          {' '}to the recycle bin? It stops firing and leaves this list, but the record is kept —
          you can restore it from the Recycle Bin view.
        </p>
        {error !== null && (
          <div role="alert" className="bg-err/5 border border-err/20 text-err rounded-xl px-4 py-3 text-sm break-words">
            {error}
          </div>
        )}
      </div>
      <footer className="shrink-0 flex justify-end gap-2 px-6 py-3 border-t border-line bg-canvas">
        <Button
          type="button"
          onClick={onCancel}
          disabled={submitting}
          className="!py-1 !px-3 !text-[13px] h-9"
        >
          Cancel
        </Button>
        <Button
          type="button"
          onClick={onConfirm}
          disabled={submitting}
          variant="danger"
          className="h-9 text-[13px]"
        >
          {submitting && <RiLoader4Line className="animate-spin text-base shrink-0" />}
          <RiDeleteBinLine className="text-base shrink-0" /> Move to Bin
        </Button>
      </footer>
    </ModalDialog>
  );
}
