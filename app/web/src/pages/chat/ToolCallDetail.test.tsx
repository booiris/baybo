import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import type { AdminClient } from '../../api/client';
import { WorkStepView } from '../ChatPage';
import { ToolSourceContext, type ToolSource } from './ToolCallDetail';

afterEach(() => vi.unstubAllGlobals());

function header(source: ToolSource) {
  return (
    <ToolSourceContext.Provider value={source}>
      <WorkStepView step={{ key: "c1", kind: "tool", toolCallId: "c1", messageOrdinal: 0, tool: "Tool preview", toolStatus: "running" }} />
    </ToolSourceContext.Provider>
  );
}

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
  fireEvent.click(screen.getAllByLabelText('Copy code')[1]);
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
