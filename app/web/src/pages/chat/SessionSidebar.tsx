import { Fragment, useLayoutEffect, useRef, useCallback, useEffect, useMemo, useState, type ReactNode } from 'react';
import { Link, useNavigate } from 'react-router-dom';
import {
  RiAddLine,
  RiChat1Line,
  RiCloseLine,
  RiEyeOffLine,
  RiLoader4Line,
  RiPushpin2Fill,
  RiPushpin2Line,
  RiStackLine,
  RiArrowRightSLine,
  RiArrowDownSLine,
  RiArrowLeftLine,
  RiFolderAddLine,
  RiFolder3Line,
  RiFolderOpenLine,
  RiSearchLine,
  RiTimeLine,
} from 'react-icons/ri';
import {
  DndContext,
  DragOverlay,
  PointerSensor,
  KeyboardSensor,
  useSensor,
  useSensors,
  useDraggable,
  useDroppable,
  pointerWithin,
  closestCenter,
  type DragStartEvent,
  type DragEndEvent,
} from '@dnd-kit/core';
import {
  SortableContext,
  sortableKeyboardCoordinates,
  verticalListSortingStrategy,
  useSortable,
  arrayMove,
} from '@dnd-kit/sortable';
import { CSS } from '@dnd-kit/utilities';
import type { Folder, SessionSummary } from './types';
import { useQueueCounts } from './queueStore';
import { useFolders, useFolderStore } from './folderStore';
import { ChatContextMenu, FolderContextMenu } from './FolderContextMenu';
import { MAX_SESSION_TITLE_LEN, seedTitleDraft, titleToCommit } from './renameTitle';
import {
  bucketSessions,
  cronCollapseKey,
  cronGroupUnread,
  type CronGroup,
} from './sessionBuckets';
import { SearchPanel } from './SearchPanel';
import { searchOpenHref } from './searchJump';
import { Activity, ViewLink, unreadLabel } from './SidebarNavigation';
import { dayLabel, filterChats, useSidebarView, usePinOrder } from './sidebarViews';

const MAX_DEPTH = 2;

// dnd item id prefixes — folders and chats share one DndContext, so ids are
// namespaced and parsed back on drag end.
const CHAT_PREFIX = 'chat:';
const FOLDER_PREFIX = 'folder:';
const MOVE_TARGET_PREFIX = 'move:';
const UNCATEGORIZED_DROP_ID = 'drop:uncategorized';

/** The unread pill, shared by a chat row and a collapsed cron group's
 *  header (which sums the unread of the rows it is hiding). */
const UNREAD_BADGE =
  'shrink-0 min-w-[20px] h-5 px-1.5 rounded-full bg-accent text-white text-[11px] font-medium flex items-center justify-center leading-none';

/** Cap the badge's digits — a half-hourly cron job racks up fires fast. */
function unreadDigits(count: number): string {
  return count > 99 ? '99+' : String(count);
}

type DragKind = { kind: 'chat'; id: string } | { kind: 'folder'; id: string } | null;

function parseDragId(raw: string): DragKind {
  if (raw.startsWith(CHAT_PREFIX)) return { kind: 'chat', id: raw.slice(CHAT_PREFIX.length) };
  if (raw.startsWith(MOVE_TARGET_PREFIX)) return { kind: 'folder', id: raw.slice(MOVE_TARGET_PREFIX.length) };
  if (raw.startsWith(FOLDER_PREFIX)) return { kind: 'folder', id: raw.slice(FOLDER_PREFIX.length) };
  return null;
}

/** Compact human-readable age. Same shape the logs page uses, kept
 *  local since the dep would be marginal. */
function relativeAge(iso: string, now: number = Date.now()): string {
  const t = new Date(iso).getTime();
  if (Number.isNaN(t)) return '';
  const diffSec = Math.max(0, Math.floor((now - t) / 1000));
  if (diffSec < 5) return 'just now';
  if (diffSec < 60) return `${diffSec}s ago`;
  if (diffSec < 3600) return `${Math.floor(diffSec / 60)}m ago`;
  if (diffSec < 86400) return `${Math.floor(diffSec / 3600)}h ago`;
  if (diffSec < 86400 * 7) return `${Math.floor(diffSec / 86400)}d ago`;
  return new Date(iso).toLocaleDateString(undefined, { month: 'short', day: 'numeric' });
}

interface RowCallbacks {
  onHide: (id: string) => void;
  onTogglePin: (id: string, pinned: boolean) => void;
  onContextMenu: (session: SessionSummary, x: number, y: number) => void;
}

/** Per-row rename state, threaded down the same way the folder tree threads
 *  its own (see `FolderHeader`). Only the row being renamed gets `renaming`. */
interface RowRenameProps {
  renaming: boolean;
  renameDraft: string;
  onRenameDraft: (value: string) => void;
  onRenameCommit: () => void;
  onRenameCancel: () => void;
}

