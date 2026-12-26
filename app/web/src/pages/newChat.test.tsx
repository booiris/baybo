import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { MemoryRouter, Route, Routes } from 'react-router-dom';
import { afterEach, expect, it, vi } from 'vitest';

import { AdminAuthProvider } from '../api/auth';
import type { ChatWsOptions } from '../api/chatWs';
import * as messageActions from '../components/MarkdownCodeBlock';
import { installMemoryLocalStorage } from '../test/memoryStorage';
import { ChatPage } from './ChatPage';
import { DraftProvider } from './chat/draftStore';
import { FolderProvider } from './chat/folderStore';
import { OutboxStore } from './chat/outboxStore';
import * as queueStore from './chat/queueStore';

let onFrame: ChatWsOptions['onFrame'];
let onStatus: ChatWsOptions['onStatus'];
const lookup = vi.fn<(id: string) => Response | Promise<Response>>();
const sync = vi.fn<(since: string | null) => Response | Promise<Response>>();
const sendMessage = vi.fn();
const setModel = vi.fn<(id: string, pin: unknown) => Promise<Response>>();
vi.mock('../api/chatWs', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../api/chatWs')>()),
  ChatWs: class {
    constructor(opts: ChatWsOptions) {
      onFrame = opts.onFrame;
      onStatus = opts.onStatus;
      opts.onStatus?.({ state: 'connected' });
    }
    close() {}
    subscribe() {}
    subscribedSessions() { return []; }
    sendMessage = sendMessage;
  },
}));

function mount(
  path: string,
  create: () => Promise<Response>,
  count = 1,
  scheduled = false,
  history?: (before: number | null, signal: AbortSignal) => Response | Promise<Response>,
) {
  installMemoryLocalStorage();
  sync.mockImplementation(() => Response.json({ rows: [], next_cursor: 0 }));
  window.localStorage.setItem('baybo.admin.token', 'mock');
  window.localStorage.setItem('baybo.admin.base_url', 'http://localhost');
  vi.stubGlobal('fetch', async (req: Request) => {
    const url = new URL(req.url);
    if (url.pathname === '/v1/chat/sessions') {
      if (req.method === 'POST') return create();
      return Response.json({ items: Array.from({ length: count }, (_, i) => ({
        session_id: i === 0 ? 'existing' : 'id-' + i,
        title: i === 0 ? 'Previous' : 'Chat ' + i,
        folder_id: 'work', created_at: '2026-01-01', last_active: '2026-01-01',
        ...(scheduled ? { cron_job_id: 'job', cron_job_title: 'Daily report', unread_count: 3 } : {}),
        pinned: i === 1, last_user_text: i === count - 1 ? 'Hidden preview' : '',
      })) });
    }
    if (url.pathname === '/v1/chat/folders') {
      return Response.json({ items: [{ id: 'work', name: 'Work', position: 0 }] });
    }
    if (url.pathname.endsWith('/models')) {
      return Response.json({
        items: [
          { name: 'Main', provider: 'openai-subscription', supports_fast_mode: true, model: 'main-id', available_efforts: ['low', 'high'] },
          { name: 'Other', provider: 'test', model: 'regular', available_efforts: ['low', 'high'], model_list: [{ model: 'fast' }] },
        ],
        default_name: 'Main',
      });
    }
    if (req.method === 'PUT' && url.pathname.endsWith('/model')) {
      return setModel(url.pathname, await req.json());
    }
    if (url.pathname === '/v1/chat/sessions/existing') {
      const before = url.searchParams.get('before_ordinal');
      if (history && before !== null) return history(Number(before), req.signal);
      return Response.json({ last_llm: 'Other', last_model: 'fast', last_effort: 'high' });
    }
    if (url.pathname.endsWith('/sync')) {
      if (history && url.pathname === '/v1/chat/sessions/existing/sync') return history(null, req.signal);
      return sync(url.searchParams.get('since_ordinal'));
    }
    if (url.pathname.endsWith('/messages') && url.searchParams.has('platform_msg_id')) {
      return lookup(url.searchParams.get('platform_msg_id')!);
    }
    return Response.json({ items: [] });
  });
  render(
    <AdminAuthProvider>
      <queueStore.QueueProvider>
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
      </queueStore.QueueProvider>
    </AdminAuthProvider>,
  );
  return screen.getByRole('textbox', { name: 'Message Baybo' }) as HTMLTextAreaElement;
}

