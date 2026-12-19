import { useRef } from 'react';
import { RiAddLine, RiSubtractLine } from 'react-icons/ri';
import { formatDuration } from './traceFormat';
import { FULL_VIEW, MAX_ZOOM, pan, zoomAtCenter } from './traceTimeline';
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
      <input
        type="range"
        aria-label="Pan timeline"
        min={0}
        max={limit}
        step={1 / (view.zoom * 32)}
        className="flex-1 min-w-0 h-1 ml-1 accent-accent disabled:opacity-40"
        value={view.start}
        disabled={limit === 0}
        onChange={(event) => onChange(pan(view.zoom, event.target.valueAsNumber))}
      />
    </div>
  );
}

export function TimelineRuler({ duration, view, onChange }: ViewControls & { duration: number }) {
  const drag = useRef<{ x: number; start: number } | null>(null);
  const label = (n: number) => {
    const ms = duration * n;
    if (view.zoom === 1 || duration / view.zoom >= 1000) return formatDuration(Math.round(ms));
    return ms < 1000 ? ms.toFixed(1) + ' ms' : (ms / 1000).toFixed(3) + ' s';
  };
  return (
    <div className="flex justify-end pr-2 text-[10px] font-mono text-ink-soft">
      <div className="trace-timing pr-[60px]">
        <div
          className={
            'flex justify-between items-center h-6 select-none border-b border-line ' +
            (view.zoom > 1 ? 'cursor-grab active:cursor-grabbing touch-none' : '')
          }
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
          <span>{view.start === 0 ? '0' : label(view.start)}</span>
          <span>{label(view.start + 1 / view.zoom)}</span>
        </div>
      </div>
    </div>
  );
}
