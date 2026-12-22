import { lazy, Suspense, useState } from 'react';
import { createPortal } from 'react-dom';
import { RiCloseLine, RiDownloadLine, RiFileLine, RiFileTextLine, RiLoader4Line } from 'react-icons/ri';

import { downloadBlob } from '../../api/blobs';
import { ModalDialog } from '../../components/ModalDialog';
import { documentFormat } from './attachmentFormat';

const DocumentViewer = lazy(() => import('./DocumentViewer'));

export interface FileSource {
  blobId: string;
  name: string;
  mimeType: string;
  baseUrl: string;
  adminToken: string | null;
}

export function AttachmentFile({ sizeLabel, ...file }: FileSource & { sizeLabel?: string }) {
  const [open, setOpen] = useState(false);
  const { name, mimeType, blobId, baseUrl, adminToken } = file;
  const format = documentFormat(name, mimeType);
  const description = [name, mimeType, sizeLabel].filter(Boolean).join(' · ');
  const download = () => void downloadBlob(baseUrl, blobId, adminToken, name);
  const close = () => setOpen(false);
  if (!format) {
    return (
      <button type="button" title={description + ' — click to download'} onClick={download}
        className="flex min-w-0 items-center gap-1.5">
        <RiFileLine className="shrink-0 text-sm" />
        <span className="truncate">{name}</span>
        <RiDownloadLine className="shrink-0 text-sm text-ink-soft" />
      </button>
    );
  }
  return (
    <>
      <button type="button" title={description + ' — click to preview'} aria-haspopup="dialog"
        onClick={() => setOpen(true)} className="flex min-w-0 items-center gap-1.5 hover:underline">
        <RiFileTextLine className="shrink-0 text-sm" />
        <span className="truncate">{name}</span>
      </button>
      <button type="button" aria-label={'Download ' + name} title={'Download ' + name} onClick={download}
        className="shrink-0 text-sm text-ink-soft hover:text-ink">
        <RiDownloadLine />
      </button>
      {open && createPortal(
        <ModalDialog label={name} onDismiss={close}>
          <header className="flex shrink-0 items-center gap-2 border-b border-line px-4 py-3">
            <RiFileTextLine className="shrink-0 text-ink-soft" />
            <h2 title={name} className="min-w-0 flex-1 truncate text-sm font-semibold">{name}</h2>
            <button type="button" aria-label="Close preview" data-initial-focus onClick={close}
              className="rounded-md p-1.5 text-ink-soft hover:bg-hover hover:text-ink">
              <RiCloseLine className="text-lg" />
            </button>
          </header>
          <Suspense fallback={<RiLoader4Line className="m-8 animate-spin self-center" />}>
            <DocumentViewer {...file} format={format} download={download} />
          </Suspense>
        </ModalDialog>,
        document.body,
      )}
    </>
  );
}