function SessionRow({
  reorderable,
  session,
  active,
  hasPending,
  unreadCount,
  queueCount,
  depth,
  onHide,
  onTogglePin,
  onContextMenu,
  renaming,
  renameDraft,
  onRenameDraft,
  onRenameCommit,
  onRenameCancel,
}: {
  reorderable: boolean;
  session: SessionSummary;
  active: boolean;
  hasPending: boolean;
  unreadCount: number;
  queueCount: number;
  /** Indent level (0 for top-level buckets, 1+ inside folders). */
  depth: number;
} & RowCallbacks &
  RowRenameProps) {
  const draggable = session.cron_job_id === undefined || reorderable;
  const { setNodeRef: setDropRef, isOver } = useDroppable({
    id: CHAT_PREFIX + session.session_id,
    disabled: !reorderable,
  });
  const { attributes, listeners, setNodeRef, isDragging } = useDraggable({
    id: `${CHAT_PREFIX}${session.session_id}`,
    disabled: !draggable,
  });
  const style = {
    paddingLeft: depth > 0 ? `${depth * 14 + 12}px` : undefined,
    opacity: isDragging ? 0.4 : undefined,
  };
  // Unread badge only shows on background rows — the active row is
  // already cleared on entry, but guard anyway in case a frame races
  // the clearing effect.
  const showUnread = unreadCount > 0 && !active;
  const iconBtn = `flex items-center justify-center h-5 w-5 rounded shrink-0 ${
    active ? 'text-ink hover:bg-white/40' : 'text-ink-soft hover:bg-white'
  }`;
  const rowTone = active ? 'bg-row-active text-ink' : 'hover:bg-hover focus-within:bg-hover text-ink';
  // While renaming, the row is a plain div rather than a draggable Link. The
  // input would otherwise sit inside an anchor that navigates on click, a
  // draggable that swallows pointer moves, and dnd-kit's KeyboardSensor, which
  // claims Space and the arrow keys — the three things typing a name needs.
  if (renaming) {
    return (
      <div style={style} className={`flex items-center gap-1.5 px-2 py-1.5 rounded-xl ${rowTone}`}>
        <RiChat1Line
          className={`text-[0.8rem] shrink-0 ${active ? 'text-ink' : 'text-ink-soft'}`}
          aria-hidden
        />
        <input
          autoFocus
          value={renameDraft}
          maxLength={MAX_SESSION_TITLE_LEN}
          aria-label="Conversation title"
          onChange={(e) => onRenameDraft(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter') {
              e.preventDefault();
              onRenameCommit();
            } else if (e.key === 'Escape') {
              e.preventDefault();
              onRenameCancel();
            }
          }}
          onBlur={onRenameCommit}
          className="flex-1 min-w-0 bg-surface border border-line rounded px-1.5 py-0.5 text-xs text-ink focus:outline-none focus:border-accent"
        />
      </div>
    );
  }
  const label = session.title ?? session.last_user_text;
  const age = relativeAge(session.last_active);
  const showAge = !showUnread && queueCount === 0 && !hasPending;
  return (
    <div ref={setDropRef} className={`${isOver && !isDragging ? 'ring-1 ring-accent' : ''} group/row relative flex items-center rounded-xl transition-colors ${rowTone}`}>
      <Link
        ref={setNodeRef}
        style={style}
        {...(draggable ? attributes : {})}
        {...listeners}
        role="link"
        aria-current={active ? 'page' : undefined}
        to={`/chat/${session.session_id}`}
        onKeyDown={(event) => {
          // Keep Enter for navigation. Space still starts a keyboard drag.
          if (event.key !== 'Enter') listeners?.onKeyDown(event);
        }}
        onContextMenu={(e) => {
          e.preventDefault();
          onContextMenu(session, e.clientX, e.clientY);
        }}
        className="flex min-w-0 flex-1 items-center gap-1.5 px-2 py-1.5 rounded-xl touch-none"
        title={session.session_id}
      >
        {session.pinned ? (
          <RiPushpin2Fill className="text-[13px] shrink-0 text-ink-soft" title="Pinned" />
        ) : (
          <RiChat1Line className={`text-[13px] shrink-0 ${active ? 'text-ink' : 'text-ink-soft'}`} aria-hidden />
        )}
        <span
          className={`text-sm flex-1 truncate ${label != null && label.length > 0 ? '' : 'italic opacity-70'}`}
          title={label ?? undefined}
        >
          {label ?? 'New conversation'}
        </span>
        {queueCount > 0 ? (
          <span
            className="shrink-0 inline-flex items-center gap-0.5 text-[11px] tabular-nums text-ink-soft"
            title={`${queueCount} queued message${queueCount === 1 ? '' : 's'}`}
          >
            <RiStackLine className="text-[13px]" aria-hidden />
            <span className="sr-only">Queued messages </span>
            {queueCount > 99 ? '99+' : queueCount}
          </span>
        ) : null}
        {showUnread ? (
          <span className={UNREAD_BADGE} title={unreadLabel(unreadCount)}>
            {unreadDigits(unreadCount)}
          </span>
        ) : null}
        {hasPending ? (
          <span className="size-2 rounded-full shrink-0 bg-warn" title="Waiting for you" />
        ) : null}
        <span
          className={showAge
            ? 'shrink-0 text-[11px] text-ink-soft group-hover/row:hidden group-focus-within/row:hidden'
            : 'sr-only'}
        >
          {age}
        </span>
      </Link>
      <div className="flex w-0 shrink-0 items-center gap-0.5 overflow-clip group-hover/row:w-auto group-focus-within/row:w-auto group-focus-within/row:overflow-visible">
        <button
          type="button"
          onClick={() => onTogglePin(session.session_id, !session.pinned)}
          className={iconBtn}
          title={session.pinned ? 'Unpin' : 'Pin'}
          aria-label={session.pinned ? 'Unpin conversation' : 'Pin conversation'}
        >
          {session.pinned ? (
            <RiPushpin2Fill className="text-sm" />
          ) : (
            <RiPushpin2Line className="text-sm" />
          )}
        </button>
        <button
          type="button"
          onClick={() => onHide(session.session_id)}
          className={`${iconBtn} mr-1`}
          title="Hide from conversation list"
          aria-label="Hide conversation"
        >
          <RiEyeOffLine className="text-sm" />
        </button>
      </div>
    </div>
  );
}

/** A static (non-draggable) preview of a chat row for the DragOverlay. */
function ChatDragPreview({ session }: { session: SessionSummary }) {
  return (
    <div className="flex items-center gap-2 px-3 py-1.5 rounded-md border border-line bg-surface shadow-card w-[240px]">
      <RiChat1Line className="text-[0.8rem] shrink-0 text-ink-soft" aria-hidden />
      <span className="text-sm flex-1 truncate text-ink">
        {session.title ?? session.last_user_text ?? 'New conversation'}
      </span>
    </div>
  );
}

