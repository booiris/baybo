import { act, fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import type { AdminClient } from '../../api/client';
import { SessionUsage } from './SessionUsage';

beforeEach(() => {
  vi.useFakeTimers();
});
afterEach(() => {
  vi.useRealTimers();
});

const usage = {
  calls: 2,
  input_tokens: 1200,
  output_tokens: 47,
  cached_input_tokens: 200,
  cache_creation_input_tokens: 40,
};

function footer(GET: ReturnType<typeof vi.fn>) {
  const client = { GET } as unknown as AdminClient;
  return (active = false, row = 'msg') => <SessionUsage client={client} sessionId="one" lastRow={row} busy={active} />;
}

async function flush() {
  await act(async () => {
    await vi.runOnlyPendingTimersAsync();
  });
}

it('shows recorded tokens once, with cache reads and writes inside input', async () => {
  const GET = vi.fn().mockResolvedValue({ data: usage });
  const view = footer(GET);
  render(view());
  await flush();
  expect(GET).toHaveBeenCalledWith(
    '/v1/chat/sessions/{session_id}/usage',
    expect.objectContaining({ params: { path: { session_id: 'one' } } }),
  );
  const trigger = screen.getByRole('button', { name: /2 calls.*1.2k tokens/ });
  expect(trigger).toHaveAttribute('type', 'button');
  fireEvent.click(trigger);
  const panel = within(screen.getByRole('region', { name: 'Session usage' }));
  for (const value of [1247, 1200, 200, 40, 47]) expect(panel.getByText(value.toLocaleString())).toBeVisible();
  fireEvent.keyDown(document, { key: 'Escape' });
  expect(trigger).toHaveFocus();
  expect(screen.queryByRole('region')).toBeNull();
});

it('skips live frames and coalesces the reply and sync echo into one refresh', async () => {
  const GET = vi
    .fn()
    .mockResolvedValueOnce({ data: { ...usage, calls: 0 } })
    .mockResolvedValueOnce({ data: usage })
    .mockRejectedValueOnce(new Error('offline'));
  const view = footer(GET);
  const { rerender } = render(view());
  await flush();
  expect(screen.queryByRole('button')).toBeNull();
  rerender(view(true, 'working'));
  await flush();
  expect(GET).toHaveBeenCalledTimes(1);
  rerender(view(false, 'reply'));
  rerender(view(false, 'echo'));
  await flush();
  expect(GET).toHaveBeenCalledTimes(2);
  expect(screen.getByTitle('Session usage')).toBeVisible();
  rerender(view(false, 'new-message'));
  await flush();
  expect(screen.queryByRole('button')).toBeNull();
});

it('aborts the old request when leaving a session', async () => {
  const GET = vi.fn().mockImplementation(() => new Promise(() => {}));
  const { unmount } = render(footer(GET)());
  await flush();
  unmount();
  expect(GET).toHaveBeenCalledWith(
    expect.anything(),
    expect.objectContaining({ signal: expect.objectContaining({ aborted: true }) }),
  );
});
