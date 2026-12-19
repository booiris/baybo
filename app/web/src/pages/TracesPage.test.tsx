import { beforeEach, describe, expect, it, vi } from 'vitest';
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { MemoryRouter } from 'react-router-dom';
import { TracesPage } from './TracesPage';
import { installMemoryLocalStorage } from '../test/memoryStorage';

const { client, auth } = vi.hoisted(() => ({ client: { GET: vi.fn() }, auth: { logout: vi.fn() } }));
vi.mock('../api/auth', () => ({ useAdminClient: () => client, useAuth: () => auth }));
vi.mock('./TraceSessionPage', () => ({
  TraceSessionView: ({ onSelectionChange }: { onSelectionChange: (value: URLSearchParams) => void }) => (
    <div>
      <input aria-label="Filter nodes" />
      <button onClick={() => onSelectionChange(new URLSearchParams({ span: 'call' }))}>Select span</button>
    </div>
  ),
}));

function result(offset: number, length: number) {
  const items = Array.from({ length }, (_, index) => ({
    session_id: 'session-' + (offset + index),
    kind: 'user',
    created_at: new Date(0).toISOString(),
    last_active: new Date(0).toISOString(),
    turn_count: 1,
    span_count: 1,
    input_tokens: 1,
    output_tokens: 1,
    cached_input_tokens: 0,
    cache_creation_input_tokens: 0,
  }));
  return { response: { ok: true, status: 200 }, data: { items, total: 21 } };
}

beforeEach(() => {
  installMemoryLocalStorage();
  client.GET.mockReset().mockResolvedValueOnce(result(0, 20));
  Object.assign(HTMLDialogElement.prototype, {
    showModal(this: HTMLDialogElement) {
      this.open = true;
    },
    close(this: HTMLDialogElement) {
      this.open = false;
    },
  });
  render(
    <MemoryRouter>
      <TracesPage />
    </MemoryRouter>,
  );
});

describe('Trace list preview', () => {
  it('keeps selection local to one session and respects focus in text inputs', async () => {
    fireEvent.click(await screen.findByLabelText('Preview session-0'));
    fireEvent.click(screen.getByText('Select span'));
    const full = () => screen.getByLabelText('Open full trace');
    expect(full()).toHaveAttribute('href', '/traces/session-0?span=call');
    fireEvent.keyDown(screen.getByLabelText('Filter nodes'), { key: 'ArrowDown' });
    expect(screen.getByText('1 / 21')).toBeVisible();
    fireEvent.keyDown(screen.getByRole('dialog'), { key: 'ArrowDown' });
    expect(full()).toHaveAttribute('href', '/traces/session-1');
    fireEvent.click(screen.getByLabelText('Close preview'));
    await waitFor(() => expect(screen.getByLabelText('Preview session-1')).toHaveFocus());
  });

  it('retains the current page on error and can retry both page boundaries', async () => {
    client.GET.mockRejectedValueOnce(new Error('Offline'))
      .mockResolvedValueOnce(result(20, 1))
      .mockResolvedValueOnce(result(0, 20));
    fireEvent.click(await screen.findByLabelText('Preview session-19'));
    fireEvent.click(screen.getByLabelText('Next trace'));
    expect(await screen.findByRole('alert')).toHaveTextContent('Offline');
    expect(screen.getByText('20 / 21')).toBeVisible();
    fireEvent.click(screen.getByLabelText('Next trace'));
    expect(await screen.findByText('21 / 21')).toBeVisible();
    expect(screen.getByLabelText('Next trace')).toBeDisabled();
    fireEvent.click(screen.getByLabelText('Previous trace'));
    expect(await screen.findByText('20 / 21')).toBeVisible();
    expect(screen.getByLabelText('Open full trace')).toHaveAttribute('href', '/traces/session-19');
  });
});

it('sorts and filters at the gateway and restores the chosen columns', async () => {
  await screen.findByLabelText('Preview session-0');
  client.GET.mockResolvedValue(result(0, 20));
  fireEvent.click(screen.getByRole('button', { name: 'Turns' }));
  fireEvent.change(screen.getByLabelText('Minimum turns'), { target: { value: '5' } });
  await waitFor(() =>
    expect(client.GET).toHaveBeenLastCalledWith('/v1/traces', {
      params: { query: { limit: 20, offset: 0, sort: 'turn_count', ascending: false, min_turns: 5 } },
    }),
  );
  fireEvent.click(screen.getByRole('button', { name: 'Columns' }));
  fireEvent.click(screen.getByRole('checkbox', { name: 'Cached' }));
  expect(screen.queryByRole('columnheader', { name: 'Cached' })).toBeNull();
  expect(localStorage.getItem('baybo.trace.hiddenColumns')).toBe('["cached_input_tokens"]');
  fireEvent.click(screen.getByRole('button', { name: 'Reset columns and sort' }));
  expect(screen.getByRole('columnheader', { name: 'Cached' })).toBeVisible();
});
