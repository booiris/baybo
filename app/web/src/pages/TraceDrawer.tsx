import { useLayoutEffect, useRef, useState } from 'react';
import { Link } from 'react-router-dom';
import { RiArrowDownSLine, RiArrowUpSLine, RiCloseLine, RiExpandDiagonalLine } from 'react-icons/ri';
import { IconButton } from '../components/IconButton';
import { TraceSessionView } from './TraceSessionPage';

interface DrawerProps {
  sessionId: string;
  title: string;
  position: number;
  total: number;
  loading: boolean;
  error: string | null;
  href: string;
  onMove: (direction: -1 | 1) => void;
  onClose: () => void;
}

export function TraceDrawer(props: DrawerProps) {
  const { onMove, onClose } = props;
  const dialog = useRef<HTMLDialogElement>(null);
  useLayoutEffect(() => {
    const element = dialog.current;
    element?.showModal();
    return () => element?.close();
  }, []);

  useLayoutEffect(() => {
    const element = dialog.current;
    if (element && !element.contains(document.activeElement)) element.focus();
  }, [props.sessionId]);

  return (
    <dialog
      ref={dialog}
      aria-label="Trace preview"
      className="trace-drawer m-0 ml-auto h-full max-h-full w-[min(1120px,92vw)] max-w-full bg-surface text-ink shadow-panel backdrop:bg-ink/20"
      onCancel={onClose}
      onClick={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
      onKeyDown={(event) => {
        if (event.defaultPrevented || event.ctrlKey || event.metaKey || event.altKey) return;
        if (
          !(event.target instanceof HTMLElement) ||
          event.target.closest('input, textarea, select, [contenteditable], [role="separator"], [role="slider"]')
        )
          return;
        if (event.key === 'ArrowUp' || event.key === 'ArrowDown') {
          event.preventDefault();
          onMove(event.key === 'ArrowUp' ? -1 : 1);
        }
      }}
    >
      <DrawerContent key={props.sessionId} {...props} />
    </dialog>
  );
}

function DrawerContent({ sessionId, title, position, total, loading, error, href, onMove, onClose }: DrawerProps) {
  const [path, query] = href.split('?');
  const [params, setParams] = useState(() => new URLSearchParams(query));
  const fullHref = params.size === 0 ? path : `${path}?${params}`;
  return (
    <div className="h-full flex flex-col">
      <div className="flex shrink-0 items-center gap-1 border-b border-line px-3 py-2">
        <IconButton aria-label="Close preview" title="Close (Esc)" onClick={onClose}>
          <RiCloseLine />
        </IconButton>
        <IconButton
          aria-label="Previous trace"
          title="Previous (↑)"
          disabled={loading || position <= 1}
          onClick={() => onMove(-1)}
        >
          <RiArrowUpSLine />
        </IconButton>
        <IconButton
          aria-label="Next trace"
          title="Next (↓)"
          disabled={loading || position >= total}
          onClick={() => onMove(1)}
        >
          <RiArrowDownSLine />
        </IconButton>
        <span className="shrink-0 mx-2 text-xs text-ink-soft tabular-nums">
          {position} / {total}
        </span>
        <h2 className="flex-1 truncate border-l border-line pl-4 text-sm font-medium" aria-live="polite">
          {title}
        </h2>
        <Link
          to={fullHref}
          aria-label="Open full trace"
          title="Open full trace"
          className="p-2.5 rounded-lg hover:bg-hover"
        >
          <RiExpandDiagonalLine />
        </Link>
      </div>
      {error != null && (
        <div role="alert" className="px-4 py-2 text-err text-sm">
          {error}
        </div>
      )}
      <div className="flex-1 min-h-0">
        <TraceSessionView embedded sessionId={sessionId} searchParams={params} onSelectionChange={setParams} />
      </div>
    </div>
  );
}