function SectionLabel({ children }: { children: ReactNode }) {
  return (
    <div className="px-2 pt-2 pb-0.5 flex items-center justify-between gap-2 select-none">
      <span className="text-[13px] font-medium text-ink-soft">
        {children}
      </span>
    </div>
  );
}

/** A folder header: drag handle (sortable), drop target (droppable), caret,
 *  folder icon, and name (or inline rename input). */
function FolderHeader({
  children,
  onNewChat,
  folder,
  depth,
  collapsed,
  renaming,
  renameDraft,
  onRenameDraft,
  onRenameCommit,
  onRenameCancel,
  onToggle,
  onContextMenu,
}: {
  children: ReactNode;
  onNewChat: () => void;
  folder: Folder;
  depth: number;
  collapsed: boolean;
  renaming: boolean;
  renameDraft: string;
  onRenameDraft: (v: string) => void;
  onRenameCommit: () => void;
  onRenameCancel: () => void;
  onToggle: () => void;
  onContextMenu: (folder: Folder, x: number, y: number) => void;
}) {
  // `useSortable` registers this folder as BOTH a sortable and a droppable under
  // the one id, so its `setNodeRef`/`isOver` cover the drop-target highlight —
  // a separate `useDroppable` on the same id would double-register and race the
  // unregister on unmount.
  const { attributes, listeners, setNodeRef, transform, transition, isDragging, isOver } =
    useSortable({
      id: `${FOLDER_PREFIX}${folder.id}`,
    });
  const style = {
    transform: CSS.Transform.toString(transform),
    transition,
    paddingLeft: `${depth * 14 + 4}px`,
    opacity: isDragging ? 0.4 : undefined,
  };
  return (
    <div
      ref={setNodeRef}
      style={style}
      onContextMenu={(e) => {
        e.preventDefault();
        onContextMenu(folder, e.clientX, e.clientY);
      }}
      className={`group flex items-center gap-1.5 pr-2 py-1 rounded-md border touch-none ${
        isOver ? 'border-accent bg-selected' : 'border-transparent hover:bg-hover'
      }`}
    >
      {renaming ? (
        <input
          autoFocus
          value={renameDraft}
          onChange={(e) => onRenameDraft(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter') {
              e.preventDefault();
              onRenameCommit();
            } else if (e.key === 'Escape') {
              e.preventDefault();
              onRenameCancel();
            }
          }}
          onBlur={onRenameCommit}
          className="flex-1 min-w-0 bg-surface border border-line rounded px-1.5 py-0.5 text-xs text-ink focus:outline-none focus:border-accent"
        />
      ) : (
        <>
          <button
            {...attributes}
            {...listeners}
            type="button"
            aria-expanded={!collapsed}
            title={folder.name}
            onClick={onToggle}
            onKeyDown={event => {
              if (event.key !== 'Enter') listeners?.onKeyDown(event);
            }}
            className="flex flex-1 min-w-0 items-center gap-1.5 text-sm text-ink py-0.5"
          >
            {collapsed ? <RiArrowRightSLine aria-hidden /> : <RiArrowDownSLine aria-hidden />}
            {collapsed ? <RiFolder3Line aria-hidden /> : <RiFolderOpenLine aria-hidden />}
            <span className="truncate text-left flex-1">{folder.name}</span>
            {children}
          </button>
          <button type="button" onClick={onNewChat} title="New chat here"
            aria-label={`New chat in ${folder.name}`}
            className="rounded-md p-0.5 text-ink-soft hover:text-ink hover:bg-surface">
            <RiAddLine />
          </button>
        </>
      )}
    </div>
  );
}

/** A cron group's header: a clock glyph (so it reads as "a scheduled job's
 *  stream", not a folder) and the group's label, in the folder header's
 *  styling. Deliberately inert compared to `FolderHeader` — no drag handle, no
 *  drop target, no rename input, no context menu: the group is derived from the
 *  session list and supports zero mutations, so there is nothing to offer.
 *  Collapsed, it surfaces the summed unread of the rows it is hiding. */
function CronGroupHeader({
  group,
  collapsed,
  unread,
  onToggle,
  onTogglePin,
}: {
  group: CronGroup;
  collapsed: boolean;
  unread: number;
  onToggle: () => void;
  onTogglePin: (jobId: string, pinned: boolean) => void;
}) {
  return (
    <div className="group flex items-center gap-1.5 pl-1 pr-2 py-1 rounded-md border border-transparent hover:bg-hover">
      <button
        type="button"
        onClick={onToggle}
        className="shrink-0 flex items-center justify-center h-5 w-5 text-ink-soft hover:text-ink cursor-pointer"
        title={collapsed ? 'Expand group' : 'Collapse group'}
        aria-label={collapsed ? 'Expand scheduled group' : 'Collapse scheduled group'}
      >
        {collapsed ? (
          <RiArrowRightSLine className="text-base" />
        ) : (
          <RiArrowDownSLine className="text-base" />
        )}
      </button>
      <span className="shrink-0 flex items-center text-ink-soft">
        <RiTimeLine className="text-base" aria-hidden />
      </span>
      <button
        type="button"
        onClick={onToggle}
        className="flex-1 min-w-0 truncate text-left text-xs font-medium text-ink cursor-pointer"
        title={group.title}
      >
        {group.title}
      </button>
      {/* Persistent glyph on a pinned group, swapped for the interactive toggle
          on hover — the session row's idiom. Pinning the GROUP pins the job, not
          any one fire: a fire is a moment, the job is the recurring thing. */}
      {group.pinned ? (
        <RiPushpin2Fill
          className="text-[0.7rem] shrink-0 text-ink-soft group-hover:hidden group-focus-within:hidden"
          title="Pinned"
        />
      ) : null}
      <button
        type="button"
        onClick={() => onTogglePin(group.jobId, !group.pinned)}
        className="hidden group-hover:flex group-focus-within:flex shrink-0 items-center justify-center h-5 w-5 text-ink-soft hover:text-ink cursor-pointer"
        title={group.pinned ? 'Unpin group' : 'Pin group to the top'}
        aria-label={group.pinned ? 'Unpin scheduled group' : 'Pin scheduled group'}
      >
        {group.pinned ? (
          <RiPushpin2Fill className="text-[0.8rem]" />
        ) : (
          <RiPushpin2Line className="text-[0.8rem]" />
        )}
      </button>
      {collapsed && unread > 0 ? (
        <span className={UNREAD_BADGE} title={unreadLabel(unread)}>
          {unreadDigits(unread)}
        </span>
      ) : null}
    </div>
  );
}

