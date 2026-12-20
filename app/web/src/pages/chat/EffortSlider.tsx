import { useRef, useState } from 'react';
import { RiCheckLine, RiRestartLine } from 'react-icons/ri';

export function EffortSlider({
  levels, inherited, effort, busy, onChange,
}: {
  levels: string[];
  inherited?: string | null;
  effort: string | null;
  busy: boolean;
  onChange: (value: string | null) => void;
}) {
  const [preview, setPreview] = useState<number | null>(null);
  const dragging = useRef(false);
  const position = preview ?? levels.indexOf(effort ?? inherited ?? '');
  const selected = Math.round(position);
  const following = effort === null && preview === null;
  const value = selected < 0 ? effort ?? 'Auto' : levels[selected];
  const progress = position > 0 ? 100 * position / (levels.length - 1) : 0;
  const motion = preview === null ? 'motion-safe:transition-[left,width] duration-150 ease-out' : '';

  function commit(next: string | null) {
    setPreview(null);
    if (!busy && next !== effort) onChange(next);
  }

  return (
    <div className="shrink-0 border-t border-line mt-1 px-2 pt-1.5 pb-0.5">
      <div className="flex items-center gap-3">
        <span className="w-14 shrink-0 truncate text-[13px] font-medium capitalize text-ink"
          title={`Reasoning effort · ${value}`}>{value}</span>
        {levels.length > 1 ? (
          <div className="relative flex h-8 flex-1 items-center">
            <div className="relative h-4 w-full rounded-full bg-neutral-300" aria-hidden>
              <div className="absolute inset-y-0 inset-x-3">
                {selected >= 0 && (
                  <div className={`absolute -left-3 h-full rounded-l-full bg-neutral-900 ${motion}`}
                    style={{ width: `calc(${progress}% + 12px)` }} />
                )}
                {levels.map((level, i) => (
                  <span key={level} style={{ left: `${100 * i / (levels.length - 1)}%` }}
                    className={`absolute top-1/2 size-1 -translate-x-1/2 -translate-y-1/2 rounded-full
                      ${i < position ? 'bg-white/65' : 'bg-neutral-500'}`} />
                ))}
                {selected >= 0 && (
                  <span style={{ left: `${progress}%` }}
                    className={`absolute top-1/2 size-6 -translate-x-1/2 -translate-y-1/2 rounded-full border border-neutral-500 bg-surface shadow-sm ${motion}`} />
                )}
              </div>
            </div>
            <input
              type="range"
              min={0}
              max={levels.length - 1}
              step="any"
              value={Math.max(0, position)}
              aria-label="Reasoning effort"
              aria-valuetext={value}
              aria-disabled={busy}
              title={`Reasoning effort · ${value}`}
              className="absolute inset-0 h-full w-full appearance-none bg-transparent cursor-pointer touch-none rounded-full focus-visible:outline-2 focus-visible:outline-accent [&::-webkit-slider-thumb]:appearance-none [&::-webkit-slider-thumb]:size-6 [&::-webkit-slider-thumb]:bg-transparent [&::-moz-range-thumb]:size-6 [&::-moz-range-thumb]:border-0 [&::-moz-range-thumb]:opacity-0 [&::-moz-range-track]:bg-transparent"
              onPointerDown={event => {
                if (busy || event.button !== 0) return;
                dragging.current = true;
                event.currentTarget.setPointerCapture(event.pointerId);
              }}
              onChange={event => {
                if (busy) return;
                const next = event.currentTarget.valueAsNumber;
                if (dragging.current) setPreview(next);
                else commit(levels[Math.round(next)]);
              }}
              onPointerUp={event => {
                if (!dragging.current) return;
                dragging.current = false;
                commit(levels[Math.round(event.currentTarget.valueAsNumber)]);
              }}
              onPointerCancel={() => {
                dragging.current = false;
                setPreview(null);
              }}
              onKeyDown={event => {
                const last = levels.length - 1;
                let next: number;
                switch (event.key) {
                  case 'ArrowRight':
                  case 'ArrowUp':
                  case 'PageUp': next = Math.min(last, selected + 1); break;
                  case 'ArrowLeft':
                  case 'ArrowDown':
                  case 'PageDown': next = Math.max(0, selected - 1); break;
                  case 'Home': next = 0; break;
                  case 'End': next = last; break;
                  case 'Enter': event.preventDefault(); return;
                  default: return;
                }
                event.preventDefault();
                if (!dragging.current && next !== selected) commit(levels[next]);
              }}
            />
          </div>
        ) : levels.length === 1 ? (
          <button type="button" disabled={busy} onClick={() => commit(levels[0])}
            className="flex-1 rounded-lg py-1 text-xs text-ink hover:bg-hover">{levels[0]}</button>
        ) : null}
        <button
          type="button"
          disabled={busy}
          aria-pressed={following}
          title={inherited != null ? `Use provider default · ${inherited}` : 'Use provider default'}
          onClick={() => commit(null)}
          className="ml-auto flex items-center gap-1.5 rounded-lg border border-line px-2 py-1 text-xs font-medium text-ink-soft hover:bg-hover hover:text-ink"
        >
          {following ? <RiCheckLine aria-hidden /> : <RiRestartLine aria-hidden />}
          Default
        </button>
      </div>
      {selected < 0 && effort !== null && (
        <p className="text-xs text-ink-soft">{effort} is unavailable for this provider.</p>
      )}
    </div>
  );
}
