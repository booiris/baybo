import type { SessionSummary } from './types';

export function cronCollapseKey(jobId: string): string {
  return `cron:${jobId}`;
}

/** A cron group: every visible fire of one recurring cron job, collapsed into
 *  a single labelled block. It is **derived**, never stored — not a folder, not
 *  a `session_folders` row, no id of its own beyond the job's. See
 *  `docs/cron-groups.md`. */
export interface CronGroup {
  jobId: string;
  /** The group's label (the job's live title, or its snapshot once the job is
   *  gone). A fire with no resolvable title is not groupable and stays flat. */
  title: string;
  /** Whether the user pinned this group (`cron_jobs.pinned`, surfaced on every
   *  member as `cron_group_pinned`). Pinned groups sort ahead of the rest of the
   *  cron block — the group is the only thing that can be pinned here, since a
   *  fire is a moment and the job is the recurring thing the user cares about. */
  pinned: boolean;
  /** Members drawn inside the group, in incoming (newest-first) order. */
  sessions: SessionSummary[];
}

export interface SessionBuckets {
  recent: SessionSummary[];
  pinned: SessionSummary[];
  /** Newest-group-first (by each group's newest member's `last_active`). */
  cronGroups: CronGroup[];
  chatsByFolder: Map<string, SessionSummary[]>;
  ungroupedFires: SessionSummary[];
}

function newestActive(sessions: SessionSummary[]): number {
  let newest = Number.NEGATIVE_INFINITY;
  for (const s of sessions) {
    const t = new Date(s.last_active).getTime();
    if (!Number.isNaN(t) && t > newest) newest = t;
  }
  return newest;
}

export function withoutArchived(sessions: SessionSummary[]): SessionSummary[] {
  return sessions.filter((s) => !s.archived);
}

/** Each chat appears once on the home screen. Pins retain their folder membership.
 *  Individually pinned cron fires still escape their job's group. */
export function bucketSessions(
  sessions: SessionSummary[],
  reachableFolderIds: ReadonlySet<string>,
): SessionBuckets {
  const recent: SessionSummary[] = [];
  const pinned: SessionSummary[] = [];
  const byJob = new Map<string, CronGroup>();
  const chatsByFolder = new Map<string, SessionSummary[]>();
  const ungroupedFires: SessionSummary[] = [];

  for (const s of sessions) {
    if (s.archived) {
      continue;
    }
    if (s.pinned) {
      pinned.push(s);
      if (s.cron_job_id !== undefined) continue;
    }
    if (s.cron_job_id !== undefined) {
      if (s.cron_job_title !== undefined && s.cron_job_title !== '') {
        const group = byJob.get(s.cron_job_id) ?? {
          jobId: s.cron_job_id,
          title: s.cron_job_title,
          // Every member of a job carries the same bit (it is read off the one
          // live job), so the first member to arrive settles it.
          pinned: s.cron_group_pinned ?? false,
          sessions: [],
        };
        group.sessions.push(s);
        byJob.set(s.cron_job_id, group);
      } else {
        ungroupedFires.push(s);
      }
      continue;
    }
    if (!s.pinned) recent.push(s);
    if (s.folder_id !== undefined && reachableFolderIds.has(s.folder_id)) {
      const arr = chatsByFolder.get(s.folder_id) ?? [];
      arr.push(s);
      chatsByFolder.set(s.folder_id, arr);
    }
  }

  // Folders carry a user-chosen `position`; a cron group has none, so it sorts
  // by its newest visible member — when a job fires, its group floats to the
  // top of the cron block, and so does any later activity on one of its fires,
  // a user reply included (the server stamps `last_active` and pulses the new
  // value back; the client-side move-to-front only reorders members *within*
  // the group). Ties fall back to the job id so the order is stable.
  //
  // A PINNED group sorts ahead of all of them. That is the only thing the pin
  // buys: a job that fires often is already at the top of this block by recency
  // ("48 fires a day become one row moving"), so the pin exists for the LOW
  // frequency job — the weekly digest that would otherwise sink between fires.
  const cronGroups = [...byJob.values()].sort((a, b) => {
    if (a.pinned !== b.pinned) return a.pinned ? -1 : 1;
    const diff = newestActive(b.sessions) - newestActive(a.sessions);
    return diff !== 0 ? diff : a.jobId.localeCompare(b.jobId);
  });

  return { recent, pinned, cronGroups, chatsByFolder, ungroupedFires };
}

/** Unread across the members drawn *inside* the group. An escaped (pinned) fire
 *  is deliberately not counted — it carries its own badge in the Pinned block,
 *  and counting it here would double it. */
export function cronGroupUnread(group: CronGroup): number {
  return group.sessions.reduce((sum, s) => sum + s.unread, 0);
}
