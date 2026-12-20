import { RiDownloadLine, RiFileLine } from 'react-icons/ri';

import { downloadBlob } from '../../api/blobs';
import type { WireAttachment } from '../../api/chatWs';
import { AttachmentImage } from './AttachmentImage';

export const ATTACHMENT_PLACEHOLDER = '[attachment]';

export function attachmentName(attachment: WireAttachment) {
  return (attachment.filename?.trim() ?? '') || attachment.mime_type;
}

export function AttachmentList({
  attachments,
  baseUrl,
  adminToken,
}: {
  attachments: WireAttachment[];
  baseUrl: string;
  adminToken: string | null;
}) {
  return (
    <div className="flex flex-wrap items-start gap-2">
      {attachments.map((attachment, index) => {
        const name = attachmentName(attachment);
        return attachment.kind === 'image' ? (
          <AttachmentImage
            key={`${attachment.blob_id}-${String(index)}`}
            blobId={attachment.blob_id}
            alt={name}
            baseUrl={baseUrl}
            adminToken={adminToken}
          />
        ) : (
          <button
            key={`${attachment.blob_id}-${String(index)}`}
            type="button"
            title={`${name} · ${attachment.mime_type} — click to download`}
            onClick={() => {
              void downloadBlob(baseUrl, attachment.blob_id, adminToken, name);
            }}
            className="flex max-w-[min(100%,18rem)] items-center gap-1.5 rounded-md border border-line bg-canvas px-2 py-1 text-xs leading-5 hover:bg-hover"
          >
            <RiFileLine className="shrink-0 text-sm" />
            <span className="truncate">{name}</span>
            <RiDownloadLine className="shrink-0 text-sm text-ink-soft" />
          </button>
        );
      })}
    </div>
  );
}