afterEach(() => {
  lookup.mockReset();
  sync.mockReset();
  sendMessage.mockReset();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  vi.clearAllMocks();
});

function reconnect() {
  act(() => onStatus?.({ state: 'connecting' }));
  act(() => onStatus?.({ state: 'connected' }));
}

it('checks echoed sends behind the live cursor before replaying an empty reconnect delta', async () => {
  const input = mount('/chat/existing', vi.fn());
  await screen.findByRole('link', { name: /Previous/ });
  const frame = { kind: 'message', session_id: 'existing', channel_type: 'owner', user_id: 'web-operator' } as const;
  for (let i = 0; i < 12; i++) {
    const content = `question ${i}`;
    fireEvent.change(input, { target: { value: content } });
    fireEvent.keyDown(input, { key: 'Enter' });
    const { clientMsgId } = sendMessage.mock.calls[i][0];
    act(() => onFrame({ ...frame, role: 'user', content, platform_msg_id: clientMsgId }));
    act(() => onFrame({ ...frame, role: 'assistant', content: `reply ${i}`, ordinal: 2 * i + 2 }));
  }
  expect(new OutboxStore().entries('existing')).toHaveLength(12);
  lookup.mockImplementation(() => Response.json({ found: true, ordinal: 1 }));
  sync.mockReturnValueOnce(Response.json({ rows: [], next_cursor: 24 }));
  reconnect();
  await waitFor(() => expect(sync).toHaveBeenCalledWith('24'));
  await waitFor(() => expect(new OutboxStore().entries('existing')).toHaveLength(0));
  expect(lookup).toHaveBeenCalledTimes(12);
  expect(sendMessage).toHaveBeenCalledTimes(12);
});

it('keeps a lost send parked across a lookup error and retries only on proven absence', async () => {
  const input = mount('/chat/existing', vi.fn());
  await screen.findByRole('link', { name: /Previous/ });
  sendMessage.mockReturnValue(true);
  fireEvent.change(input, { target: { value: 'lost send' } });
  fireEvent.keyDown(input, { key: 'Enter' });
  const [original] = sendMessage.mock.calls[0];
  lookup.mockRejectedValueOnce(new TypeError('offline'));
  reconnect();
  await waitFor(() => expect(lookup).toHaveBeenCalledWith(original.clientMsgId));
  expect(new OutboxStore().entries('existing')).toMatchObject([{ state: 'unknown', transmissions: 1 }]);
  expect(sendMessage).toHaveBeenCalledTimes(1);

  sync.mockReturnValueOnce(Response.json({ rows: [], rebased: true, next_cursor: 10 }));
  lookup.mockReturnValueOnce(Response.json({ found: false }));
  reconnect();
  await waitFor(() => expect(sendMessage).toHaveBeenCalledTimes(2));
  expect(sendMessage).toHaveBeenLastCalledWith(expect.objectContaining({
    sessionId: original.sessionId, clientMsgId: original.clientMsgId, content: original.content,
  }));
  expect(lookup).toHaveBeenCalledTimes(2);
  expect(new OutboxStore().entries('existing')).toMatchObject([{ state: 'sending', transmissions: 2 }]);
});