/** An inline new-folder input row inserted at a given depth. Enter commits,
 *  Escape cancels, blur commits-or-cancels. */
function NewFolderRow({
  depth,
  onCommit,
  onCancel,
}: {
  depth: number;
  onCommit: (name: string) => void;
  onCancel: () => void;
}) {
  const [draft, setDraft] = useState('');
  const commit = useCallback(() => {
    const name = draft.trim();
    if (name.length > 0) onCommit(name);
    else onCancel();
  }, [draft, onCommit, onCancel]);
  return (
    <div
      className="flex items-center gap-1.5 py-1 pr-2"
      style={{ paddingLeft: depth > 0 ? `${depth * 14 + 4}px` : '4px' }}
    >
      <span className="shrink-0 h-5 w-5 flex items-center justify-center text-ink-soft">
        <RiFolderAddLine className="text-base" />
      </span>
      <input
        autoFocus
        value={draft}
        onChange={(e) => setDraft(e.target.value)}
        onKeyDown={(e) => {
          if (e.key === 'Enter') {
            e.preventDefault();
            commit();
          } else if (e.key === 'Escape') {
            e.preventDefault();
            onCancel();
          }
        }}
        onBlur={commit}
        placeholder="Folder name…"
        className="flex-1 min-w-0 bg-surface border border-line rounded px-1.5 py-0.5 text-xs text-ink focus:outline-none focus:border-accent"
      />
    </div>
  );
}

function DropTarget({ id, children }: { id: string; children: ReactNode }) {
  const { setNodeRef, isOver } = useDroppable({ id });
  return (
    <div ref={setNodeRef} className={isOver ? 'rounded-xl bg-selected ring-1 ring-accent' : ''}>
      {children}
    </div>
  );
}

interface FolderMenuState {
  folder: Folder;
  x: number;
  y: number;
}
interface ChatMenuState {
  session: SessionSummary;
  x: number;
  y: number;
}

