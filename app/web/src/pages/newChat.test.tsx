import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { MemoryRouter, Route, Routes } from 'react-router-dom';
import { afterEach, expect, it, vi } from 'vitest';

import { AdminAuthProvider } from '../api/auth';
import type { ChatWsOptions } from '../api/chatWs';
import { installMemoryLocalStorage } from '../test/memoryStorage';
import { ChatPage } from './ChatPage';
import { DraftProvider } from './chat/draftStore';
import { FolderProvider } from './chat/folderStore';
import { QueueProvider } from './chat/queueStore';

const sendMessage = vi.fn();
vi.mock('../api/chatWs', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../api/chatWs')>()),
  ChatWs: class {
    constructor(opts: ChatWsOptions) {
      opts.onStatus?.({ state: 'connected' });
    }
    close() {}
    subscribe() {}
    subscribedSessions() { return []; }
    sendMessage = sendMessage;
  },
}));

function mount(path: string, create: () => Promise<Response>, empty = false) {
  installMemoryLocalStorage();
  window.localStorage.setItem('baybo.admin.token', 'mock');
  window.localStorage.setItem('baybo.admin.base_url', 'http://localhost');
  vi.stubGlobal('fetch', async (req: Request) => {
    const url = new URL(req.url);
    if (url.pathname === '/v1/chat/sessions') {
      if (req.method === 'POST') return create();
      return Response.json({ items: empty ? [] : [{
        session_id: 'existing', title: 'Previous', created_at: '2026-01-01', last_active: '2026-01-01',
      }] });
    }
    if (url.pathname.endsWith('/models')) {
      return Response.json({
        items: ['Main', 'Other'].map((name) => ({ name, provider: 'test', model: name })),
        default_name: 'Main',
      });
    }
    if (url.pathname.endsWith('/sync')) return Response.json({ rows: [], next_cursor: 0 });
    return Response.json({ items: [] });
  });
  render(
    <AdminAuthProvider>
      <QueueProvider>
        <FolderProvider>
          <DraftProvider>
            <MemoryRouter initialEntries={[path]}>
              <Routes>
                <Route path="/chat" element={<ChatPage />} />
                <Route path="/chat/:sessionId" element={<ChatPage />} />
              </Routes>
            </MemoryRouter>
          </DraftProvider>
        </FolderProvider>
      </QueueProvider>
    </AdminAuthProvider>,
  );
  return screen.getByRole('textbox', { name: 'Message Baybo' }) as HTMLTextAreaElement;
}

afterEach(() => {
  vi.unstubAllGlobals();
  vi.clearAllMocks();
});

it('opens a local draft on an empty account and waits for a nonempty send', async () => {
  const create = vi.fn(async () => Response.json({ session_id: 'first' }));
  const input = mount('/chat', create, true);
  await screen.findByText('How can I help?');
  fireEvent.click(screen.getByRole('button', { name: 'New chat' }));
  fireEvent.change(input, { target: { value: '  ' } });
  fireEvent.keyDown(input, { key: 'Enter' });
  expect(create).not.toHaveBeenCalled();
});

it('keeps drafts separate and delivers the first send once without navigating back over the reader', async () => {
  let respond!: (response: Response) => void;
  const delayed = new Promise<Response>((resolve) => { respond = resolve; });
  const create = vi.fn(() => delayed);
  const input = mount('/chat/existing', create);
  await screen.findByRole('link', { name: /Previous/ });
  fireEvent.change(input, { target: { value: 'old draft' } });
  fireEvent.click(screen.getByRole('button', { name: 'New chat' }));
  await screen.findByText('How can I help?');
  expect(input).toHaveValue('');
  fireEvent.change(input, { target: { value: 'hello' } });
  expect(create).not.toHaveBeenCalled();
  fireEvent.keyDown(input, { key: 'Enter' });
  fireEvent.submit(input.form!);
  await waitFor(() => expect(create).toHaveBeenCalledTimes(1));
  fireEvent.click(screen.getByRole('link', { name: /Previous/ }));
  await waitFor(() => expect(input).toHaveValue('old draft'));
  await act(async () => respond(Response.json({ session_id: 'first' })));
  expect(create).toHaveBeenCalledTimes(1);
  expect(sendMessage).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ sessionId: 'first', content: 'hello' }));
  expect(input).toHaveValue('old draft');
});

it('keeps the new draft on a create failure and retries only on submit', async () => {
  const create = vi.fn(async () => Response.json({ session_id: 'first' }))
    .mockResolvedValueOnce(Response.json({ error: 'unavailable' }, { status: 503 }));
  const input = mount('/chat?new', create);
  await screen.findByRole('link', { name: /Previous/ });
  fireEvent.change(input, { target: { value: 'retry me' } });
  fireEvent.keyDown(input, { key: 'Enter' });
  await screen.findByRole('alert');
  expect(input).toHaveValue('retry me');
  expect(sendMessage).not.toHaveBeenCalled();
  fireEvent.keyDown(input, { key: 'Enter' });
  await waitFor(() => expect(sendMessage).toHaveBeenCalledTimes(1));
  expect(create).toHaveBeenCalledTimes(2);
  await waitFor(() => expect(screen.queryByText('How can I help?')).toBeNull());
  expect(input).toHaveValue('');
});

it('restores the unsent text and model after leaving and reopening New chat', async () => {
  const create = vi.fn(async () => Response.json({ session_id: 'first' }));
  const input = mount('/chat?new', create);
  const picker = await screen.findByTitle('Switch the model for this conversation');
  fireEvent.click(picker);
  fireEvent.click(screen.getByText('Other'));
  fireEvent.change(input, { target: { value: 'unfinished' } });
  fireEvent.click(screen.getByRole('link', { name: /Previous/ }));
  await waitFor(() => expect(input).toHaveValue(''));
  fireEvent.change(input, { target: { value: 'another draft' } });
  fireEvent.click(screen.getByRole('button', { name: 'New chat' }));
  await waitFor(() => expect(input).toHaveValue('unfinished'));
  expect(screen.getByTitle('Switch the model for this conversation')).toHaveTextContent('Other');
  expect(create).not.toHaveBeenCalled();
  expect(sendMessage).not.toHaveBeenCalled();
});
