import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import type { AdminClient } from '../../api/client';
import { WorkStepView } from '../ChatPage';
import { ToolSourceContext, type ToolSource } from './ToolCallDetail';

afterEach(() => vi.unstubAllGlobals());

function header(source: ToolSource, resultOrdinal?: number, toolInput?: unknown) {
  return (
    <ToolSourceContext.Provider value={source}>
      <WorkStepView step={{ key: "c1", kind: "tool", toolCallId: "c1", messageOrdinal: 0, resultOrdinal, toolInput, tool: "Tool preview", toolStatus: "running" }} />
    </ToolSourceContext.Provider>
  );
}

it('opens an inline command offline and only requests output on demand', async () => {
  const GET = vi.fn().mockRejectedValue(new Error('offline'));
  const source = { client: { GET } as unknown as AdminClient, sessionId: 'a' };
  const input = { command: 'pwd' };
  const view = render(header(source, 2, input));
  fireEvent.click(screen.getByText('Tool preview'));
  expect(view.container.querySelector('code')?.textContent).toBe(JSON.stringify(input, null, 2));
  expect(GET).not.toHaveBeenCalled();
  fireEvent.click(screen.getByText('Show output'));
  await screen.findByText('Retry');
  expect(GET.mock.calls[0][1].params.query).toEqual({ message_ordinal: 0, result_ordinal: 2 });
  expect(view.container.querySelector('code')?.textContent).toContain('pwd');
});

it('hides only the output and reopens it without a second request', async () => {
  const input = { command: 'pwd' };
  const GET = vi.fn().mockResolvedValue({ data: { tool: 'Bash', input, result: { output: '/workspace' } } });
  const source = { client: { GET } as unknown as AdminClient, sessionId: 'a' };
  const view = render(header(source, 2, input));
  fireEvent.click(screen.getByText('Tool preview'));
  fireEvent.click(screen.getByRole('button', { name: 'Show output', expanded: false }));
  await screen.findByText('/workspace');
  fireEvent.click(screen.getByRole('button', { name: 'Hide output', expanded: true }));
  expect(screen.queryByText('/workspace')).toBeNull();
  expect(view.container.querySelector('code')?.textContent).toContain('pwd');
  fireEvent.click(screen.getByRole('button', { name: 'Show output', expanded: false }));
  expect(screen.getByText('/workspace')).toBeInTheDocument();
  expect(GET).toHaveBeenCalledTimes(1);
});

it('fetches once on expansion, copies verbatim and resets for a different session', async () => {
  const command = 'echo "' + 'a'.repeat(150) + '"\n  echo "$PWD"\n';
  const writeText = vi.fn().mockResolvedValue(undefined);
  vi.stubGlobal('navigator', { clipboard: { writeText } });
  const GET = vi.fn().mockResolvedValue({ data: { tool: 'Bash', input: { command, timeout: 30 } } });
  const client = { GET } as unknown as AdminClient;
  const view = render(header({ client, sessionId: 'a' }));
  const toggle = screen.getByRole('button', { name: /Tool preview/ });
  expect(GET).not.toHaveBeenCalled();
  fireEvent.click(toggle);
  await waitFor(() => expect(view.container.querySelector('code.language-bash')?.textContent).toBe(command));
  expect(GET).toHaveBeenCalledWith('/v1/chat/sessions/{session_id}/tool-calls/{call_id}', {
    params: { query: { message_ordinal: 0 }, path: { session_id: 'a', call_id: 'c1' } },
  });
  const commandBlock = view.container.querySelector('code.language-bash')!.closest('.md-code-block')!;
  fireEvent.click(within(commandBlock as HTMLElement).getByLabelText('Copy code'));
  fireEvent.click(screen.getByText('Options'));
  expect(view.container.querySelector('details code')?.textContent).toContain('timeout');
  await screen.findByLabelText('Copied');
  expect(writeText).toHaveBeenCalledWith(command);
  fireEvent.click(toggle);
  fireEvent.click(toggle);
  expect(GET).toHaveBeenCalledTimes(1);
  view.rerender(header({ client, sessionId: 'b' }));
  expect(view.container.querySelector('code')).toBeNull();
});

it('retries a failed project lookup and shows both sides of an edit', async () => {
  const GET = vi.fn().mockRejectedValueOnce(new Error()).mockResolvedValue({
    data: { tool: 'Edit', input: { file_path: 'f', old_string: 'one\ntwo', new_string: 'three' } },
  });
  const run = { project_id: 'p', number: 2, attempt: 3 };
  const view = render(header({ client: { GET } as unknown as AdminClient, sessionId: 's', run }));
  fireEvent.click(screen.getByText('Tool preview'));
  fireEvent.click(await screen.findByText('Retry'));
  await waitFor(() => expect(view.container.querySelector('code.language-diff')?.textContent).toBe('- one\n- two\n+ three'));
  expect(GET).toHaveBeenCalledWith('/v1/projects/{project_id}/issues/{number}/runs/{attempt}/tool-calls/{call_id}', {
    params: { query: { message_ordinal: 0 }, path: { ...run, call_id: 'c1' } },
  });
});

it('renders nested arguments for unfamiliar tools as inert JSON', async () => {
  const input = { nested: ['<b>literal</b>', false, 42] };
  const GET = vi.fn().mockResolvedValue({ data: { tool: 'custom', input } });
  const view = render(header({ client: { GET } as unknown as AdminClient, sessionId: 's' }));
  fireEvent.click(screen.getByText('Tool preview'));
  await waitFor(() => expect(view.container.querySelector('code')?.textContent).toBe(JSON.stringify(input, null, 2)));
  expect(view.container.querySelector('b')).toBeNull();
});

it('refreshes an expanded command on completion and ignores late input-only responses', async () => {
  const data = { tool: 'Bash', input: { command: 'check' } };
  let resolve!: (reply: { data: typeof data }) => void;
  const promise = new Promise<{ data: typeof data }>((settle) => { resolve = settle; });
  const output = JSON.stringify({ exit_code: 2, stdout: 'partial\n', stderr: '  failed\n' });
  const GET = vi.fn().mockReturnValueOnce(promise).mockResolvedValue({
    data: { ...data, result: { output, elapsed_ms: 74 } },
  });
  const source = { client: { GET } as unknown as AdminClient, sessionId: 's' };
  const view = render(header(source));
  fireEvent.click(screen.getByText('Tool preview'));
  view.rerender(header(source, 2));
  await screen.findByText('Exit 2');
  resolve({ data });
  await waitFor(() => expect(screen.getByText('74 ms')).toBeInTheDocument());
  expect(view.container.querySelector('section code')?.textContent).toBe('partial\n');
  expect(view.container.querySelectorAll('section code')[1].textContent).toBe('  failed\n');
  expect(GET.mock.calls[1][1].params.query).toEqual({ message_ordinal: 0, result_ordinal: 2 });
});

it('keeps long Read results lazy and verbatim', async () => {
  const output = '  <b>literal</b>\n'.repeat(3000);
  const GET = vi.fn().mockResolvedValue({ data: { tool: 'Read', input: {}, result: { output } } });
  const view = render(header({ client: { GET } as unknown as AdminClient, sessionId: 's' }, 1));
  expect(GET).not.toHaveBeenCalled();
  fireEvent.click(screen.getByText('Tool preview'));
  await waitFor(() => expect(view.container.querySelector('section code')?.textContent).toBe(output));
  expect(view.container.querySelector('b')).toBeNull();
});