it('ignores a negative lookup overtaken by a live echo', async () => {
  const input = mount('/chat/existing', vi.fn());
  await screen.findByRole('link', { name: /Previous/ });
  fireEvent.change(input, { target: { value: 'in flight' } });
  fireEvent.keyDown(input, { key: 'Enter' });
  const [{ clientMsgId }] = sendMessage.mock.calls[0];
  let answer!: (response: Response) => void;
  lookup.mockReturnValueOnce(new Promise((resolve) => { answer = resolve; }));
  reconnect();
  await waitFor(() => expect(lookup).toHaveBeenCalledWith(clientMsgId));
  act(() => onFrame({
    kind: 'message', session_id: 'existing', channel_type: 'owner', user_id: 'web-operator',
    role: 'user', content: 'in flight', platform_msg_id: clientMsgId,
  }));
  await act(async () => answer(Response.json({ found: false })));
  expect(sendMessage).toHaveBeenCalledTimes(1);
  expect(new OutboxStore().entries('existing')).toMatchObject([{ state: 'sent', transmissions: 1 }]);
});

function message(ordinal: number, text: string, role = 'user') {
  return {
    id: 'm' + ordinal, kind: 'message', ordinal, role, text,
    created_at: '2026-01-01T12:34:00Z', has_attachments: false,
  };
}

function pagedHistory(override?: (before: number, signal: AbortSignal) => Response | Promise<Response> | undefined) {
  vi.spyOn(HTMLElement.prototype, 'scrollHeight', 'get').mockReturnValue(2000);
  const requests: (number | null)[] = [];
  function read(before: number | null, signal: AbortSignal) {
    requests.push(before);
    if (before === null) return Response.json({
      rows: [message(6, 'Latest question'), message(7, 'Reply', 'assistant')],
      next_cursor: 7, oldest_ordinal: 6, has_more_older: true,
    });
    const custom = override?.(before, signal);
    if (custom) return custom;
    if (before === 6) return Response.json({
      transcript: [message(3, 'Middle question'), message(4, '/stop'), message(5, 'Reply', 'assistant')],
      oldest_ordinal: 3, has_more: true,
    });
    return Response.json({
      transcript: [message(0, 'First question'), message(1, 'Reply', 'assistant'), {
        ...message(2, ''), has_attachments: true,
        attachments: [{ kind: 'file', filename: 'notes.txt', blob_id: 'notes', mime_type: 'text/plain', size: 42 }],
      }],
      oldest_ordinal: 0, has_more: false,
    });
  }
  return { requests, read };
}

it('indexes all pages on demand, keeps original numbers and jumps without refetching or losing the draft', async () => {
  const history = pagedHistory();
  const input = mount('/chat/existing', vi.fn(), 1, false, history.read);
  const trigger = await screen.findByRole('button', { name: 'Message history' });
  expect(history.requests).toEqual([null]);
  fireEvent.change(input, { target: { value: 'draft' } });
  fireEvent.click(trigger);
  const list = within(screen.getByRole('region', { name: 'Your messages' }));
  await list.findByText('First question');
  expect(list.getAllByRole('button')).toHaveLength(4);
  expect(list.getByText('notes.txt')).toBeVisible();
  expect(list.getByRole('button', { name: /4 Latest question/ })).toHaveAttribute('aria-current', 'true');
  expect(document.getElementById('row-existing-m0')).toBeNull();
  const filter = list.getByRole('textbox');
  expect(filter).toHaveFocus();
  fireEvent.change(filter, { target: { value: 'MIDDLE' } });
  fireEvent.click(list.getByRole('button', { name: /3 Middle question/ }));
  expect(document.getElementById('row-existing-m3')).toHaveClass('bg-selected');
  expect(document.getElementById('row-existing-m0')).toBeNull();
  expect(input).toHaveValue('draft');
  fireEvent.click(trigger);
  const reopened = within(screen.getByRole('region', { name: 'Your messages' }));
  expect(reopened.getAllByRole('button')).toHaveLength(4);
  fireEvent.keyDown(reopened.getByRole('textbox'), { key: 'Enter' });
  expect(document.getElementById('row-existing-m0')).toHaveClass('bg-selected');
  expect(history.requests).toEqual([null, 6, 3]);
});

