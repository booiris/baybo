import { RiDownloadLine, RiFileLine } from 'react-icons/ri';

import { downloadBlob } from '../../api/blobs';
import type { WireAttachment } from '../../api/chatWs';
import { AttachmentImage } from './AttachmentImage';
import { AttachmentMedia, mediaKind } from './AttachmentMedia';

export const ATTACHMENT_PLACEHOLDER = '[attachment]';

export function attachmentName(attachment: WireAttachment) {
  return (attachment.filename?.trim() ?? '') || attachment.mime_type;
}

type BlobSource = { baseUrl: string; adminToken: string | null };

export function StoredAttachment({
  blobId,
  mimeType,
  name,
  kind,
  sizeLabel,
  chipClassName = 'flex max-w-[min(100%,18rem)] items-center gap-1.5 rounded-md border border-line bg-canvas px-2 py-1 text-xs leading-5 hover:bg-hover',
  ...source
}: BlobSource & {
  blobId: string;
  mimeType: string;
  name: string;
  kind: WireAttachment['kind'];
  sizeLabel?: string;
  chipClassName?: string;
}) {
  if (kind === 'image') {
    return <AttachmentImage blobId={blobId} alt={name} {...source} />;
  }
  const media = kind === 'audio' ? 'audio' : mediaKind(mimeType);
  if (media !== null) {
    return <AttachmentMedia blobId={blobId} kind={media} mimeType={mimeType} name={name} {...source} />;
  }
  const description = [name, mimeType, sizeLabel].filter(Boolean).join(' · ');
  return (
    <button
      type="button"
      title={`${description} — click to download`}
      onClick={() => void downloadBlob(source.baseUrl, blobId, source.adminToken, name)}
      className={chipClassName}
    >
      <RiFileLine className="shrink-0 text-sm" />
      <span className="truncate">{name}</span>
      <RiDownloadLine className="shrink-0 text-sm text-ink-soft" />
    </button>
  );
}

export function AttachmentList({ attachments, ...source }: BlobSource & { attachments: WireAttachment[] }) {
  return (
    <div className="flex flex-wrap items-start gap-2">
      {attachments.map((attachment, index) => (
        <StoredAttachment
          key={`${attachment.blob_id}-${String(index)}`}
          blobId={attachment.blob_id}
          mimeType={attachment.mime_type}
          name={attachmentName(attachment)}
          kind={attachment.kind}
          {...source}
        />
      ))}
    </div>
  );
}
