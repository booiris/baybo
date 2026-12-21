import { useEffect, useRef, useState } from 'react';
import { RiDownloadLine, RiLoader4Line, RiPlayFill } from 'react-icons/ri';

import { downloadBlob, useAttachmentUrl } from '../../api/blobs';

type MediaKind = 'audio' | 'video';

export function mediaKind(mimeType: string): MediaKind | null {
  const mime = mimeType.toLowerCase();
  if (mime.startsWith('audio/')) return 'audio';
  if (mime.startsWith('video/')) return 'video';
  return null;
}

function Player({ kind, name, url, poster }: {
  kind: MediaKind;
  name: string;
  url: string;
  poster: string | null;
}) {
  const video = useRef<HTMLVideoElement>(null);
  const [failed, setFailed] = useState(false);
  useEffect(() => {
    // The video mounts only after a click. Keep the native controls available
    // if the browser expires user activation during the authenticated fetch.
    void video.current?.play().catch(() => {});
  }, []);
  if (failed) return null;
  const props = { 'aria-label': name, src: url, controls: true, onError: () => setFailed(true) };
  return kind === 'audio' ? (
    <audio {...props} preload="metadata" className="block w-80 max-w-full" />
  ) : (
    <video
      {...props}
      ref={video}
      poster={poster ?? undefined}
      playsInline
      className="block max-h-96 max-w-full"
    />
  );
}

export function AttachmentMedia({
  kind,
  blobId,
  mimeType,
  name,
  previewUrl,
  baseUrl,
  adminToken,
}: {
  kind: MediaKind;
  blobId: string;
  mimeType: string;
  name: string;
  previewUrl?: string;
  baseUrl: string;
  adminToken: string | null;
}) {
  const root = useRef<HTMLDivElement>(null);
  const [visible, setVisible] = useState(typeof IntersectionObserver === 'undefined');
  const [playRequested, setPlayRequested] = useState(false);
  useEffect(() => {
    if (visible || !root.current) return;
    const observer = new IntersectionObserver((entries) => {
      if (entries.some((e) => e.isIntersecting)) setVisible(true);
    });
    observer.observe(root.current);
    return () => observer.disconnect();
  }, [visible]);

  const { url: poster } = useAttachmentUrl(
    visible && kind === 'video' ? blobId : null, baseUrl, adminToken, { resource: 'poster' },
  );
  const loadOriginal = kind === 'video' ? playRequested : visible;
  const { url: fetched, failed } = useAttachmentUrl(
    loadOriginal && previewUrl === undefined ? blobId : null, baseUrl, adminToken, { mimeType },
  );
  const url = previewUrl ?? fetched;
  const loading = loadOriginal && url === null && !failed;
  const download = (
    <>
      <RiDownloadLine className="shrink-0 text-sm" />
      <span className="truncate">{name}</span>
    </>
  );
  const downloadClass = 'flex w-full items-center gap-1.5 px-2 py-1 text-xs text-ink-soft hover:bg-hover';

  return (
    <div
      ref={root}
      className="w-fit max-w-[min(100%,24rem)] overflow-hidden rounded-md border border-line bg-canvas"
    >
      {loadOriginal && url !== null ? (
        <Player key={url} kind={kind} url={url} name={name} poster={poster} />
      ) : kind === 'video' && !failed ? (
        <button
          type="button"
          aria-label={`Play ${name}`}
          disabled={loading}
          onClick={() => setPlayRequested(true)}
          className="group/play relative flex max-w-full items-center justify-center"
        >
          {poster !== null ? (
            <img src={poster} alt="" className="block max-h-96 max-w-full" />
          ) : (
            <span className="aspect-video w-80 max-w-full" />
          )}
          <span className="absolute rounded-full bg-black/55 p-2 text-white group-hover/play:bg-black/75">
            {loading ? <RiLoader4Line className="animate-spin text-3xl" /> : <RiPlayFill className="text-3xl" />}
          </span>
        </button>
      ) : !failed ? (
        <div role="status" aria-label={`Loading ${name}`} className="grid h-14 w-80 max-w-full place-items-center">
          <RiLoader4Line className="animate-spin text-lg text-ink-soft" />
        </div>
      ) : null}
      {url !== null ? (
        <a href={url} download={name} title={`Download ${name}`} className={downloadClass}>
          {download}
        </a>
      ) : (
        <button
          type="button"
          title={`Download ${name}`}
          disabled={loading}
          onClick={() => void downloadBlob(baseUrl, blobId, adminToken, name)}
          className={downloadClass}
        >
          {download}
        </button>
      )}
    </div>
  );
}
