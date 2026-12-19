import { fireEvent, render, screen } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { quotedDraft, ThreadView, type TranscriptRow } from '../ChatPage';

const row: TranscriptRow = { key: 'one', role: 'assistant', text: '**Overview**\r\n\r\n- Item' };

it('quotes every line of raw Markdown and keeps the current draft intact', () => {
  const onQuote = vi.fn();
  render(<ThreadView rows={[row]} onQuote={onQuote} turn={null} baseUrl="" adminToken={null} />);
  fireEvent.click(screen.getByRole('button', { name: 'Quote in reply' }));
  expect(onQuote).toHaveBeenCalledWith(row.text);
  expect(quotedDraft(row.text, 'Follow up')).toBe('> **Overview**\n> \n> - Item\n\nFollow up');
  expect(quotedDraft('/stop', '')).toBe('> /stop\n\n');
});

it('only offers copy in read-only threads and skips unfinished or attachment-only messages', () => {
  const { rerender } = render(<ThreadView rows={[row]} turn={null} baseUrl="" adminToken={null} />);
  expect(screen.getByRole('button', { name: 'Copy message' })).toBeVisible();
  expect(screen.queryByTitle('Quote in reply')).toBeNull();
  rerender(
    <ThreadView
      rows={[
        { ...row, streaming: true },
        { ...row, key: 'two', role: 'user', pending: true },
        { ...row, key: 'three', text: '', hasAttachments: true },
      ]}
      onQuote={vi.fn()}
      turn={null}
      baseUrl=""
      adminToken={null}
    />,
  );
  expect(screen.queryByTitle('Copy message')).toBeNull();
  expect(screen.queryByTitle('Quote in reply')).toBeNull();
});

it('reports a clipboard failure and removes the temporary copy target', async () => {
  const writeText = vi.fn().mockRejectedValue(new Error('denied'));
  vi.stubGlobal('navigator', { clipboard: { writeText } });
  try {
    render(<ThreadView rows={[row]} turn={null} baseUrl="" adminToken={null} />);
    fireEvent.click(screen.getByTitle('Copy message'));
    expect(await screen.findByTitle('Copy failed')).toBeVisible();
    expect(writeText).toHaveBeenCalledWith(row.text);
    expect(document.querySelector('textarea')).toBeNull();
  } finally {
    vi.unstubAllGlobals();
  }
});
