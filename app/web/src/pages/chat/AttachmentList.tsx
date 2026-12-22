import type { WireAttachment } from '../../api/chatWs';
import { AttachmentFile } from './AttachmentFile';
import { AttachmentImage } from './AttachmentImage';
import { AttachmentMedia, mediaKind } from './AttachmentMedia';
import { mediaMime } from './attachmentFormat';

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
  const mime = mediaMime(name, mimeType);
  if (kind === 'image' || mime.toLowerCase().startsWith('image/')) {
    return <AttachmentImage blobId={blobId} alt={name} mimeType={mime} {...source} />;
  }
  const media = kind === 'audio' ? 'audio' : mediaKind(mime);
  if (media !== null) {
    return <AttachmentMedia blobId={blobId} kind={media} mimeType={mime} name={name} {...source} />;
  }
  return (
    <span className={chipClassName}>
      <AttachmentFile blobId={blobId} name={name} mimeType={mimeType} sizeLabel={sizeLabel} {...source} />
    </span>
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