it('keeps partial history searchable and retries only the failed page', async () => {
  let failed = false;
  const history = pagedHistory((before) => {
    if (before !== 3 || failed) return;
    failed = true;
    return Response.json({ error: 'Unavailable' }, { status: 503 });
  });
  mount('/chat/existing', vi.fn(), 1, false, history.read);
  const trigger = await screen.findByRole('button', { name: 'Message history' });
  fireEvent.click(trigger);
  const list = within(screen.getByRole('region', { name: 'Your messages' }));
  await list.findByRole('alert');
  expect(list.getByText('Middle question')).toBeVisible();
  fireEvent.click(list.getByRole('button', { name: 'Retry' }));
  await list.findByText('First question');
  expect(history.requests).toEqual([null, 6, 3, 3]);
  fireEvent.keyDown(list.getByRole('textbox'), { key: 'Escape' });
  expect(trigger).toHaveFocus();
  expect(trigger).toHaveAttribute('aria-expanded', 'false');
});

it('resolves a first-tick click against the complete history and jumps directly from other ticks', async () => {
  const history = pagedHistory();
  mount('/chat/existing', vi.fn(), 1, false, history.read);
  fireEvent.click(await screen.findByRole('button', { name: 'Jump to message 1' }));
  await waitFor(() => expect(document.getElementById('row-existing-m0')).toHaveClass('bg-selected'));
  expect(screen.queryByRole('region', { name: 'Your messages' })).toBeNull();
  fireEvent.click(screen.getByRole('button', { name: 'Jump to message 3' }));
  expect(document.getElementById('row-existing-m3')).toHaveClass('bg-selected');
  fireEvent.click(screen.getByRole('button', { name: 'Jump to message 4' }));
  expect(document.getElementById('row-existing-m6')).toHaveClass('bg-selected');
  expect(history.requests).toEqual([null, 6, 3]);
});

it('stops reading when the gateway offers more history without an earlier cursor', async () => {
  const history = pagedHistory((before) => Response.json({
    transcript: [], oldest_ordinal: before, has_more: true,
  }));
  mount('/chat/existing', vi.fn(), 1, false, history.read);
  fireEvent.click(await screen.findByRole('button', { name: 'Message history' }));
  const list = within(screen.getByRole('region', { name: 'Your messages' }));
  await list.findByRole('alert');
  expect(history.requests).toEqual([null, 6]);
  expect(list.getByText('Latest question')).toBeVisible();
});

it('shares the pending page with scroll-up and aborts it on switching conversations', async () => {
  let signal: AbortSignal | undefined;
  const history = pagedHistory((_, requestSignal) => {
    signal = requestSignal;
    return new Promise<Response>((_, reject) => {
      requestSignal.addEventListener('abort', () => reject(requestSignal.reason));
    });
  });
  mount('/chat/existing', vi.fn(), 2, false, history.read);
  fireEvent.click(await screen.findByRole('button', { name: 'Message history' }));
  await waitFor(() => expect(signal?.aborted).toBe(false));
  fireEvent.scroll(document.querySelector('.chat-scroll-centered')!);
  expect(history.requests).toEqual([null, 6]);
  fireEvent.click(screen.getByRole('link', { name: /Chat 1/ }));
  await waitFor(() => expect(signal?.aborted).toBe(true));
  expect(screen.queryByLabelText('Message history')).toBeNull();
  expect(screen.queryByRole('region', { name: 'Your messages' })).toBeNull();
});

it('lands a sidebar search across shared history pages in order', async () => {
  const history = pagedHistory();
  mount('/chat/existing?m=0&q=first', vi.fn(), 1, false, history.read);
  await screen.findByText('First question');
  expect(document.getElementById('row-existing-m0')).toHaveClass('bg-selected');
  expect(history.requests).toEqual([null, 6, 3]);
});

