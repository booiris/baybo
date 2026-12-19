import { useLayoutEffect, useRef, useState, type ReactNode } from 'react';
import { RiLayoutLeftLine, RiLayoutRightLine, RiResetLeftLine } from 'react-icons/ri';
import { IconButton } from '../IconButton';

type Side = 'turns' | 'details';
type Panel = { width?: number; collapsed: boolean };
type Layout = Record<Side, Panel>;

const STORAGE_KEY = 'baybo.trace.layout';
const DEFAULT_LAYOUT: Layout = { turns: { collapsed: true }, details: { collapsed: false } };
const MIN_TREE = 360;
const MIN_TURNS = 156;
const MIN_DETAILS = 300;
const PANELS = {
  turns: { label: 'Turns', icon: RiLayoutLeftLine, min: MIN_TURNS, direction: 1 },
  details: { label: 'Details', icon: RiLayoutRightLine, min: MIN_DETAILS, direction: -1 },
};

function readPanel(value: unknown): Panel {
  if (typeof value !== 'object' || value === null) return { collapsed: false };
  return {
    collapsed: 'collapsed' in value && value.collapsed === true,
    width: 'width' in value && typeof value.width === 'number' && Number.isFinite(value.width)
      ? value.width : undefined,
  };
}

function readLayout(): Layout {
  try {
    const data: unknown = JSON.parse(localStorage.getItem(STORAGE_KEY) ?? 'null');
    if (data !== null && typeof data === 'object' && 'turns' in data && 'details' in data) {
      return { turns: readPanel(data.turns), details: readPanel(data.details) };
    }
  } catch {
    // Storage can be unavailable in private browsing.
  }
  return DEFAULT_LAYOUT;
}

function clamp(width: number, min: number, max: number) {
  return Math.round(Math.max(min, Math.min(width, max)));
}

interface WorkspaceProps {
  header: ReactNode;
  overview: ReactNode;
  turns: ReactNode;
  children: ReactNode;
  details: ReactNode;
}

export function TraceWorkspace({ header, overview, turns, children, details }: WorkspaceProps) {
  const [layout, setLayout] = useState(readLayout);
  const [preview, setPreview] = useState<{ side: Side; width: number } | null>(null);
  const [width, setWidth] = useState(0);
  const body = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const container = body.current;
    if (!container) return;
    const measure = () => setWidth(container.clientWidth);
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(container);
    return () => observer.disconnect();
  }, []);

  function save(next: Layout) {
    setLayout(next);
    try {
      localStorage.setItem(STORAGE_KEY, JSON.stringify(next));
    } catch {
      // Keep the in-memory layout when persistence is blocked.
    }
  }

  const showTurns = turns !== null && !layout.turns.collapsed;
  const showDetails = !layout.details.collapsed;
  const available = width - MIN_TREE;
  const turnsWidth = showTurns
    ? clamp(layout.turns.width ?? Math.min(width * 0.18, 260), MIN_TURNS, available - (showDetails ? MIN_DETAILS : 0))
    : 0;
  const detailsWidth = showDetails
    ? clamp(layout.details.width ?? Math.min(width * (showTurns ? 0.44 : 0.58), 1000), MIN_DETAILS, available - turnsWidth)
    : 0;

  function toggle(side: Side) {
    const panel = layout[side];
    const { label, icon: Icon } = PANELS[side];
    const action = panel.collapsed ? 'Show' : 'Hide';
    return (
      <IconButton
        aria-label={action + ' ' + label}
        title={action + ' ' + label}
        aria-expanded={!panel.collapsed}
        aria-controls={`trace-${side}`}
        onClick={() => save({ ...layout, [side]: { ...panel, collapsed: !panel.collapsed } })}
        className={panel.collapsed ? 'size-8!' : 'size-8! bg-hover text-ink!'}
      >
        <Icon />
      </IconButton>
    );
  }

  function panel(side: Side, content: ReactNode) {
    const left = side === 'turns';
    const initial = left ? turnsWidth : detailsWidth;
    const { min, label } = PANELS[side];
    const max = Math.max(min, available - (left ? detailsWidth : turnsWidth));
    const size = preview?.side === side ? clamp(preview.width, min, max) : initial;
    return (
      <aside
        id={`trace-${side}`}
        aria-label={label}
        hidden={initial === 0}
        className="relative shrink-0 flex flex-col min-h-0 bg-surface"
        style={{ width: size }}
      >
        {left && initial === 0 ? null : content}
        <Divider
          side={side}
          size={size}
          max={max}
          onPreview={(value) => setPreview(value == null ? null : { side, width: value })}
          onCommit={(value) => {
            setPreview(null);
            save({ ...layout, [side]: { collapsed: false, width: value } });
          }}
        />
      </aside>
    );
  }

  return (
    <div className="flex h-full flex-col overflow-hidden bg-surface">
      <header className="flex shrink-0 items-center gap-3 px-4 h-12">
        {header}
        <div className="flex shrink-0 gap-1 pl-3 border-l border-line">
          {turns !== null && toggle('turns')}
          {toggle('details')}
          <IconButton aria-label="Reset layout" title="Reset layout" onClick={() => save(DEFAULT_LAYOUT)}>
            <RiResetLeftLine />
          </IconButton>
        </div>
      </header>
      {overview}
      <div ref={body} className="flex-1 min-h-0 flex overflow-x-auto">
        {turns !== null && panel('turns', turns)}
        <div className="flex flex-1" style={{ minWidth: MIN_TREE }}>{children}</div>
        {panel('details', details)}
      </div>
    </div>
  );
}

