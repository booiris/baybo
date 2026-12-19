import { useRef, type KeyboardEvent, type ReactNode } from 'react';
import { useModalDialog } from './useModalDialog';

function cycleFocus(event: KeyboardEvent<HTMLDialogElement>) {
  if (event.key !== 'Tab' || event.defaultPrevented) return;
  const controls = Array.from(
    event.currentTarget.querySelectorAll<HTMLElement>(
      'button:enabled, input:enabled, select:enabled, textarea:enabled, a[href], [contenteditable=true], [tabindex]',
    ),
  ).filter((el) => el.tabIndex >= 0 && el.getClientRects().length > 0);
  const first = controls.at(0);
  const last = controls.at(-1);
  if (!first || !last) return;
  if (event.target === (event.shiftKey ? first : last)) {
    event.preventDefault();
    (event.shiftKey ? last : first).focus();
  }
}

export function ModalDialog({
  label,
  busy = false,
  compact = false,
  dismissOnBackdrop = true,
  onDismiss,
  children,
}: {
  label: string;
  busy?: boolean;
  compact?: boolean;
  dismissOnBackdrop?: boolean;
  onDismiss: () => void;
  children: ReactNode;
}) {
  const ref = useModalDialog();
  const backdropPress = useRef(false);

  return (
    <dialog
      ref={ref}
      className={`m-auto w-[calc(100%-3rem)] max-h-none overflow-visible rounded-2xl bg-transparent p-0 text-ink backdrop:bg-ink/25 ${compact ? 'max-w-md' : 'max-w-2xl'}`}
      aria-label={label}
      aria-modal="true"
      aria-busy={busy}
      onKeyDown={cycleFocus}
      onCancel={(event) => {
        event.preventDefault();
        if (!busy) onDismiss();
      }}
      onPointerDown={(event) => {
        backdropPress.current = event.target === event.currentTarget;
      }}
      onClick={(event) => {
        if (dismissOnBackdrop && !busy && backdropPress.current && event.target === event.currentTarget) onDismiss();
      }}
    >
      <div className="flex flex-col max-h-[calc(100dvh-3rem)] overflow-hidden rounded-2xl border border-line bg-surface shadow-panel">
        {children}
      </div>
    </dialog>
  );
}
