import {
  memo, useCallback, useEffect, useId, useLayoutEffect, useMemo, useRef, useState,
  type KeyboardEvent, type RefObject,
} from 'react';
import { RiHistoryLine } from 'react-icons/ri';

import { SearchBox } from '../../components/SearchBox';
import { atBottom } from '../../components/scrollPin';
import { useDismiss } from '../../components/useDismiss';
import type { TranscriptRow } from '../ChatPage';
import { ATTACHMENT_PLACEHOLDER, attachmentName } from './AttachmentList';
import type { HistoryPage } from './historyPages';
import { formatTimestampShort } from './messageTime';
import { messageTickIndices, nearestTick } from './messageTicks';

interface MessagePage {
  page: HistoryPage;
  messages: TranscriptRow[];
}

interface HistoryProps {
  messages: TranscriptRow[];
  before: number | null;
  readPage: (before: number) => Promise<MessagePage>;
  scroller: RefObject<HTMLDivElement | null>;
  onJump: (key: string, pages: HistoryPage[]) => void;
}

const READING_EDGE_PX = 32;
const BOTTOM_TOLERANCE_PX = 1;

interface Tick {
  index: number;
  count: number;
}

function useEarlierMessages(open: boolean, before: number | null, readPage: HistoryProps['readPage']) {
  const [pages, setPages] = useState(() => new Map<number, MessagePage>());
  const [failed, setFailed] = useState<number>();
  // The thread advances independently. Only include the contiguous pages
  // above its current floor, so a scroll-up never lists a message twice.
  const earlier = useMemo(() => {
    const chain: MessagePage[] = [];
    let next = before;
    while (next !== null) {
      const result = pages.get(next);
      if (!result) break;
      chain.push(result);
      next = result.page.hasMore ? result.page.oldestOrdinal : null;
    }
    return { chain, next };
  }, [before, pages]);
  const { next } = earlier;

  useEffect(() => {
    if (!open || next === null || failed === next) return;
    let cancelled = false;
    void readPage(next).then((result) => {
      if (!cancelled) setPages((prev) => new Map(prev).set(next, result));
    }, () => {
      if (!cancelled) setFailed(next);
    });
    return () => { cancelled = true; };
  }, [open, next, failed, readPage]);

  return { ...earlier, failed: failed === next, retry: () => setFailed(undefined) };
}

function useCurrentMessage(scroller: HistoryProps['scroller'], messages: TranscriptRow[]) {
  const [key, setKey] = useState<string>();
  useEffect(() => {
    const box = scroller.current;
    if (!box || messages.length === 0) return;
    const update = () => {
      if (atBottom(box, BOTTOM_TOLERANCE_PX)) {
        setKey(messages.at(-1)?.key);
        return;
      }
      // Find the last prompt at the reading edge, even during a long
      // answer where none of the prompts themselves are visible.
      const edge = box.getBoundingClientRect().top + READING_EDGE_PX;
      let start = 0;
      let end = messages.length;
      while (start < end) {
        const mid = (start + end) >>> 1;
        const row = document.getElementById(messages[mid].key);
        if (row && row.getBoundingClientRect().top <= edge) start = mid + 1;
        else end = mid;
      }
      setKey(messages[Math.max(0, start - 1)].key);
    };
    update();
    box.addEventListener('scroll', update);
    const observer = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(update);
    observer?.observe(box);
    if (box.firstElementChild) observer?.observe(box.firstElementChild);
    return () => {
      box.removeEventListener('scroll', update);
      observer?.disconnect();
    };
  }, [scroller, messages]);
  return key;
}

function entry(row: TranscriptRow, pageCount: number) {
  const files = row.attachments?.map(attachmentName).join(', ');
  const text = row.text.trim().replace(/\s+/g, ' ') || (files ?? '') || ATTACHMENT_PLACEHOLDER;
  return { key: row.key, text, createdAt: row.createdAt, pageCount };
}