it('keeps IME edits out of the sidebar and transcript and sends only the committed text', async () => {
  const sidebar = vi.spyOn(queueStore, 'useQueueCounts');
  const copyButton = vi.spyOn(messageActions, 'CopyTextButton');
  const input = mount('/chat/existing', vi.fn());
  await screen.findByRole('link', { name: /Previous/ });
  const reply = (content: string) => act(() => onFrame({
    kind: 'message', session_id: 'existing', role: 'assistant', channel_type: 'owner', user_id: 'bot', content,
  }));
  reply('Earlier reply');
  expect(sidebar).toHaveBeenCalled();
  expect(copyButton).toHaveBeenCalled();
  sidebar.mockClear();
  copyButton.mockClear();

  fireEvent.compositionStart(input);
  for (const value of ['n', 'ni']) {
    fireEvent.input(input, { target: { value }, isComposing: true });
  }
  expect(sidebar).not.toHaveBeenCalled();
  expect(copyButton).not.toHaveBeenCalled();

  reply('New reply');
  expect(screen.getByText('New reply')).toBeVisible();
  expect(input).toHaveValue('ni');
  fireEvent.keyDown(input, { key: 'Enter', isComposing: true });
  expect(sendMessage).not.toHaveBeenCalled();
  fireEvent.input(input, { target: { value: '你' }, isComposing: true });
  fireEvent.compositionEnd(input, { data: '你' });
  expect(input).toHaveValue('你');
  fireEvent.keyDown(input, { key: 'Enter' });
  expect(sendMessage).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ content: '你' }));
});

it('opens a local draft on an empty account and waits for a nonempty send', async () => {
  const create = vi.fn(async () => Response.json({ session_id: 'first' }));
  const input = mount('/chat', create, 0);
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
  expect(input).toBeEnabled();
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
  fireEvent.click(screen.getByRole('button', { name: 'fast' }));
  fireEvent.change(input, { target: { value: 'unfinished' } });
  fireEvent.click(screen.getByRole('link', { name: /Previous/ }));
  await waitFor(() => expect(input).toHaveValue(''));
  fireEvent.change(input, { target: { value: 'another draft' } });
  fireEvent.click(screen.getByRole('button', { name: 'New chat' }));
  await waitFor(() => expect(input).toHaveValue('unfinished'));
  expect(screen.getByTitle('Switch the model for this conversation')).toHaveTextContent('fast · Other');
  expect(create).not.toHaveBeenCalled();
  expect(setModel).not.toHaveBeenCalled();
  expect(sendMessage).not.toHaveBeenCalled();
});

it('waits for the draft’s exact model before sending the first message', async () => {
  const create = vi.fn(async () => Response.json({ session_id: 'first' }));
  const input = mount('/chat?new', create);
  let confirm!: (response: Response) => void;
  setModel.mockImplementationOnce(() => new Promise((resolve) => { confirm = resolve; }));
  fireEvent.click(await screen.findByTitle('Switch the model for this conversation'));
  fireEvent.click(screen.getByRole('button', { name: 'Other' }));
  fireEvent.click(screen.getByRole('button', { name: 'fast' }));
  fireEvent.change(input, { target: { value: 'hello' } });
  fireEvent.keyDown(input, { key: 'Enter' });
  await waitFor(() => expect(setModel).toHaveBeenCalledExactlyOnceWith(
    '/v1/chat/sessions/first/model',
    { llm: 'Other', model: 'fast', reasoning_effort: null, fast_mode: false },
  ));
  expect(sendMessage).not.toHaveBeenCalled();
  await act(async () => confirm(Response.json({ last_llm: 'Other', last_model: 'fast' })));
  await waitFor(() => expect(sendMessage).toHaveBeenCalledTimes(1));
});

