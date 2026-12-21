import { useState } from 'react';
import { RiImageLine, RiLoader4Line } from 'react-icons/ri';

import { useAttachmentUrl } from '../../api/blobs';
import { ImageLightbox } from './ImageLightbox';

// Renders a blob-backed image attachment. `<img>` can't carry the
// Authorization header, so we fetch the blob ourselves and hand the bitmap to
// the tag as an object URL.
//
// The thumbnail is height-capped, so a tall portrait lands only ~130px wide —
// clicking it opens the full-screen `ImageLightbox` on the same object URL
// (no second download), which is where the image is actually legible.
export function AttachmentImage({
  blobId,
  alt,
  mimeType,
  baseUrl,
  adminToken,
}: {
  blobId: string;
  alt: string;
  mimeType?: string;
  baseUrl: string;
  adminToken: string | null;
}) {
  const { url, failed } = useAttachmentUrl(blobId, baseUrl, adminToken, { mimeType });
  const [viewing, setViewing] = useState<string | null>(null);

  if (failed) {
    return (
      <span className="flex items-center gap-1.5 px-2 py-1 bg-canvas border border-line rounded-md text-[0.7rem] max-w-full">
        <RiImageLine className="text-sm shrink-0" />
        <span className="truncate">{alt}</span>
      </span>
    );
  }
  if (url === null) {
    return (
      <div className="flex items-center justify-center h-24 w-24 bg-canvas border border-line rounded-md">
        <RiLoader4Line className="text-lg animate-spin text-ink-soft" />
      </div>
    );
  }
  return (
    <>
      <button
        type="button"
        onClick={() => setViewing(url)}
        title={`View ${alt}`}
        className="block p-0 border-0 bg-transparent rounded-md cursor-zoom-in max-w-full"
      >
        <img
          src={url}
          alt={alt}
          className="max-h-48 max-w-full rounded-md border border-line object-contain"
        />
      </button>
      {viewing === url ? <ImageLightbox url={url} alt={alt} onClose={() => setViewing(null)} /> : null}
    </>
  );
}
