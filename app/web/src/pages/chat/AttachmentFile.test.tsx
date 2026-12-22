import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { strToU8, zipSync } from 'fflate';

import { AttachmentList } from './AttachmentList';
import { documentFormat } from './attachmentFormat';
import { previewLimit, readDocument } from './documentPreview';

function show(name: string, content: string | Response, mime = 'application/octet-stream') {
  const fetch = vi.fn().mockResolvedValue(typeof content === 'string' ? new Response(content) : content);
  vi.stubGlobal('fetch', fetch);
  const file = { kind: 'file' as const, blob_id: 'sha256:abc.def', mime_type: mime, filename: name, size: 15 };
  const view = render(<AttachmentList baseUrl="http://gw/" adminToken="test" attachments={[file]} />);
  return { fetch, ...view };
}

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe('document attachments', () => {
  it('opens TXT on demand, renders literal content and releases the download URL', async () => {
    const user = userEvent.setup();
    const revoke = vi.spyOn(URL, 'revokeObjectURL');
    const { fetch } = show('notes.TXT', '你好\n<script>alert(1)</script>');
    expect(fetch).not.toHaveBeenCalled();
    await user.click(screen.getByRole('button', { name: 'notes.TXT' }));
    const dialog = screen.getByRole('dialog', { name: 'notes.TXT' });
    const text = await within(dialog).findByText(/你好/, {}, { timeout: 5000 });
    expect(text.textContent).toBe('你好\n<script>alert(1)</script>');
    expect(dialog.querySelector('script')).toBeNull();
    expect(fetch).toHaveBeenCalledExactlyOnceWith('http://gw/v1/blobs/sha256%3Aabc.def', {
      headers: { Authorization: 'Bearer test' }, signal: expect.any(AbortSignal),
    });
    const link = within(dialog).getByRole('link', { name: 'Download' });
    expect(link).toHaveAttribute('download', 'notes.TXT');
    const url = link.getAttribute('href');
    await user.click(within(dialog).getByRole('button', { name: 'Close preview' }));
    expect(dialog).not.toBeInTheDocument();
    expect(revoke).toHaveBeenCalledWith(url);
  });

  it('renders Markdown without running markup or loading remote images', async () => {
    const user = userEvent.setup();
    show('readme.md', '# Overview\n\n![image](https://example.invalid/a.jpg)\n\n<script>evil()</script>');
    await user.click(screen.getByRole('button', { name: 'readme.md' }));
    expect(await screen.findByRole('heading', { name: 'Overview' })).toBeInTheDocument();
    const dialog = screen.getByRole('dialog');
    expect(dialog.querySelector('script,img')).toBeNull();
    await user.click(screen.getByRole('button', { name: 'Plain text' }));
    expect(dialog.querySelector('pre')).toHaveTextContent('# Overview');
  });

  it('uses a local PDF URL and leaves the gateway credential out of the frame', async () => {
    show('guide', '%PDF-1.7', 'application/pdf');
    fireEvent.click(screen.getByRole('button', { name: 'guide' }));
    await waitFor(() => expect(document.querySelector('iframe[title="guide"]'))
      .toHaveAttribute('src', expect.stringMatching(/^blob:/)));
  });

  it('cancels the response stream at the text limit and downloads the original separately', async () => {
    const cancel = vi.fn();
    const response = new Response(new ReadableStream({
      start(controller) { controller.enqueue(new Uint8Array(previewLimit('text') + 1).fill(65)); },
      cancel,
    }));
    show('big.log', response);
    fireEvent.click(screen.getByRole('button', { name: 'big.log' }));
    expect(await screen.findByText(/Partial preview/)).toBeInTheDocument();
    expect(cancel).toHaveBeenCalledOnce();
    expect(screen.getByRole('button', { name: 'Download' })).toBeInTheDocument();
    expect(screen.queryByRole('link')).toBeNull();
  });

  it('aborts the request on dismissal and keeps unsupported binaries download-only', async () => {
    const { fetch, unmount } = show('file.txt', 'hello');
    fetch.mockImplementation(() => new Promise(() => undefined));
    await act(async () => fireEvent.click(screen.getByRole('button', { name: 'file.txt' })));
    const options = fetch.mock.calls[0][1] as RequestInit;
    fireEvent.click(screen.getByRole('button', { name: 'Close preview' }));
    expect(options.signal?.aborted).toBe(true);
    unmount();
    show('data.bin', 'x');
    expect(screen.getByRole('button', { name: 'data.bin' })).not.toHaveAttribute('aria-haspopup');
  });

  it('falls back to a download after a failed fetch', async () => {
    show('test.txt', new Response('', { status: 404 }));
    fireEvent.click(screen.getByRole('button', { name: 'test.txt' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('Preview unavailable');
    expect(screen.getByRole('button', { name: 'Download' })).toBeEnabled();
  });
});

describe('document readers', () => {
  it('recognizes text by name or MIME, including Chinese encodings', () => {
    expect(documentFormat('file', 'TEXT/PLAIN; charset=UTF-8')).toBe('text');
    expect(documentFormat('index.ts', 'application/octet-stream')).toBe('text');
    expect(documentFormat('index.html', 'text/html')).toBe('text');
    expect(documentFormat('report', 'application/pdf; version=1.7')).toBe('pdf');
    const gbk = new Uint8Array([0xc4, 0xe3, 0xba, 0xc3]);
    expect(readDocument('text', gbk, 'text/plain', false)[0].text).toBe('你好');
    expect(readDocument('text', new Uint8Array([255, 254, 65, 0]), '', false)[0].text).toBe('A');
    expect(() => readDocument('text', new Uint8Array([0]), '', false)).toThrow();
  });

  it('handles quoted separators and newlines and limits large tables', () => {
    const page = readDocument('csv', strToU8('x,y\n"a,b","a\nb"'), '', false)[0];
    expect(page.rows?.[1]).toEqual(['a,b', 'a\nb']);
    const tsv = readDocument('tsv', strToU8('a\tb\n'.repeat(240)), '', false)[0];
    expect(tsv.clipped).toBe(true);
    expect(tsv.rows?.[0]).toEqual(['a', 'b']);
  });

  it('keeps the exact JSON source available alongside the formatted view', () => {
    const raw = '{"title":"test","items":[1,2]}';
    const page = readDocument('json', strToU8(raw), '', false)[0];
    expect(page.text).toBe(raw);
    expect(page.formatted).toContain('\n  "title": "test"');
    expect(readDocument('json', strToU8('{"title":'), '', false)[0].formatted).toBeUndefined();
  });

  it('extracts text, sparse cells and ordered slides from Office files and lists ZIP entries', () => {
    const bytes = zipSync({
      'word/document.xml': strToU8('<w:doc xmlns:w="urn:w"><w:p><w:t>Summary</w:t></w:p></w:doc>'),
      'xl/sharedStrings.xml': strToU8('<sst><si><t>Label</t></si></sst>'),
      'xl/worksheets/sheet1.xml': strToU8('<sheet><row><c r="B1" t="s"><v>0</v></c></row></sheet>'),
      'xl/worksheets/sheet2.xml': strToU8('<sheet><row><c r="A1"><v>42</v></c></row></sheet>'),
      'ppt/slides/slide10.xml': strToU8('<p>Ten</p>'),
      'ppt/slides/slide2.xml': strToU8('<p>Two</p>'),
      'content.xml': strToU8('<body><p>OpenDocument</p></body>'),
    });
    expect(readDocument('docx', bytes, '', false)[0].text).toBe('Summary');
    const sheets = readDocument('xlsx', bytes, '', false);
    expect(sheets[0].rows).toEqual([['', 'Label']]);
    expect(sheets[1].rows).toEqual([['42']]);
    expect(readDocument('pptx', bytes, '', false).map(p => p.text)).toEqual(['Two', 'Ten']);
    expect(readDocument('odt', bytes, '', false)[0].text).toBe('OpenDocument');
    expect(readDocument('zip', bytes, '', false)[0].text).toContain('word/document.xml');
    expect(() => readDocument('docx', bytes, '', true)).toThrow();
  });

  it('rejects oversized XML parts and documents with custom entities', () => {
    const large = zipSync({ 'word/document.xml': new Uint8Array(5 * 1024 * 1024) }, { level: 0 });
    expect(() => readDocument('docx', large, '', false)).toThrow('Document too large');
    const xml = zipSync({ 'content.xml': strToU8('<!DOCTYPE doc><doc/>') });
    expect(() => readDocument('odt', xml, '', false)).toThrow('Unsupported XML');
  });
});
