import { useRef, type PointerEvent } from 'react';
import { formatDuration } from './traceFormat';
import { RiAddLine, RiSubtractLine, RiFocus3Line, RiContractLeftRightLine } from 'react-icons/ri';
import { FULL_VIEW, MAX_ZOOM, MIN_IDLE_MS, axisDuration, pan, timelineTicks, zoomAtCenter, zoomRange } from './traceTimeline';
import type { TimeAxis, Viewport } from './traceTimeline';

interface ViewControls {
  view: Viewport;
  onChange: (view: Viewport) => void;
}

export function TimelineControls({
  view,
  onChange,
  session,
  onScope,
  foldIdle,
  onFoldIdle,
  onFocus,
}: ViewControls & {
  session: boolean;
  foldIdle: boolean;
  onFoldIdle: () => void;
  onFocus?: () => void;
  onScope: (session: boolean) => void;
}) {
  const button =
    'rounded-md h-6 px-1.5 hover:bg-hover disabled:opacity-40 aria-pressed:text-accent aria-pressed:bg-selected';
  const limit = 1 - 1 / view.zoom;
  return (
    <div className="flex flex-wrap justify-end gap-1 items-center text-xs text-ink-soft font-medium">
      {(['Turn', 'Session'] as const).map((scope) => (
        <button
          key={scope}
          title={scope === 'Turn' ? 'Measure each turn separately' : 'Show all turns on one timeline'}
          type="button"
          className={button}
          aria-pressed={session === (scope === 'Session')}
          onClick={() => {
            if (session !== (scope === 'Session')) {
              onScope(scope === 'Session');
            }
          }}
        >
          {scope}
        </button>
      ))}
      {session && (
        <button type="button" aria-label="Fold idle gaps" aria-pressed={foldIdle}
          title={`Fold gaps of at least ${MIN_IDLE_MS / 1000}s between turns`} className={button} onClick={onFoldIdle}>
          <RiContractLeftRightLine className="text-base" />
        </button>
      )}
      <button type="button" aria-label="Fit selection" title="Fit selection"
        disabled={!onFocus} className={button} onClick={onFocus}>
        <RiFocus3Line className="text-base" />
      </button>
      <span className="h-4 border-l border-line mx-1" />
      <button
        type="button"
        className={button}
        aria-label="Zoom out"
        disabled={limit === 0}
        onClick={() => onChange(zoomAtCenter(view, 0.5))}
      >
        <RiSubtractLine />
      </button>
      <button
        type="button"
        className={button + ' min-w-10 tabular-nums'}
        title="Reset zoom"
        onClick={() => onChange(FULL_VIEW)}
      >
        {Number(view.zoom.toFixed(2))}×
      </button>
      <button
        type="button"
        className={button}
        aria-label="Zoom in"
        disabled={view.zoom === MAX_ZOOM}
        onClick={() => onChange(zoomAtCenter(view, 2))}
      >
        <RiAddLine />
      </button>
      {limit > 0 && (
        <input
          type="range"
          aria-label="Pan timeline"
          min={0}
          max={limit}
          step={1 / (view.zoom * 128)}
          className="w-20 h-1 ml-1 accent-accent"
          value={view.start}
          onChange={(event) => onChange(pan(view.zoom, event.target.valueAsNumber))}
        />
      )}
    </div>
  );
}

