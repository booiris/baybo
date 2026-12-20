import { fireEvent, render, screen } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { ModalDialog } from './ModalDialog';

it('keeps the dialog open for a busy save and only dismisses a click started on the backdrop', () => {
  const dismiss = vi.fn();
  const panel = (busy: boolean) => (
    <ModalDialog label="Edit" busy={busy} onDismiss={dismiss}>
      <button type="button">Save</button>
    </ModalDialog>
  );
  const { rerender } = render(panel(true));
  const dialog = screen.getByRole('dialog', { name: 'Edit' });
  const cancel = () => fireEvent(dialog, new Event('cancel', { cancelable: true }));
  const clickFrom = (start: HTMLElement) => {
    fireEvent.pointerDown(start);
    fireEvent.click(dialog);
  };
  expect(cancel()).toBe(false);
  clickFrom(dialog);
  expect(dismiss).not.toHaveBeenCalled();
  rerender(panel(false));
  clickFrom(screen.getByRole('button'));
  expect(dismiss).not.toHaveBeenCalled();
  clickFrom(dialog);
  expect(dismiss).toHaveBeenCalledTimes(1);
  expect(cancel()).toBe(false);
  expect(dismiss).toHaveBeenCalledTimes(2);
});
