import { useCallback, useLayoutEffect, useRef, type ReactNode } from 'react';
import { defaultRangeExtractor, useVirtualizer } from '@tanstack/react-virtual';

export interface TraceBlock {
  key: string;
  turnId?: string;
  selected?: boolean;
  height: number;
  render: () => ReactNode;
}

export const WINDOW_THRESHOLD = 60;
const TURN_WINDOW_THRESHOLD = 12;

export function TraceRows({ rows, onVisible }: {
  rows: TraceBlock[];
  onVisible?: (ids: Set<string>) => void;
}) {
  const content = useRef<HTMLDivElement>(null);
  const selected = rows.findIndex((row) => row.selected === true);
  const windowed = rows.length > WINDOW_THRESHOLD || (onVisible != null && rows.length > TURN_WINDOW_THRESHOLD);
  const list = useVirtualizer({
    count: rows.length,
    enabled: windowed,
    getScrollElement: () => content.current?.parentElement ?? null,
    estimateSize: (index) => rows[index].height,
    getItemKey: useCallback((index: number) => rows[index].key, [rows]),
    overscan: onVisible ? 4 : 8,
    // Keep a deep-linked node mounted for the same DOM scroll anchors used
    // by the overview, turn outline and search, even outside the window.
    rangeExtractor: (range) => {
      const indexes = defaultRangeExtractor(range);
      if (selected >= 0 && !indexes.includes(selected)) {
        if (selected < range.startIndex) indexes.unshift(selected);
        else indexes.push(selected);
      }
      return indexes;
    },
  });
  const selection = selected < 0 ? undefined : rows[selected].key;
  const ready = (list.scrollRect?.height ?? 0) > 0;
  const previous = useRef<string | undefined>(undefined);
  useLayoutEffect(() => {
    if (windowed && !ready) return;
    if (windowed && selection != null && previous.current !== selection) {
      list.scrollToIndex(selected, { align: 'auto' });
    }
    previous.current = selection;
  }, [selection, selected, windowed, ready, list]);

  const mounted = list.getVirtualItems();
  const visible = useRef(new Set<string>());
  useLayoutEffect(() => {
    if (!onVisible) return;
    const next = new Set<string>();
    for (const row of windowed ? mounted.map(item => rows[item.index]) : rows) {
      if (row.turnId != null) next.add(row.turnId);
    }
    if (next.size === visible.current.size && [...next].every(id => visible.current.has(id))) return;
    visible.current = next;
    onVisible(next);
  });

  if (rows.length === 0) return <p className="text-sm text-ink-soft px-4 py-5">No matching trace nodes</p>;
  if (!windowed) return rows.map((row) => <div key={row.key}>{row.render()}</div>);
  return (
    <div className="relative" ref={content} style={{ height: list.getTotalSize() }}>
      {mounted.map((item) => (
        <div
          key={item.key}
          data-index={item.index}
          ref={list.measureElement}
          className="absolute inset-x-0 top-0 flow-root"
          style={{ transform: 'translateY(' + item.start + 'px)' }}
        >
          {rows[item.index].render()}
        </div>
      ))}
    </div>
  );
}
