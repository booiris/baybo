import { useCallback, useRef, useState } from 'react';
import {
  RiArrowDownSLine,
  RiArrowLeftSLine,
  RiArrowRightSLine,
  RiCheckLine,
  RiLoader4Line,
} from 'react-icons/ri';

import { entryModelIds } from '../../api/llm';
import type { components } from '../../api/schema';
import { useDismiss } from '../../components/useDismiss';
import { EffortSlider } from './EffortSlider';
import type { SessionModelPin } from './modelPin';

type CatalogEntry = components['schemas']['LlmModelEntry'];
type Entry = Pick<CatalogEntry, 'name' | 'provider' | 'model' | 'model_list' | 'reasoning_effort'>
  & Partial<Pick<CatalogEntry, 'available_efforts'>>;

export function ModelPicker({
  catalog,
  current,
  busy,
  onSelect,
}: {
  catalog: { items: Entry[]; default_name: string };
  current: SessionModelPin;
  busy: boolean;
  onSelect: (pin: SessionModelPin) => void;
}) {
  const [panel, setPanel] = useState<'closed' | 'entries' | Entry>('closed');
  const root = useRef<HTMLDivElement>(null);
  const trigger = useRef<HTMLButtonElement>(null);
  const open = panel !== 'closed';
  const close = useCallback(() => setPanel('closed'), []);
  useDismiss({ open, root, trigger, onDismiss: close });

  const { items, default_name: defaultName } = catalog;
  if (items.length === 0) return null;

  const activeName = current.llm ?? defaultName;
  const activeEntry = items.find((entry) => entry.name === activeName);
  const levels = activeEntry?.available_efforts ?? [];
  if (current.llm === null && items.length === 1 && entryModelIds(items[0]).length === 1
    && levels.length === 0 && current.reasoning_effort === null) return null;
  const activeModel = current.model ?? activeEntry?.model ?? activeName;
  const label = current.llm === null
    ? `Default · ${activeModel}`
    : activeName === activeModel ? activeModel : `${activeModel} · ${activeName}`;

  function pick(llm: string | null, model: string | null) {
    if (busy) return;
    close();
    trigger.current?.focus();
    if (current.llm === llm && current.model === model) return;
    const target = items.find(entry => entry.name === (llm ?? defaultName));
    const effort = current.reasoning_effort;
    const unsupported = target?.name !== activeName && effort !== null
      && target?.available_efforts?.includes(effort) === false;
    onSelect({ llm, model, reasoning_effort: unsupported ? null : effort });
  }

  return (
    <div ref={root} className="relative min-w-0 max-w-[min(240px,65%)]">
      <button
        ref={trigger}
        type="button"
        aria-expanded={open}
        aria-label={`Model ${label}`}
        onClick={() => setPanel(open ? 'closed' : 'entries')}
        disabled={busy}
        title="Switch the model for this conversation"
        className="flex items-center gap-1.5 px-3 h-8 text-ink-soft rounded-full text-[13px] hover:bg-hover disabled:opacity-50 disabled:cursor-not-allowed max-w-full"
      >
        {busy && <RiLoader4Line className="text-sm animate-spin shrink-0" />}
        <span className="font-medium truncate">{label}</span>
        {current.reasoning_effort !== null && (
          <span className="shrink-0 text-xs text-black">{current.reasoning_effort}</span>
        )}
        <RiArrowDownSLine className="text-sm shrink-0" />
      </button>
      {panel !== 'closed' && (
        <div
          key={panel === 'entries' ? 'entries' : `models-${panel.name}`}
          className="absolute right-0 bottom-full mb-2 z-20 flex flex-col w-[min(380px,calc(100vw-5rem))] max-h-[45vh] bg-surface rounded-2xl shadow-panel p-1 text-[13px]"
        >
          <div className="min-h-0 overflow-y-auto overscroll-contain">
            {panel === 'entries' ? (
              <>
                <Row
                  label={`Default · ${defaultName}`}
                  detail="Follow the global default"
                  selected={current.llm === null}
                  onClick={() => pick(null, null)}
                />
                <div className="my-1 border-t border-line" />
                {items.map((entry) => (
                  <Row
                    key={entry.name}
                    label={entry.name}
                    detail={`${entry.provider} · ${entry.name === activeName ? activeModel : entry.model}`}
                    selected={entry.name === current.llm}
                    next
                    onClick={() => setPanel(entry)}
                  />
                ))}
              </>
            ) : (
              <>
                <button
                  type="button"
                  autoFocus
                  aria-label="Back to providers"
                  onClick={() => {
                    setPanel('entries');
                    trigger.current?.focus();
                  }}
                  className="sticky top-0 flex w-full items-center gap-1 border-b border-line bg-surface px-2 py-2 text-ink-soft hover:bg-hover rounded-t-xl"
                >
                  <RiArrowLeftSLine className="shrink-0 text-base" />
                  <span className="truncate">{panel.name}</span>
                </button>
                {entryModelIds(panel).map((model) => (
                  <Row
                    key={model}
                    label={model}
                    detail={model === panel.model ? 'Entry default' : undefined}
                    selected={panel.name === activeName && model === activeModel}
                    onClick={() => pick(panel.name, model)}
                  />
                ))}
                <div className="my-1 border-t border-line" />
                <Row
                  label="Follow entry default"
                  onClick={() => pick(panel.name, null)}
                />
              </>
            )}
          </div>
          {(panel === 'entries' || panel.name === activeName)
            && (levels.length > 0 || current.reasoning_effort !== null) && (
            <EffortSlider
              levels={levels}
              inherited={activeEntry?.reasoning_effort}
              effort={current.reasoning_effort}
              busy={busy}
              onChange={reasoning_effort => onSelect({ ...current, reasoning_effort })}
            />
          )}
        </div>
      )}
    </div>
  );
}

function Row({
  label,
  detail,
  selected = false,
  next = false,
  onClick,
}: {
  label: string;
  detail?: string;
  selected?: boolean;
  next?: boolean;
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      title={label}
      aria-label={label}
      aria-description={detail}
      aria-current={selected}
      onClick={onClick}
      className={`flex w-full items-center gap-2 px-3 py-2 text-left rounded-xl hover:bg-hover ${selected ? 'bg-selected text-accent' : ''}`}
    >
      <span className="min-w-0 flex-1">
        <span className="block font-medium truncate">{label}</span>
        {detail !== undefined && (
          <span className="block text-[11px] text-ink-soft truncate">{detail}</span>
        )}
      </span>
      {selected && <RiCheckLine className="text-base text-accent shrink-0" />}
      {next && <RiArrowRightSLine className="text-base text-ink-soft shrink-0" />}
    </button>
  );
}