export function SessionSidebar({
  hidden = false,
  onShow,
  sessions,
  activeSessionId,
  pendingIds,
  creating,
  loading,
  onNewChat,
  onHide,
  onTogglePin,
  onToggleCronPin,
  onAssignFolder,
  onRenameSession,
  onCreateFolder,
  onRenameFolder,
  onMoveFolder,
  onReorderFolders,
  onDeleteFolder,
  onNewChatInFolder,
}: {
  hidden?: boolean;
  onShow: () => void;
  sessions: SessionSummary[];
  activeSessionId: string | null | undefined;
  pendingIds: ReadonlySet<string>;
  creating: boolean;
  loading: boolean;
  onNewChat: () => void;
  onHide: (id: string) => void;
  onTogglePin: (id: string, pinned: boolean) => void;
  /** Pin/unpin a cron GROUP — keyed by the JOB id, not a session: the bit lives
   *  on the job (`PUT /v1/cron/{id}/pin`), since the group is a view over its
   *  fires. See `docs/cron-groups.md`. */
  onToggleCronPin: (jobId: string, pinned: boolean) => void;
  onAssignFolder: (id: string, folderId: string | null) => void;
  /** Rename a conversation. `title` is already trimmed and non-empty. */
  onRenameSession: (id: string, title: string) => void;
  onCreateFolder: (name: string, parentId?: string) => void;
  onRenameFolder: (id: string, name: string) => void;
  onMoveFolder: (id: string, parentId: string | null) => void;
  onReorderFolders: (parentId: string | null, orderedIds: string[]) => void;
  onDeleteFolder: (id: string) => void;
  onNewChatInFolder: (folderId: string) => void;
}) {
  const queueCounts = useQueueCounts();
  const { folders, expanded } = useFolders();
  const { toggleExpansion, ensureExpanded } = useFolderStore();
  const navigate = useNavigate();

  // Sidebar-local: nothing above needs to know the sidebar is in search mode,
  // and the tree's state survives untouched underneath it.
  const [search, setSearch] = useState('');
  const searching = search.trim().length > 0;

  const folderById = useMemo(() => {
    const m = new Map<string, Folder>();
    for (const f of folders) m.set(f.id, f);
    return m;
  }, [folders]);

  const reachableFolderIds = useMemo(() => {
    const topLevel = new Set<string>();
    for (const f of folders) {
      if (f.parent_id === undefined) topLevel.add(f.id);
    }
    const reachable = new Set<string>(topLevel);
    for (const f of folders) {
      if (f.parent_id !== undefined && topLevel.has(f.parent_id)) reachable.add(f.id);
    }
    return reachable;
  }, [folders]);

  const { recent, pinned, cronGroups, chatsByFolder, ungroupedFires } = useMemo(
    () => bucketSessions(sessions, reachableFolderIds),
    [sessions, reachableFolderIds],
  );

  // Children of each parent, sorted by position ascending. `null` parent key
  // holds the top-level folders.
  const childFolders = useMemo(() => {
    const m = new Map<string | null, Folder[]>();
    for (const f of folders) {
      const key = f.parent_id ?? null;
      const arr = m.get(key) ?? [];
      arr.push(f);
      m.set(key, arr);
    }
    for (const arr of m.values()) arr.sort((a, b) => a.position - b.position);
    return m;
  }, [folders]);

  const topLevelFolders = childFolders.get(null) ?? [];
  const folderHasChildren = useCallback(
    (id: string) => (childFolders.get(id)?.length ?? 0) > 0,
    [childFolders],
  );

  const { view, select, nav, filter, setFilter, page } = useSidebarView(searching);
  const { ordered, reorder } = usePinOrder(pinned);
  const title = view === 'folders' ? 'Folders' : 'Scheduled';
  const searchInput = useRef<HTMLInputElement>(null);
  const focusOnShow = useRef(false);
  function selectSearch() {
    searchInput.current?.focus();
    searchInput.current?.select();
  }

  useLayoutEffect(() => {
    if (!hidden && focusOnShow.current) {
      focusOnShow.current = false;
      selectSearch();
    }
  }, [hidden]);

  useEffect(() => {
    function focusSearch(e: KeyboardEvent) {
      if (!(e.metaKey || e.ctrlKey) || e.altKey || e.shiftKey || e.key.toLowerCase() !== 'k'
        || e.defaultPrevented || e.isComposing || document.querySelector('dialog[open]')) return;
      e.preventDefault();
      if (hidden) {
        focusOnShow.current = true;
        onShow();
      } else {
        selectSearch();
      }
    }
    window.addEventListener('keydown', focusSearch);
    return () => window.removeEventListener('keydown', focusSearch);
  }, [hidden, onShow]);

  // ── Inline create / rename state ─────────────────────────────────────────
  // `creatingIn`: undefined = no create open; null = a top-level create;
  // string = a subfolder create under that parent id.
  const [creatingIn, setCreatingIn] = useState<string | null | undefined>(undefined);
  const [renamingId, setRenamingId] = useState<string | null>(null);
  const [renameDraft, setRenameDraft] = useState('');

  const startRename = useCallback((f: Folder) => {
    setRenamingId(f.id);
    setRenameDraft(f.name);
  }, []);
  const commitRename = useCallback(() => {
    // Fire the PATCH from the handler body, not inside a state updater — React
    // StrictMode double-invokes updaters in dev, which would send it twice. The
    // updater is reserved for clearing the renaming state.
    if (renamingId !== null) {
      const name = renameDraft.trim();
      const cur = folderById.get(renamingId);
      if (name.length > 0 && cur && name !== cur.name) onRenameFolder(renamingId, name);
    }
    setRenamingId(null);
  }, [renamingId, renameDraft, folderById, onRenameFolder]);
  const cancelRename = useCallback(() => setRenamingId(null), []);

  // Conversation rename, mirroring the folder trio above. The rules live in
  // `renameTitle.ts` so the cap and the "unchanged commits nothing" case are
  // testable without mounting the sidebar.
  const [renamingChatId, setRenamingChatId] = useState<string | null>(null);
  const [chatRenameDraft, setChatRenameDraft] = useState('');
  const [chatRenameSeed, setChatRenameSeed] = useState('');

  const startChatRename = useCallback((session: SessionSummary) => {
    const seed = seedTitleDraft(session);
    setRenamingChatId(session.session_id);
    setChatRenameDraft(seed);
    setChatRenameSeed(seed);
  }, []);
  const commitChatRename = useCallback(() => {
    if (renamingChatId !== null) {
      const title = titleToCommit(chatRenameDraft, chatRenameSeed);
      if (title !== null) onRenameSession(renamingChatId, title);
    }
    setRenamingChatId(null);
  }, [renamingChatId, chatRenameDraft, chatRenameSeed, onRenameSession]);
  const cancelChatRename = useCallback(() => setRenamingChatId(null), []);

  // ── Context menu state ───────────────────────────────────────────────────
  const [folderMenu, setFolderMenu] = useState<FolderMenuState | null>(null);
  const [chatMenu, setChatMenu] = useState<ChatMenuState | null>(null);

  const openFolderMenu = useCallback((folder: Folder, x: number, y: number) => {
    setChatMenu(null);
    setFolderMenu({ folder, x, y });
  }, []);
  const openChatMenu = useCallback((session: SessionSummary, x: number, y: number) => {
    setFolderMenu(null);
    setChatMenu({ session, x, y });
  }, []);

  // ── Drag & drop ──────────────────────────────────────────────────────────
  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { distance: 4 } }),
    useSensor(KeyboardSensor, { coordinateGetter: sortableKeyboardCoordinates }),
  );
  const [dragging, setDragging] = useState<DragKind>(null);

  const onDragStart = useCallback((e: DragStartEvent) => {
    setDragging(parseDragId(String(e.active.id)));
  }, []);

  const onDragEnd = useCallback(
    (event: DragEndEvent) => {
      setDragging(null);
      const { active, over } = event;
      if (!over) return;
      const src = parseDragId(String(active.id));
      const overRaw = String(over.id);
      if (!src) return;

      // ── Dragging a CHAT ──
      if (src.kind === 'chat') {
        if (overRaw === UNCATEGORIZED_DROP_ID) {
          onAssignFolder(src.id, null);
          return;
        }
        const overParsed = parseDragId(overRaw);
        if (overParsed?.kind === 'folder') {
          onAssignFolder(src.id, overParsed.id);
        }
        if (overParsed?.kind === 'chat') reorder(src.id, overParsed.id);
        return;
      }

      // ── Dragging a FOLDER ──
      const dragged = folderById.get(src.id);
      if (!dragged) return;

      // Promote to top-level.
      if (overRaw === UNCATEGORIZED_DROP_ID) {
        if (dragged.parent_id != null) onMoveFolder(src.id, null);
        return;
      }

      const overParsed = parseDragId(overRaw);
      if (overParsed?.kind !== 'folder') return;
      const target = folderById.get(overParsed.id);
      if (!target || target.id === dragged.id) return;

      const sameParent = (dragged.parent_id ?? null) === (target.parent_id ?? null);
      if (sameParent) {
        // Reorder within the sibling group.
        const parentId = dragged.parent_id ?? null;
        const siblings = (childFolders.get(parentId) ?? []).map((f) => f.id);
        const oldIndex = siblings.indexOf(dragged.id);
        const newIndex = siblings.indexOf(target.id);
        if (oldIndex < 0 || newIndex < 0 || oldIndex === newIndex) return;
        onReorderFolders(parentId, arrayMove(siblings, oldIndex, newIndex));
        return;
      }

      // Nest under `target`. Validity (client-side; server is final arbiter):
      //  - reject if target is itself nested (would exceed depth 2),
      //  - reject if the dragged folder already has children,
      //  - reject if target is a descendant (self-drop covered above).
      if (target.parent_id != null) return;
      if (folderHasChildren(dragged.id)) return;
      onMoveFolder(dragged.id, target.id);
    },
    [folderById, childFolders, folderHasChildren, onAssignFolder, onMoveFolder, onReorderFolders, reorder],
  );

  // ── Render helpers ───────────────────────────────────────────────────────
  const renderChatRow = useCallback(
    (s: SessionSummary, depth: number) => (
      <SessionRow
        key={s.session_id}
        reorderable={view === 'recent' && s.pinned}
        session={s}
        active={s.session_id === activeSessionId}
        hasPending={pendingIds.has(s.session_id)}
        unreadCount={s.unread}
        queueCount={queueCounts.get(s.session_id) ?? 0}
        depth={depth}
        onHide={onHide}
        onTogglePin={onTogglePin}
        onContextMenu={openChatMenu}
        renaming={renamingChatId === s.session_id}
        renameDraft={chatRenameDraft}
        onRenameDraft={setChatRenameDraft}
        onRenameCommit={commitChatRename}
        onRenameCancel={cancelChatRename}
      />
    ),
    [
      view,
      activeSessionId,
      pendingIds,
      queueCounts,
      onHide,
      onTogglePin,
      openChatMenu,
      renamingChatId,
      chatRenameDraft,
      commitChatRename,
      cancelChatRename,
    ],
  );

  const term = filter.trim().toLowerCase();
  const sortedFolders = useMemo(() => (childFolders.get(null) ?? []).flatMap(
    f => [f, ...(childFolders.get(f.id) ?? [])],
  ), [childFolders]);
  const scheduled = useMemo(() => cronGroups.flatMap(g => g.sessions).concat(ungroupedFires), [cronGroups, ungroupedFires]);
  const filed = useMemo(() => [...chatsByFolder.values()].flat(), [chatsByFolder]);
  const [foldedMatches, setFoldedMatches] = useState(new Set<string>());
  const matches = useMemo(() => {
    const results = new Map<string, SessionSummary[]>();
    if (term) {
      for (const folder of sortedFolders) {
        const rows = chatsByFolder.get(folder.id) ?? [];
        const hits = folder.name.toLowerCase().includes(term) ? rows : filterChats(rows, term);
        if (hits === rows || hits.length > 0) results.set(folder.id, hits);
      }
    }
    return results;
  }, [term, sortedFolders, chatsByFolder]);
  const visibleFolders = term ? sortedFolders.filter(f => matches.has(f.id)) : topLevelFolders;
  const renderFolderSubtree = (folder: Folder, depth: number): ReactNode => {
    const folderCollapsed = term ? foldedMatches.has(folder.id) : !expanded.has(folder.id);
    const directChats = matches.get(folder.id) ?? chatsByFolder.get(folder.id) ?? [];
    const children = depth + 1 < MAX_DEPTH && !term ? (childFolders.get(folder.id) ?? []) : [];
    return (
      <div key={folder.id}>
        <FolderHeader
          folder={folder}
          depth={depth}
          collapsed={folderCollapsed}
          onNewChat={() => onNewChatInFolder(folder.id)}
          renaming={renamingId === folder.id}
          renameDraft={renameDraft}
          onRenameDraft={setRenameDraft}
          onRenameCommit={commitRename}
          onRenameCancel={cancelRename}
          onToggle={() => {
            if (!term) return toggleExpansion(folder.id);
            setFoldedMatches(prev => {
              const next = new Set(prev);
              if (!next.delete(folder.id)) next.add(folder.id);
              return next;
            });
          }}
          onContextMenu={openFolderMenu}
        >
          <Activity sessions={directChats} pendingIds={pendingIds} />
        </FolderHeader>
        {!folderCollapsed && children.map(child => renderFolderSubtree(child, depth + 1))}
        {!folderCollapsed && (directChats.length > 0 || children.length === 0)
          && renderChats(directChats, `folder:${folder.id}`, depth + 1)}
        {creatingIn === folder.id && (
          <NewFolderRow
            depth={depth + 1}
            onCommit={(name) => {
              onCreateFolder(name, folder.id);
              setCreatingIn(undefined);
            }}
            onCancel={() => setCreatingIn(undefined)}
          />
        )}
      </div>
    );
  };

  function renderChats(rows: SessionSummary[], groupKey?: string, depth = 0) {
    const { items, remaining, more } = page(rows, groupKey);
    const today = new Date();
    let previous = '';
    return (
      <>
        {items.length === 0 && (
          <div className="py-6 text-sm text-center text-ink-soft">
            {term ? 'No matches.' : 'No conversations yet.'}
          </div>
        )}
        {items.map(s => {
          const label = view === 'recent' ? dayLabel(s.last_active, today) : '';
          const heading = label !== previous;
          previous = label;
          return (
            <Fragment key={s.session_id}>
              {heading && <SectionLabel>{label}</SectionLabel>}
              {renderChatRow(s, depth)}
            </Fragment>
          );
        })}
        {remaining > 0 && (
          <button type="button" onClick={more}
            className="w-full py-2 text-xs font-medium text-accent rounded-xl hover:bg-hover">
            Show more ({remaining} remaining)
          </button>
        )}
      </>
    );
  }

  function renderView() {
    if (view === 'recent') {
      return (
        <>
          <div className="sticky -top-2 z-10 bg-canvas pt-2 -mt-2 pb-2 mb-2 border-b border-line">
            <ViewLink name="Folders" icon={<RiFolder3Line />} onOpen={() => select('folders')}>
              <Activity sessions={filed} count={sortedFolders.length} pendingIds={pendingIds} />
            </ViewLink>
            <ViewLink name="Scheduled" icon={<RiTimeLine />} onOpen={() => select('scheduled')}>
              <Activity sessions={scheduled} count={cronGroups.length + ungroupedFires.length} pendingIds={pendingIds} />
            </ViewLink>
          </div>
          {ordered.length > 0 && (
            <section aria-label="Pinned" className="border-b border-line mb-2 pb-2">
              <h2 className="px-2 py-1 text-sm font-medium text-ink">Pinned</h2>
              <div className="max-h-[28vh] overflow-y-auto">{ordered.map(s => renderChatRow(s, 0))}</div>
            </section>
          )}
          {(recent.length > 0 || ordered.length === 0) && (
            <>
              <h2 className="px-2 pt-1 text-sm font-medium text-ink">Recent</h2>
              {renderChats(recent)}
            </>
          )}
        </>
      );
    }
    if (view === 'folders') {
      return (
        <SortableContext items={sortedFolders.map(f => FOLDER_PREFIX + f.id)} strategy={verticalListSortingStrategy}>
          {creatingIn === null && (
            <NewFolderRow
              depth={0}
              onCommit={(name) => {
                onCreateFolder(name);
                setCreatingIn(undefined);
              }}
              onCancel={() => setCreatingIn(undefined)}
            />
          )}
          {visibleFolders.length === 0 && creatingIn !== null && (
            <div className="text-center py-4 text-sm text-ink-soft">
              {term ? 'No matches.' : 'No folders yet.'}
            </div>
          )}
          {visibleFolders.map(f => renderFolderSubtree(f, 0))}
          {dragging?.kind === 'folder' && (
            <DropTarget id={UNCATEGORIZED_DROP_ID}>
              <div className="px-2 py-2 text-sm text-ink-soft">Move to top level</div>
            </DropTarget>
          )}
        </SortableContext>
      );
    }
    if (scheduled.length === 0) {
      return <div className="text-center py-6 text-sm text-ink-soft">No scheduled conversations.</div>;
    }
    return (
      <>
        {cronGroups.map(group => {
          const key = cronCollapseKey(group.jobId);
          const groupCollapsed = !expanded.has(key);
          return (
            <div key={key}>
              <CronGroupHeader
                group={group}
                collapsed={groupCollapsed}
                unread={cronGroupUnread(group)}
                onToggle={() => toggleExpansion(key)}
                onTogglePin={onToggleCronPin}
              />
              {!groupCollapsed && renderChats(group.sessions, key, 1)}
            </div>
          );
        })}
        {ungroupedFires.length > 0 && renderChats(ungroupedFires)}
      </>
    );
  }

  const draggingSession =
    dragging?.kind === 'chat'
      ? sessions.find((s) => s.session_id === dragging.id)
      : undefined;
  const draggingFolder =
    dragging?.kind === 'folder' ? folderById.get(dragging.id) : undefined;

  return (
    <aside
      id="conversation-sidebar"
      hidden={hidden}
      className="relative w-[clamp(232px,19vw,272px)] border-r border-line flex flex-col bg-canvas shrink-0"
    >
      <div className="px-3 pt-3 pb-1 flex flex-col gap-2">
        <button
          type="button"
          onClick={() => { select('recent'); setSearch(''); onNewChat(); }}
          disabled={creating}
          className="w-full flex items-center justify-center gap-2 px-3 h-[38px] bg-surface text-ink border border-line rounded-xl text-sm hover:bg-hover disabled:opacity-50 disabled:cursor-not-allowed transition-colors"
        >
          <RiAddLine className="text-lg" />
          New chat
        </button>
        <div className="relative">
          <RiSearchLine className="absolute left-3 top-1/2 -translate-y-1/2 text-ink-soft pointer-events-none" />
          {/* `type="text"`, not `"search"`: webkit paints its own clear button
              inside a search input, which would sit next to ours. The native one
              can't be styled to match and doesn't fire our Escape handling. */}
          <input
            type="text"
            ref={searchInput}
            aria-keyshortcuts="Control+k Meta+k"
            value={search}
            onChange={(e) => setSearch(e.target.value)}
            onKeyDown={(e) => {
              if (e.nativeEvent.isComposing) return;
              if (e.key === 'Escape') setSearch('');
              if (searching && (e.key === 'ArrowDown' || e.key === 'Enter')) {
                const result = nav.current?.querySelector('button');
                if (!result) return;
                e.preventDefault();
                if (e.key === 'Enter') result.click();
                else result.focus();
              }
            }}
            title="Search conversations (Ctrl/⌘ K)"
            placeholder="Search conversations"
            aria-label="Search titles and messages"
            className="w-full pl-9 pr-7 h-9 bg-hover border border-transparent rounded-xl text-[13px] placeholder:text-ink-soft focus:outline-none focus:bg-surface focus:border-accent"
          />
          {search.length > 0 ? (
            <button
              type="button"
              onClick={() => setSearch('')}
              aria-label="Clear search"
              className="absolute right-1.5 top-1/2 -translate-y-1/2 text-ink-soft hover:text-ink cursor-pointer"
            >
              <RiCloseLine />
            </button>
          ) : null}
        </div>
      </div>
      {!searching && view !== 'recent' && (
        <div className="px-3 pt-2">
          <div className="flex items-center gap-2 mb-2">
            <button type="button" onClick={() => select('recent')}
              aria-label={`Back to recent from ${title}`}
              className="flex flex-1 items-center gap-2 p-1.5 rounded-lg text-sm font-medium text-ink hover:bg-hover">
              <RiArrowLeftLine className="text-ink-soft" aria-hidden />
              {title}
            </button>
            {view === 'folders' && (
              <button type="button" title="New folder" aria-label="New folder"
                className="p-1 rounded-lg hover:bg-hover text-ink-soft"
                onClick={() => { setFilter(''); setCreatingIn(null); }}>
                <RiFolderAddLine />
              </button>
            )}
          </div>
          {view !== 'scheduled' && (
            <input type="search" value={filter}
              placeholder="Filter folders and chats"
              aria-label="Filter folders and chats"
              onChange={e => { setFoldedMatches(new Set()); setFilter(e.target.value); }}
              onKeyDown={e => { if (e.key === 'Escape') setFilter(''); }}
              className="w-full h-8 bg-surface rounded-lg border border-line px-2.5 text-[13px] focus:outline-none focus:border-accent" />
          )}
        </div>
      )}
      <DndContext
        sensors={sensors}
        collisionDetection={args => args.pointerCoordinates ? pointerWithin(args) : closestCenter(args)}
        onDragStart={onDragStart}
        onDragEnd={onDragEnd}
        onDragCancel={() => setDragging(null)}
      >
        {draggingSession && draggingSession.cron_job_id === undefined && (
          <div className="absolute top-3 left-full z-40 w-56 max-h-[90%] overflow-auto rounded-xl border border-line bg-surface p-2 shadow-panel">
            <SectionLabel>Move to folder</SectionLabel>
            <DropTarget id={UNCATEGORIZED_DROP_ID}>
              <div className="px-2 py-1.5 text-sm">Remove from folder</div>
            </DropTarget>
            {sortedFolders.map(f => (
              <DropTarget key={f.id} id={MOVE_TARGET_PREFIX + f.id}>
                <div className={`py-1.5 text-sm truncate ${f.parent_id !== undefined ? 'pl-6' : 'pl-2'}`}>{f.name}</div>
              </DropTarget>
            ))}
          </div>
        )}
        <nav ref={nav} className={`flex-1 min-h-0 overflow-auto px-2 py-2 ${searching ? 'space-y-1' : ''}`}
          onKeyDown={e => {
            if (!searching || e.nativeEvent.isComposing) return;
            if (e.key === 'Escape') {
              setSearch('');
              searchInput.current?.focus();
            }
            if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return;
            e.preventDefault();
            const buttons = Array.from(e.currentTarget.querySelectorAll('button'));
            const index = buttons.findIndex(b => b === e.target);
            if (e.key === 'ArrowUp' && index === 0) searchInput.current?.focus();
            else buttons[index + (e.key === 'ArrowDown' ? 1 : -1)]?.focus();
          }}>
          {searching ? (
            <SearchPanel
              query={search}
              activeSessionId={activeSessionId}
              onOpen={(id, ordinal) => navigate(searchOpenHref(id, ordinal, search))}
            />
          ) : loading ? (
            <div className="flex justify-center py-6 text-ink-soft">
              <RiLoader4Line className="text-2xl animate-spin" />
            </div>
          ) : renderView()}
        </nav>
        <DragOverlay>
          {draggingSession ? (
            <ChatDragPreview session={draggingSession} />
          ) : draggingFolder ? (
            <div className="flex items-center gap-1.5 px-2 py-1 rounded-md border border-line bg-surface shadow-card w-[220px]">
              <RiFolder3Line className="text-base text-ink-soft shrink-0" aria-hidden />
              <span className="text-xs font-medium truncate">
                {draggingFolder.name}
              </span>
            </div>
          ) : null}
        </DragOverlay>
      </DndContext>

      {folderMenu ? (
        <FolderContextMenu
          x={folderMenu.x}
          y={folderMenu.y}
          canAddSubfolder={folderMenu.folder.parent_id == null}
          onRename={() => startRename(folderMenu.folder)}
          onNewChatHere={() => onNewChatInFolder(folderMenu.folder.id)}
          onNewSubfolder={() => {
            setCreatingIn(folderMenu.folder.id);
            ensureExpanded(folderMenu.folder.id);
          }}
          onDelete={() => onDeleteFolder(folderMenu.folder.id)}
          onClose={() => setFolderMenu(null)}
        />
      ) : null}

      {chatMenu ? (
        <ChatContextMenu
          x={chatMenu.x}
          y={chatMenu.y}
          pinned={chatMenu.session.pinned}
          // A cron fire groups by its job and ignores `folder_id`, so filing it
          // would be a no-op the user can't see. Hide the submenu entirely
          // rather than offer a move that never lands.
          canMoveToFolder={chatMenu.session.cron_job_id === undefined}
          folders={folders}
          onMoveToFolder={(folderId) => onAssignFolder(chatMenu.session.session_id, folderId)}
          onRename={() => startChatRename(chatMenu.session)}
          onTogglePin={() => onTogglePin(chatMenu.session.session_id, !chatMenu.session.pinned)}
          onHide={() => onHide(chatMenu.session.session_id)}
          onClose={() => setChatMenu(null)}
        />
      ) : null}
    </aside>
  );
}