it('changes the model within an existing entry and keeps the session effort', async () => {
  mount('/chat/existing', vi.fn());
  setModel.mockResolvedValueOnce(Response.json({
    last_llm: 'Other', last_model: 'regular', last_effort: 'high',
  }));
  fireEvent.click(await screen.findByRole('button', { name: 'Model fast · Other' }));
  fireEvent.click(screen.getByRole('button', { name: 'Other' }));
  fireEvent.click(screen.getByRole('button', { name: 'regular' }));
  await screen.findByRole('button', { name: 'Model regular · Other' });
  expect(setModel).toHaveBeenCalledExactlyOnceWith('/v1/chat/sessions/existing/model', {
    llm: 'Other', model: 'regular', reasoning_effort: 'high', fast_mode: false,
  });
});

it('opens the local draft on /chat without reading the most recent filed conversation', async () => {
  const create = vi.fn();
  const input = mount('/chat', create);
  const previous = await screen.findByRole('link', { name: /Previous/ });
  expect(previous).not.toHaveAttribute('aria-current');
  expect(screen.getByText('How can I help?')).toBeVisible();
  expect(screen.queryByText('Work')).toBeNull();
  fireEvent.change(input, { target: { value: 'keep me' } });
  fireEvent.click(previous);
  await waitFor(() => expect(input).toHaveValue(''));
  fireEvent.click(screen.getByRole('button', { name: 'New chat' }));
  expect(input).toHaveValue('keep me');
  expect(create).not.toHaveBeenCalled();
});

it('expands folders in place, filters beyond the first page and returns via the title', async () => {
  mount('/chat/existing', vi.fn(), 105);
  const previous = await screen.findByRole('link', { name: /Previous/ });
  expect(previous).toHaveAttribute('aria-current', 'page');
  expect(screen.queryByText('Work')).toBeNull();
  expect(screen.getByRole('region', { name: 'Pinned' })).toHaveTextContent('Chat 1');
  expect(screen.getAllByText('Chat 1')).toHaveLength(1);
  fireEvent.click(screen.getByText('Folders'));
  expect(screen.queryByText('Uncategorized')).toBeNull();
  expect(screen.queryByText('Chat 1')).toBeNull();
  fireEvent.click(screen.getByText('Work'));
  expect(screen.getByText('Chat 1')).toBeVisible();
  expect(screen.queryByText('Chat 30')).toBeNull();
  fireEvent.click(screen.getByText(/Show more/));
  expect(screen.getByText('Chat 30')).toBeVisible();
  expect(screen.queryByText('Chat 104')).toBeNull();
  fireEvent.click(screen.getByText('Work'));
  expect(screen.queryByText('Chat 30')).toBeNull();
  const filter = screen.getByLabelText('Filter folders and chats');
  fireEvent.change(filter, { target: { value: 'PREVIEW' } });
  expect(screen.getByText('Chat 104')).toBeVisible();
  expect(screen.queryByText('Chat 1')).toBeNull();
  fireEvent.change(filter, { target: { value: '' } });
  expect(screen.queryByText('Chat 104')).toBeNull();
  fireEvent.click(screen.getByText('Folders'));
  expect(screen.getByText('Chat 2')).toBeVisible();
  expect(screen.getByText('Recent')).toBeVisible();
});

it('shows unread activity on Scheduled until opening the conversation', async () => {
  mount('/chat', vi.fn(), 1, true);
  const entry = await screen.findByText('Scheduled');
  expect(entry.closest('button')?.querySelector('[title="3 unread messages"]')).not.toBeNull();
  fireEvent.click(entry);
  fireEvent.click(screen.getByText('Daily report'));
  fireEvent.click(screen.getByText('Previous'));
  fireEvent.click(screen.getByText('Scheduled'));
  expect(screen.getByText('Recent')).toBeVisible();
  expect(screen.queryByTitle('3 unread messages')).toBeNull();
});