interface DividerProps {
  side: Side;
  size: number;
  max: number;
  onPreview: (width: number | null) => void;
  onCommit: (width: number) => void;
}

function Divider({ side, size, max, onPreview, onCommit }: DividerProps) {
  const drag = useRef<{ pointer: number; origin: number; size: number } | null>(null);
  const { direction, label, min } = PANELS[side];

  function draggedSize(x: number) {
    const start = drag.current;
    return start ? clamp(start.size + direction * (x - start.origin), min, max) : size;
  }

  return (
    <div
      role="separator"
      tabIndex={0}
      aria-label={label + ' width'}
      aria-orientation="vertical"
      aria-controls={`trace-${side}`}
      aria-valuemin={min}
      aria-valuemax={max}
      aria-valuenow={size}
      aria-valuetext={`${size} pixels`}
      className={`absolute inset-y-0 z-30 flex w-2 touch-none select-none cursor-col-resize justify-center group ${side === 'turns' ? '-right-1' : '-left-1'}`}
      onPointerDown={(event) => {
        if (event.button !== 0 || !event.isPrimary) return;
        event.currentTarget.setPointerCapture(event.pointerId);
        drag.current = { pointer: event.pointerId, origin: event.clientX, size };
      }}
      onPointerMove={(event) => {
        if (drag.current?.pointer === event.pointerId) onPreview(draggedSize(event.clientX));
      }}
      onPointerUp={(event) => {
        if (drag.current?.pointer !== event.pointerId) return;
        if (drag.current.origin !== event.clientX) onCommit(draggedSize(event.clientX));
        drag.current = null;
        onPreview(null);
      }}
      onLostPointerCapture={() => {
        drag.current = null;
        onPreview(null);
      }}
      onKeyDown={(event) => {
        const step = event.shiftKey ? 48 : 12;
        let next;
        switch (event.key) {
          case 'ArrowLeft': next = size - direction * step; break;
          case 'ArrowRight': next = size + direction * step; break;
          case 'Home': next = min; break;
          case 'End': next = max; break;
          default: return;
        }
        event.preventDefault();
        onCommit(clamp(next, min, max));
      }}
    >
      <div className="w-px bg-line group-hover:bg-accent group-active:bg-accent group-focus-visible:bg-accent" />
    </div>
  );
}