export const MessageHistory = memo(function MessageHistory({
  messages, before, readPage, scroller, onJump,
}: HistoryProps) {
  const [mode, setMode] = useState<'closed' | 'preview' | 'open' | Tick>('closed');
  const open = mode !== 'closed';
  const root = useRef<HTMLDivElement>(null);
  const trigger = useRef<HTMLButtonElement>(null);
  const input = useRef<HTMLInputElement>(null);
  const list = useRef<HTMLDivElement>(null);
  const id = useId();
  const [query, setQuery] = useState('');
  const [hoveredTick, setHoveredTick] = useState<Tick | null>(null);
  const close = useCallback(() => {
    setMode('closed');
    setQuery('');
  }, []);
  useDismiss({ open, root, trigger, onDismiss: close });

  const { chain, next, failed, retry } = useEarlierMessages(open, before, readPage);
  const current = useCurrentMessage(scroller, messages);
  const earlier = useMemo(() => chain.slice().reverse().flatMap(({ messages }, i) =>
    messages.map((row) => entry(row, chain.length - i)),
  ), [chain]);
  const entries = useMemo(() =>
    [...earlier, ...messages.map((row) => entry(row, 0))]
      .map((item, i) => ({ ...item, number: i + 1, time: formatTimestampShort(item.createdAt ?? '') })),
  [earlier, messages]);
  const count = entries.length;
  const index = entries.findIndex((row) => row.key === current);
  const activeIndex = index >= 0 ? index : count - 1;
  const active = entries.at(activeIndex)?.key;
  // Reading older pages must not move a tick out from under the pointer.
  const indices = messageTickIndices(count, hoveredTick?.count);
  const targets = indices.map((i) => entries[i]);
  const preview = hoveredTick === null ? undefined : targets.at(hoveredTick.index)?.key;
  const position = hoveredTick?.index ?? nearestTick(indices, activeIndex);
  const filter = query.trim().replace(/\s+/g, ' ').toLowerCase();
  const matches = filter ? entries.filter((item) => item.text.toLowerCase().includes(filter)) : entries;

  useLayoutEffect(() => {
    if (mode === 'open') input.current?.focus({ preventScroll: true });
  }, [mode]);

  useLayoutEffect(() => {
    const box = list.current;
    if (!box) return;
    const row = box.querySelector<HTMLElement>('[aria-current="true"]');
    box.scrollTop = row && !filter ? row.offsetTop - (box.clientHeight - row.offsetHeight) / 2 : 0;
  }, [open, active, filter, earlier]);

  useLayoutEffect(() => {
    if (preview === undefined) return;
    list.current?.querySelector('[data-preview]')?.scrollIntoView({ block: 'nearest' });
  }, [preview, earlier]);

  const select = useCallback((item: ReturnType<typeof entry>) => {
    close();
    trigger.current?.focus({ preventScroll: true });
    onJump(item.key, chain.slice(0, item.pageCount).map(({ page }) => page));
  }, [chain, close, onJump]);

  // A click during the first read names a position in the whole conversation.
  useLayoutEffect(() => {
    if (typeof mode !== 'object' || next !== null) return;
    const target = messageTickIndices(entries.length, mode.count).at(mode.index);
    if (target !== undefined) select(entries[target]);
    else close();
  }, [mode, next, entries, select, close]);

  function navigate(event: KeyboardEvent) {
    if (event.nativeEvent.isComposing || matches.length === 0) return;
    if (event.key === 'Enter' && event.target === input.current) {
      event.preventDefault();
      select(matches[0]);
      return;
    }
    if (event.key !== 'ArrowDown' && event.key !== 'ArrowUp') return;
    event.preventDefault();
    const rows = Array.from(list.current?.querySelectorAll('button') ?? []);
    const from = rows.indexOf(event.target as HTMLButtonElement);
    const to = from < 0
      ? (event.key === 'ArrowDown' ? 0 : rows.length - 1)
      : from + (event.key === 'ArrowDown' ? 1 : -1);
    if (to < 0 || to >= rows.length) input.current?.focus();
    else rows[to].focus();
  }

  if (!open && count === 0 && next === null) return null;
  return (
    <div
      ref={root}
      className="pointer-events-none absolute inset-x-2.5 top-3 bottom-[calc(var(--composer-height,6rem)+2rem)] z-30 flex flex-row-reverse items-center"
      onPointerLeave={() => {
        if (mode === 'preview') close();
      }}
      onBlur={(event) => {
        if (event.relatedTarget && !event.currentTarget.contains(event.relatedTarget)) close();
      }}
    >
      <div
        className="pointer-events-auto flex max-h-full w-6 shrink-0 flex-col items-center rounded-lg text-ink-soft"
        onPointerEnter={(event) => {
          if (event.pointerType === 'mouse' && !open) setMode('preview');
        }}
      >
        <button
          ref={trigger}
          type="button"
          aria-label="Message history"
          aria-expanded={open}
          aria-controls={open ? id : undefined}
          className="flex size-6 shrink-0 items-center justify-center rounded-md text-sm hover:bg-hover hover:text-ink"
          onClick={() => mode === 'open' ? close() : setMode('open')}
        >
          <RiHistoryLine aria-hidden />
        </button>
        {targets.map((item, i) => (
          <button
            key={i}
            type="button"
            tabIndex={-1}
            aria-label={`Jump to message ${item.number}`}
            className="flex h-3 min-h-0 w-full items-center justify-center"
            onPointerEnter={(event) => {
              if (event.pointerType !== 'mouse') return;
              if (!open) setMode('preview');
              setHoveredTick({ index: i, count: targets.length });
            }}
            onPointerLeave={() => setHoveredTick(null)}
            onClick={() => {
              if (next !== null && (i === 0 || i < targets.length - 1)) setMode({ index: i, count: targets.length });
              else select(item);
            }}
          >
            <span className={`h-0.5 rounded-full ${i === position ? 'w-5 bg-black' : 'w-3 bg-ink-soft/50'}`} />
          </button>
        ))}
      </div>
      {open ? (
        <div className="pointer-events-auto flex max-h-full w-80 min-w-0 pr-2">
          <section
            aria-label="Your messages"
            id={id}
            className="flex max-h-[28rem] min-w-0 flex-1 flex-col gap-1 rounded-2xl bg-surface p-2 shadow-panel"
            onKeyDown={navigate}
          >
            <div className="flex shrink-0">
              <SearchBox
                ref={input}
                aria-label="Filter your messages"
                placeholder="Filter your messages"
                className="min-w-0! bg-canvas!"
                value={query}
                onFocus={() => setMode('open')}
                onChange={(event) => setQuery(event.target.value)}
              />
            </div>
            {failed ? (
              <div role="alert" className="px-2 py-1 text-xs text-err">
                Couldn’t load earlier messages.{' '}
                <button type="button" className="underline" onClick={retry}>Retry</button>
              </div>
            ) : next !== null ? (
              <div role="status" className="px-2 py-1 text-xs text-ink-soft">Loading earlier messages…</div>
            ) : null}
            <div ref={list} className="relative min-h-0 overflow-y-auto overscroll-contain">
              {matches.map((item) => (
                <button
                  key={item.key}
                  type="button"
                  aria-current={item.key === active}
                  data-preview={item.key === preview ? '' : undefined}
                  aria-label={`${item.number} ${item.text} ${item.time}`.trim()}
                  onClick={() => select(item)}
                  className="group relative flex h-8 w-full items-center gap-2 rounded-lg px-2 text-left text-[13px] text-ink-soft hover:bg-hover hover:text-ink data-preview:bg-hover data-preview:text-ink focus-visible:bg-hover aria-[current=true]:text-ink"
                >
                  <span className="absolute left-0.5 hidden h-3.5 w-0.5 rounded-full bg-accent group-aria-[current=true]:block" />
                  <span className="min-w-[3ch] text-right text-xs tabular-nums text-ink-soft">{item.number}</span>
                  <span className="min-w-0 flex-1 truncate group-aria-[current=true]:font-semibold" title={item.text}>
                    {item.text}
                  </span>
                  {item.time ? (
                    <time dateTime={item.createdAt} className="shrink-0 text-xs tabular-nums text-ink-soft">
                      {item.time}
                    </time>
                  ) : null}
                </button>
              ))}
              {next === null && matches.length === 0 ? (
                <p role="status" className="py-4 text-center text-sm text-ink-soft">No matching messages</p>
              ) : null}
            </div>
          </section>
        </div>
      ) : null}
    </div>
  );
}, (prev, next) =>
  // Streaming deltas replace the transcript array, but leave the user rows intact.
  prev.before === next.before && prev.readPage === next.readPage &&
  prev.scroller === next.scroller && prev.onJump === next.onJump &&
  prev.messages.length === next.messages.length &&
  prev.messages.every((row, i) => row === next.messages[i]),
);