it('reveals the hidden sidebar and selects the global search with the keyboard', async () => {
  mount('/chat', vi.fn());
  await screen.findByText('Recent');
  const search = screen.getByLabelText('Search titles and messages');
  fireEvent.click(screen.getByLabelText('Conversation sidebar'));
  expect(search).not.toBeVisible();
  fireEvent.keyDown(window, { key: 'k', ctrlKey: true });
  expect(search).toHaveFocus();
  fireEvent.change(search, { target: { value: 'x' } });
  fireEvent.keyDown(search, { key: 'Escape' });
  expect(screen.getByText('Recent')).toBeVisible();
});

it('saves Fast mode alone before the first turn on the default model', async () => {
  const input = mount('/chat?new', vi.fn(async () => Response.json({ session_id: 'first' })));
  fireEvent.click(await screen.findByTitle('Switch the model for this conversation'));
  fireEvent.click(screen.getByRole('switch', { name: 'Fast mode' }));
  setModel.mockResolvedValueOnce(Response.json({ fast_mode: true }));
  fireEvent.change(input, { target: { value: 'hello' } });
  fireEvent.keyDown(input, { key: 'Enter' });
  await waitFor(() => expect(sendMessage).toHaveBeenCalledTimes(1));
  expect(setModel).toHaveBeenCalledExactlyOnceWith('/v1/chat/sessions/first/model', {
    llm: null, model: null, reasoning_effort: null, fast_mode: true,
  });
});

it('saves an effort-only draft before dispatching the first message', async () => {
  const input = mount('/chat', async () => Response.json({ session_id: 'first' }));
  fireEvent.click(await screen.findByTitle('Switch the model for this conversation'));
  fireEvent.change(screen.getByRole('slider'), { target: { value: '1' } });
  fireEvent.keyDown(document, { key: 'Escape' });
  setModel.mockResolvedValueOnce(Response.json({ last_effort: 'high' }));
  fireEvent.change(input, { target: { value: 'hello' } });
  fireEvent.keyDown(input, { key: 'Enter' });
  await waitFor(() => expect(sendMessage).toHaveBeenCalledTimes(1));
  expect(setModel).toHaveBeenCalledExactlyOnceWith('/v1/chat/sessions/first/model', {
    llm: null, model: null, reasoning_effort: 'high', fast_mode: false,
  });
});

it('holds the selected effort during a delayed save and rolls back only after failure', async () => {
  mount('/chat/existing', vi.fn());
  let respond!: (response: Response) => void;
  const delay = () => new Promise<Response>(resolve => { respond = resolve; });
  setModel.mockImplementationOnce(delay).mockImplementationOnce(delay);
  const trigger = await screen.findByRole('button', { name: 'Model fast · Other' });
  fireEvent.click(trigger);
  const slider = screen.getByRole('slider');
  slider.setPointerCapture = vi.fn();
  fireEvent.pointerDown(slider, { button: 0, pointerId: 1 });
  fireEvent.change(slider, { target: { value: '0' } });
  expect(setModel).not.toHaveBeenCalled();
  fireEvent.pointerUp(slider, { pointerId: 1 });
  expect(slider).toHaveAttribute('aria-valuetext', 'low');
  expect(trigger).toBeDisabled();
  await waitFor(() => expect(setModel).toHaveBeenCalledExactlyOnceWith(
    '/v1/chat/sessions/existing/model',
    { llm: 'Other', model: 'fast', reasoning_effort: 'low', fast_mode: false },
  ));
  await act(async () => respond(Response.json({
    last_llm: 'Other', last_model: 'fast', last_effort: 'low',
  })));
  expect(trigger).toBeEnabled();
  expect(slider).toHaveAttribute('aria-valuetext', 'low');

  fireEvent.change(slider, { target: { value: '1' } });
  await waitFor(() => expect(setModel).toHaveBeenCalledTimes(2));
  expect(slider).toHaveAttribute('aria-valuetext', 'high');
  await act(async () => respond(Response.json({ error: 'unavailable' }, { status: 503 })));
  expect(trigger).toBeEnabled();
  expect(slider).toHaveAttribute('aria-valuetext', 'low');
});
