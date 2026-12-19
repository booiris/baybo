import { useRef } from 'react';
import { RiAddLine, RiSubtractLine } from 'react-icons/ri';
import { FULL_VIEW, MAX_ZOOM, pan, timelineTicks, zoomAtCenter } from './traceTimeline';
import type { Viewport } from './traceTimeline';

interface ViewControls {
  view: Viewport;
  onChange: (view: Viewport) => void;
}

export function TimelineControls({
  view,
  onChange,
  session,
  onScope,
}: ViewControls & {
  session: boolean;
  onScope: (session: boolean) => void;
}) {
  const button =
    'rounded-md h-6 px-1.5 hover:bg-hover disabled:opacity-40 aria-pressed:text-accent aria-pressed:bg-selected';
  const limit = 1 - 1 / view.zoom;
  return (
    <div className="flex gap-1 items-center text-xs text-ink-soft font-medium">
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
              onChange(FULL_VIEW);
            }
          }}
        >
          {scope}
        </button>
      ))}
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
        {view.zoom}×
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
          step={1 / (view.zoom * 32)}
          className="w-20 h-1 ml-1 accent-accent"
          value={view.start}
          onChange={(event) => onChange(pan(view.zoom, event.target.valueAsNumber))}
        />
      )}
    </div>
  );
}

export function TimelineRuler({ duration, view, onChange }: ViewControls & { duration: number }) {
  const drag = useRef<{ x: number; start: number } | null>(null);
  const ticks = timelineTicks(duration, view);
  return (
    <div className="flex items-center justify-between pl-8 pr-2 h-7 text-[11px] text-ink-soft bg-canvas border-y border-line">
      <span>Operation</span>
      <div className="trace-timing">
        <div
          className={
            'trace-time-ruler relative h-6 select-none tabular-nums ' +
            (view.zoom > 1 ? 'cursor-grab active:cursor-grabbing touch-none' : '')
          }
          data-long={ticks.some((tick) => tick.length > 6) || undefined}
          title={view.zoom > 1 ? 'Drag to pan' : 'Zoom in to pan'}
          onPointerDown={(event) => {
            if (view.zoom === 1 || event.button !== 0) return;
            event.currentTarget.setPointerCapture(event.pointerId);
            drag.current = { x: event.clientX, start: view.start };
          }}
          onPointerMove={(event) => {
            if (!drag.current || !event.currentTarget.hasPointerCapture(event.pointerId)) return;
            const dx = event.clientX - drag.current.x;
            onChange(pan(view.zoom, drag.current.start - dx / (event.currentTarget.clientWidth * view.zoom)));
          }}
          onLostPointerCapture={() => {
            drag.current = null;
          }}
        >
          {ticks.map((tick, i) => (
            <span key={i} style={{ left: `${(i / (ticks.length - 1)) * 100}%` }}>{tick}</span>
          ))}
        </div>
        <span className="text-right">Duration</span>
      </div>
    </div>
  );
}
