import { useMemo, useLayoutEffect, useRef, useState } from 'react';
import type { SessionSummary } from './types';

export type SidebarView = 'recent' | 'folders' | 'scheduled';
const PAGE_SIZE = 30;
const PIN_ORDER_KEY = 'baybo.chat.pinOrder';

export function useSidebarView(searching: boolean) {
  const [view, select] = useState<SidebarView>('recent');
  const [filter, setQuery] = useState('');
  const [limits, setLimits] = useState<Record<string, number>>({});
  const nav = useRef<HTMLElement>(null);
  const offsets = useRef(new Map<SidebarView, number>());
  const scrollKey = searching ? null : view;

  useLayoutEffect(() => {
    const node = nav.current;
    if (!node) return;
    node.scrollTop = scrollKey !== null ? offsets.current.get(scrollKey) ?? 0 : 0;
    if (scrollKey === null) return;
    const save = () => offsets.current.set(scrollKey, node.scrollTop);
    node.addEventListener('scroll', save);
    return () => node.removeEventListener('scroll', save);
  }, [scrollKey, filter]);

  function setFilter(value: string) {
    offsets.current.delete('folders');
    setQuery(value);
    setLimits(prev => Object.fromEntries(Object.entries(prev).filter(([key]) => !key.startsWith('folder:'))));
  }

  function page(rows: SessionSummary[], key: string = view) {
    const limit = limits[key] ?? PAGE_SIZE;
    return {
      items: rows.slice(0, limit),
      remaining: Math.max(0, rows.length - limit),
      more: () => setLimits(prev => ({ ...prev, [key]: limit + PAGE_SIZE })),
    };
  }

  return { view, select, nav, filter: view === 'folders' ? filter : '', setFilter, page };
}

export function filterChats(rows: SessionSummary[], query: string) {
  const term = query.trim().toLowerCase();
  if (!term) return rows;
  return rows.filter(s => (s.title ?? '').toLowerCase().includes(term) || (s.last_user_text ?? '').toLowerCase().includes(term));
}

export function dayLabel(iso: string, today: Date) {
  const day = new Date(iso);
  if (Number.isNaN(day.getTime())) return 'Earlier';
  const start = new Date(today);
  start.setHours(0, 0, 0, 0);
  if (day >= start) return 'Today';
  start.setDate(start.getDate() - 1);
  if (day >= start) return 'Yesterday';
  start.setDate(start.getDate() - 6);
  return day >= start ? 'Previous 7 days' : 'Earlier';
}

function readPinOrder(): string[] {
  try {
    const ids: unknown = JSON.parse(localStorage.getItem(PIN_ORDER_KEY) ?? '[]');
    if (Array.isArray(ids)) return ids.filter((id): id is string => typeof id === 'string');
  } catch { /* Storage can be unavailable. */ }
  return [];
}

export function usePinOrder(pinned: SessionSummary[]) {
  const [order, setOrder] = useState(readPinOrder);
  const ordered = useMemo(() => {
    if (order.length === 0) return pinned;
    const rank = new Map(order.map((id, index) => [id, index]));
    return [...pinned].sort((a, b) =>
      (rank.get(a.session_id) ?? -1) - (rank.get(b.session_id) ?? -1));
  }, [order, pinned]);

  function reorder(from: string, to: string) {
    const ids = ordered.map(s => s.session_id);
    const before = ids.indexOf(from);
    const after = ids.indexOf(to);
    if (before < 0 || after < 0 || before === after) return;
    ids.splice(before, 1);
    ids.splice(after, 0, from);
    setOrder(ids);
    try {
      localStorage.setItem(PIN_ORDER_KEY, JSON.stringify(ids));
    } catch { /* Keep the order for this visit. */ }
  }

  return { ordered, reorder };
}
