import { useEffect, useState } from 'react';
import ReactMarkdown from 'react-markdown';
import remarkGfm from 'remark-gfm';
import { RiDownloadLine, RiLoader4Line } from 'react-icons/ri';

import { fetchBlobPreview } from '../../api/blobs';
import { CopyTextButton } from '../../components/MarkdownCodeBlock';
import type { FileSource } from './AttachmentFile';
import type { DocumentFormat } from './attachmentFormat';
import { previewLimit, readDocument, type PreviewPage } from './documentPreview';

type Preview =
  | { kind: 'pages'; pages: PreviewPage[]; url?: string }
  | { kind: 'pdf'; url: string }
  | { kind: 'error'; message: string };

const control = 'inline-flex shrink-0 items-center gap-1 rounded-md px-2 py-1 text-xs hover:bg-hover';

function Page({ page, source }: { page: PreviewPage; source: boolean }) {
  return (
    <div tabIndex={0} className="min-h-32 flex-1 overflow-auto overscroll-contain">
      {page.text.length === 0 ? (
        <p className="p-6 text-sm text-ink-soft">No text to display.</p>
      ) : page.markdown === true && !source ? (
        <div className="p-5 text-sm leading-6 break-words [&_a]:underline [&_blockquote]:border-l-2 [&_blockquote]:pl-3 [&_code]:font-mono [&_h1]:text-xl [&_h2]:text-lg [&_h3]:text-base [&_li]:ml-5 [&_ol]:list-decimal [&_pre]:overflow-auto [&_pre]:bg-canvas [&_pre]:p-3 [&_td]:border [&_td]:p-1 [&_th]:border [&_th]:p-1 [&_ul]:list-disc [&>*+*]:mt-3 [&_:is(h1,h2,h3,h4)]:font-semibold">
          <ReactMarkdown remarkPlugins={[remarkGfm]} skipHtml components={{
            img: ({ alt }) => <span>{alt}</span>,
            a: ({ children }) => <span className="text-accent">{children}</span>,
          }}>{page.text}</ReactMarkdown>
        </div>
      ) : page.rows && !source ? (
        <table className="w-full border-collapse text-left text-xs">
          <tbody>{page.rows.map((row, i) => (
            <tr key={i} className="even:bg-canvas">
              {row.map((cell, j) => (
                <td className="max-w-xs min-w-20 border border-line px-3 py-2 align-top break-words whitespace-pre-wrap" key={j}>{cell}</td>
              ))}
            </tr>
          ))}</tbody>
        </table>
      ) : (
        <pre className="p-4 font-mono text-[13px] leading-5 whitespace-pre-wrap [overflow-wrap:anywhere]">
          {source ? page.text : page.formatted ?? page.text}
        </pre>
      )}
    </div>
  );
}

export default function DocumentViewer({ format, name, blobId, baseUrl, adminToken, mimeType, download }: FileSource & {
  format: DocumentFormat;
  download: () => void;
}) {
  const [preview, setPreview] = useState<Preview>();
  const [source, setSource] = useState(false);
  const [index, setIndex] = useState(0);
  useEffect(() => {
    const controller = new AbortController();
    const { signal } = controller;
    let owned: string | undefined;
    setPreview(undefined);
    setIndex(0);
    async function load() {
      const { bytes, truncated } = await fetchBlobPreview(baseUrl, blobId, adminToken, previewLimit(format), signal);
      if (signal.aborted) return;
      if (format === 'pdf') {
        if (truncated || navigator.pdfViewerEnabled === false) {
          setPreview({ kind: 'error', message: 'Download this PDF to view it.' });
          return;
        }
        if (!new TextDecoder().decode(bytes.subarray(0, 1024)).startsWith('%PDF-')) throw new Error('Invalid PDF');
        owned = URL.createObjectURL(new Blob([bytes], { type: 'application/pdf' }));
        setPreview({ kind: 'pdf', url: owned });
      } else {
        const pages = readDocument(format, bytes, mimeType, truncated);
        if (!truncated) owned = URL.createObjectURL(new Blob([bytes], { type: 'application/octet-stream' }));
        setPreview({ kind: 'pages', pages, url: owned });
      }
    }
    void load().catch(() => {
      if (!signal.aborted) setPreview({ kind: 'error', message: 'Preview unavailable. Try downloading the file.' });
    });
    return () => {
      controller.abort();
      if (owned !== undefined) URL.revokeObjectURL(owned);
    };
  }, [baseUrl, blobId, adminToken, format, mimeType]);

  if (!preview) return <div role="status" aria-label="Loading preview" className="grid h-44 place-items-center">
    <RiLoader4Line className="animate-spin text-lg text-ink-soft" />
  </div>;

  const page = preview.kind === 'pages' ? preview.pages[index] : undefined;
  const label = <><RiDownloadLine />Download</>;
  return (
    <>
      {preview.kind === 'error' ? <p role="alert" className="p-5 text-sm">{preview.message}</p>
        : preview.kind === 'pdf' ? <iframe title={name} src={preview.url} className="h-[70dvh] w-full border-0" />
        : <Page key={index} page={preview.pages[index]} source={source} />}
      {page?.clipped === true && (
        <p className="border-t border-line px-4 py-2 text-xs text-ink-soft">Partial preview. Download for the full file.</p>
      )}
      <footer className="flex shrink-0 items-center gap-2 border-t border-line px-3 py-2">
        {preview.kind === 'pages' && preview.pages.length > 1 ? (
          <select className="min-w-0 truncate text-xs" aria-label="Section" value={index}
            onChange={event => setIndex(Number(event.target.value))}>
            {preview.pages.map((p, i) => <option key={i} value={i}>{p.title}</option>)}
          </select>
        ) : null}
        {page?.markdown === true || page?.rows !== undefined || page?.formatted !== undefined ? (
          <button type="button" onClick={() => setSource(!source)} className={control}>
            {source ? 'Preview' : 'Plain text'}
          </button>
        ) : null}
        <div className="ml-auto flex shrink-0 items-center gap-1">
          {page && <CopyTextButton text={page.text} label="Copy text" className={control + ' text-sm'} />}
          {preview.kind !== 'error' && preview.url !== undefined ? (
            <a download={name} href={preview.url} className={control}>{label}</a>
          ) : (
            <button type="button" onClick={download} className={control}>{label}</button>
          )}
        </div>
      </footer>
    </>
  );
}
