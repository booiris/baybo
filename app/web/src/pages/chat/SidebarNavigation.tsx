import { RiArrowRightSLine } from 'react-icons/ri';
import type { ReactNode } from 'react';
import type { SessionSummary } from './types';

export function Activity({
  sessions, pendingIds, count = sessions.length,
}: {
  sessions: SessionSummary[];
  pendingIds: ReadonlySet<string>;
  count?: number;
}) {
  const unread = sessions.reduce((sum, s) => sum + s.unread, 0);
  return (
    <>
      {sessions.some(s => pendingIds.has(s.session_id)) && (
        <span className="size-2 rounded-full shrink-0 bg-warn" title="Waiting for you" />
      )}
      {unread > 0 && (
        <span className="size-2 rounded-full shrink-0 bg-accent" title={unreadLabel(unread)} />
      )}
      <span className="text-xs tabular-nums text-ink-soft">{count}</span>
    </>
  );
}

export function unreadLabel(count: number): string {
  return `${count} unread message${count === 1 ? '' : 's'}`;
}

export function ViewLink({
  icon, name, onOpen, children,
}: {
  icon: ReactNode;
  name: string;
  onOpen: () => void;
  children: ReactNode;
}) {
  return (
    <button
      type="button"
      className="flex w-full items-center gap-2 rounded-xl px-2 py-1.5 text-sm text-ink hover:bg-hover"
      onClick={onOpen}
    >
      <span className="text-base text-ink-soft">{icon}</span>
      <span className="flex-1 truncate text-left">{name}</span>
      {children}
      <RiArrowRightSLine className="text-base text-ink-soft" aria-hidden />
    </button>
  );
}
