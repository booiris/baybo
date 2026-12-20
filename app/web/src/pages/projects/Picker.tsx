import { useCallback, useLayoutEffect, useRef, useState, type ReactNode } from 'react';
import { RiArrowDownSLine } from 'react-icons/ri';

import { useDismiss } from '../../components/useDismiss';

export type PickerOption = {
  value: string;
  /// The accessible name, and the rendering when `node` is absent.
  label: string;
  /// What the choice looks like when a word is not enough — a status pill, a
  /// face. The panel is where the operator sees what they are moving the
  /// card *to*, so a status list that spells its columns out in the board's
  /// own pills shows the pipeline rather than describing it.
  node?: ReactNode;
};

/// How tall the panel is allowed to get, and how much room it needs below
/// the trigger before it gives up and opens upward.
const PANEL_MAX_PX = 260;
const PANEL_GAP_PX = 4;

/// A value you can press.
///
/// This was a transparent native `<select>` laid over the value it set. That
/// bought a labelled control for free and cost two things: an OS dropdown in
/// the middle of a hand-drawn rail, and a value that gave no sign it could be
/// pressed at all — the rail read as a table of facts, and three of its lines
/// were secretly controls. Now the value *is* the button, and the panel under
/// it is the board's own.
///
/// Deliberately not `role="listbox"`. The options are ordinary buttons, so Tab
/// and Enter reach them; claiming the listbox role without arrow-key roving
/// would advertise an interaction that is not implemented.
export function Picker({
  label,
  value,
  disabled,
  onPick,
  options,
  ariaLabel,
  triggerClassName = '',
  className = '',
  panelClassName = '',
  title,
  children,
}: {
  label: string;
  /// The whole accessible name, when `label: value` would not be one.
  ///
  /// The default reads the trigger as *the value it holds* — "Status of #3:
  /// Review" — which is right when the trigger wears that value. A trigger
  /// that wears an **action** instead is announced as the object of its own
  /// verb: the stage page's chip says "Move", and the value it holds is the
  /// stage the card is already in, so the default named the one destination
  /// the picker refuses.
  ariaLabel?: string;
  value: string;
  disabled: boolean;
  onPick: (value: string) => void;
  options: PickerOption[];
  /// The trigger's own skin — a status pill, a bordered chip. The caret is
  /// added here, so callers style the value and not the affordance.
  triggerClassName?: string;
  /// The wrapper. A chip in a row wants none of this; a form field wants
  /// `w-full`, since a field that does not fill its row is not a field.
  className?: string;
  /// The panel. Anchored to the trigger's right edge by default, which is
  /// what a chip wants; a full-width field adds `left-0` so the panel spans
  /// the same width as the thing it belongs to.
  panelClassName?: string;
  title?: string;
  children: ReactNode;
}) {
  const [open, setOpen] = useState(false);
  const panel = useRef<HTMLDivElement | null>(null);
  const root = useRef<HTMLDivElement | null>(null);
  const trigger = useRef<HTMLButtonElement | null>(null);
  const current = options.find((option) => option.value === value);
  const close = useCallback(() => {
    setOpen(false);
  }, []);
  useDismiss({ open, root, trigger, onDismiss: close });

  useLayoutEffect(() => {
    const button = trigger.current;
    const menu = panel.current;
    if (!open || !button || !menu) return;
    // The scrollable dialog body clips absolute children. Keep the menu
    // inside the modal for focus handling, positioned against the viewport.
    const dialog = button.closest('dialog');
    const place = () => {
      const box = button.getBoundingClientRect();
      const below = window.innerHeight - box.bottom;
      const above = below < PANEL_MAX_PX && box.top > below;
      const gap = PANEL_GAP_PX;
      const offset = above ? window.innerHeight - box.top : box.bottom;
      const edge = dialog ? `${offset + gap}px` : `calc(100% + ${gap}px)`;
      menu.style.top = above ? 'auto' : edge;
      menu.style.bottom = above ? edge : 'auto';
      menu.style.maxHeight = `${Math.min(PANEL_MAX_PX, (above ? box.top : below) - gap)}px`;
      if (dialog) {
        menu.style.position = 'fixed';
        menu.style.right = 'auto';
        menu.style.maxWidth = 'min(24rem, 100vw)';
        menu.style.left = `${Math.min(box.left, window.innerWidth - menu.offsetWidth - gap)}px`;
      }
    };
    place();
    dialog?.addEventListener('scroll', place, true);
    window.addEventListener('resize', place);
    return () => {
      dialog?.removeEventListener('scroll', place, true);
      window.removeEventListener('resize', place);
    };
  }, [open]);

  return (
    <div ref={root} className={`relative inline-flex shrink-0 ${className}`}>
      <button
        ref={trigger}
        type="button"
        aria-haspopup="true"
        aria-expanded={open}
        aria-label={ariaLabel ?? `${label}: ${current?.label ?? value}`}
        title={title}
        disabled={disabled}
        onClick={() => {
          setOpen((showing) => !showing);
        }}
        className={`inline-flex items-center gap-0.5 cursor-pointer disabled:cursor-not-allowed disabled:opacity-50 ${triggerClassName}`}
      >
        {children}
        <RiArrowDownSLine aria-hidden className="shrink-0 opacity-60" />
      </button>
      {open ? (
        <div
          ref={panel}
          className={`absolute right-0 z-30 min-w-[170px] wrap-anywhere overflow-y-auto overscroll-contain border border-line rounded-2xl bg-surface shadow-panel py-1 ${panelClassName}`}
        >
          {options.map((option) => {
            const picked = option.value === value;
            return (
              <button
                key={option.value}
                type="button"
                onClick={() => {
                  setOpen(false);
                  trigger.current?.focus();
                  if (!picked) onPick(option.value);
                }}
                className={`flex w-full items-center gap-2 px-2 py-1 text-left text-xs cursor-pointer hover:bg-brand/35 ${
                  picked ? 'bg-brand/20' : ''
                }`}
              >
                <span
                  aria-hidden
                  className={`h-1.5 w-1.5 shrink-0 rounded-full ${picked ? 'bg-ink' : 'bg-transparent'}`}
                />
                {option.node ?? option.label}
              </button>
            );
          })}
        </div>
      ) : null}
    </div>
  );
}