export function TimelineRuler({ axis, view }: { axis: TimeAxis; view: Viewport }) {
  const ticks = timelineTicks(axis, view);
  const duration = Math.max(1, axisDuration(axis));
  return (
    <div className="flex items-center justify-between pl-8 pr-2 h-7 text-[11px] text-ink-soft bg-canvas border-y border-line">
      <span>Operation</span>
      <div className="trace-timing">
        <div
          className={'trace-time-ruler relative h-6 select-none tabular-nums touch-none ' +
            (view.zoom > 1 ? 'cursor-grab active:cursor-grabbing' : 'cursor-crosshair')}
          data-long={ticks.some((tick) => tick.length > 6) || undefined}
          title={view.zoom > 1 ? 'Drag to pan · Shift-drag to zoom · Double-click to reset' : 'Drag to zoom'}
        >
          {ticks.map((tick, i) => (
            <span key={i} style={{ left: `${(i / (ticks.length - 1)) * 100}%` }}>{tick}</span>
          ))}
          {axis.gaps?.map(gap => {
            const left = (gap.elapsed / duration - view.start) * view.zoom;
            if (left < 0 || left > 1) return null;
            const label = formatDuration(gap.duration) + ' idle time folded';
            return <i key={gap.start} aria-label={label} title={label}
              className="absolute -bottom-1.5 -translate-x-1/2 bg-surface text-accent font-bold leading-none"
              style={{ left: left * 100 + '%' }}>//</i>;
          })}
        </div>
        <span className="text-right">Duration</span>
      </div>
    </div>
  );
}

function track(target: EventTarget) {
  return target instanceof Element ? target.closest<HTMLElement>('.trace-time-grid, .trace-time-ruler') : null;
}

function fraction(x: number, rect: DOMRect) {
  return Math.max(0, Math.min(1, (x - rect.left) / rect.width));
}

// Share one guide across the virtual rows without rendering the tree on pointer moves.
export function useTimelineGestures({ view, onChange }: ViewControls) {
  const drag = useRef<{ rect: DOMRect; x: number; pan: boolean; initial: Viewport } | null>(null);
  const suppressClick = useRef(false);
  function clear(node: HTMLElement) {
    node.style.removeProperty('--trace-guide');
    node.style.removeProperty('--trace-width');
  }
  return {
    onPointerDown(event: PointerEvent<HTMLDivElement>) {
      suppressClick.current = false;
      const target = track(event.target);
      if (!target || event.button !== 0 || !event.isPrimary) return;
      target.setPointerCapture(event.pointerId);
      drag.current = {
        rect: target.getBoundingClientRect(), x: event.clientX, initial: view,
        pan: view.zoom > 1 && !event.shiftKey && target.classList.contains('trace-time-ruler'),
      };
    },
    onPointerMove(event: PointerEvent<HTMLDivElement>) {
      const target = track(event.target);
      const start = drag.current;
      if (!target && !start) return clear(event.currentTarget);
      const rect = start?.rect ?? target!.getBoundingClientRect();
      const to = fraction(event.clientX, rect);
      const from = start && !start.pan ? fraction(start.x, rect) : to;
      const style = event.currentTarget.style;
      style.setProperty('--trace-guide', Math.min(from, to) * 100 + '%');
      style.setProperty('--trace-width', Math.abs(from - to) * 100 + '%');
      if (start?.pan === true) {
        onChange(pan(start.initial.zoom, start.initial.start - (event.clientX - start.x) / (rect.width * start.initial.zoom)));
      }
    },
    onPointerUp(event: PointerEvent<HTMLDivElement>) {
      const start = drag.current;
      if (!start) return;
      if (!start.pan && Math.abs(event.clientX - start.x) >= 4) {
        suppressClick.current = true;
        onChange(zoomRange(start.initial, fraction(start.x, start.rect), fraction(event.clientX, start.rect)));
      }
      drag.current = null;
      clear(event.currentTarget);
    },
    onLostPointerCapture(event: PointerEvent<HTMLDivElement>) {
      drag.current = null;
      clear(event.currentTarget);
    },
    onPointerLeave(event: PointerEvent<HTMLDivElement>) {
      if (!drag.current) clear(event.currentTarget);
    },
    onClickCapture(event: React.MouseEvent) {
      if (suppressClick.current && event.detail > 0) event.stopPropagation();
      suppressClick.current = false;
    },
    onDoubleClick(event: React.MouseEvent) {
      if (track(event.target)) onChange(FULL_VIEW);
    },
  };
}
