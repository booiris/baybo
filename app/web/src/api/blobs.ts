import { useEffect, useState } from 'react';

async function requestBlob(
  baseUrl: string,
  blobId: string,
  token: string | null,
  signal?: AbortSignal,
  resource: 'original' | 'poster' = 'original',
): Promise<Response> {
  const base = baseUrl.replace(/\/+$/, '');
  const suffix = resource === 'poster' ? '/poster' : '';
  const res = await fetch(`${base}/v1/blobs/${encodeURIComponent(blobId)}${suffix}`, {
    headers: { Authorization: `Bearer ${token ?? ''}` },
    signal,
  });
  if (!res.ok) throw new Error(`blob ${res.status}`);
  if (resource === 'poster' && res.headers.get('content-type') !== 'image/jpeg') {
    throw new Error('Invalid video poster');
  }
  return res;
}

export async function fetchBlob(...args: Parameters<typeof requestBlob>): Promise<Blob> {
  return (await requestBlob(...args)).blob();
}

// The blob endpoint supports resumed downloads (bytes=N-), not a bounded
// range. Cancel as soon as we know the preview is only a prefix.
export async function fetchBlobPreview(
  baseUrl: string, blobId: string, token: string | null, limit: number, signal: AbortSignal,
) {
  const res = await requestBlob(baseUrl, blobId, token, signal);
  if (!res.body) throw new Error('Missing file body');
  const reader = res.body.getReader();
  const parts: Uint8Array[] = [];
  let length = 0;
  let truncated = false;
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      const take = Math.min(value.byteLength, limit - length);
      parts.push(value.subarray(0, take));
      length += take;
      if (take < value.byteLength) {
        truncated = true;
        break;
      }
    }
  } finally {
    await reader.cancel();
  }
  const bytes = new Uint8Array(length);
  let offset = 0;
  for (const part of parts) {
    bytes.set(part, offset);
    offset += part.byteLength;
  }
  return { bytes, truncated };
}

// Attachment URLs belong to the mounted preview. Videos can be large enough
// that retaining them in the page-wide avatar cache would exhaust the tab.
export function useAttachmentUrl(
  blobId: string | null,
  baseUrl: string,
  token: string | null,
  { mimeType, resource }: { mimeType?: string; resource?: 'original' | 'poster' } = {},
) {
  const [url, setUrl] = useState<string | null>(null);
  const [failed, setFailed] = useState(false);
  useEffect(() => {
    setUrl(null);
    setFailed(false);
    if (blobId === null) return;
    const controller = new AbortController();
    let owned: string | undefined;
    void fetchBlob(baseUrl, blobId, token, controller.signal, resource).then(
      (blob) => {
        if (controller.signal.aborted) return;
        const media = mimeType !== undefined && blob.type !== mimeType
          ? blob.slice(0, blob.size, mimeType)
          : blob;
        owned = URL.createObjectURL(media);
        setUrl(owned);
      },
      () => {
        if (!controller.signal.aborted) setFailed(true);
      },
    );
    return () => {
      controller.abort();
      if (owned !== undefined) URL.revokeObjectURL(owned);
    };
  }, [baseUrl, blobId, token, mimeType, resource]);
  return { url, failed };
}

/// The URLs are cached for the life of the page and never revoked. One
/// avatar is drawn on every card its owner holds, on every comment it wrote
/// and again in the roster; revoking on unmount would refetch the same bytes
/// once per drawing, and would hand a still-mounted `<img>` a URL that had
/// just been invalidated. What is retained is one object URL per distinct
/// blob — bounded by the size of the team.
const loaded = new Map<string, Promise<string>>();

/// Fetch a blob once and keep its object URL. Rejects if the blob is missing
/// or the fetch fails; the failure is *not* remembered, so a transient 500
/// does not blank an avatar until reload.
export async function blobObjectUrl(
  baseUrl: string,
  blobId: string,
  token: string | null,
): Promise<string> {
  const base = (baseUrl || '').replace(/\/+$/, '');
  const key = `${base}|${blobId}`;
  const already = loaded.get(key);
  if (already !== undefined) return already;
  const pending = fetchBlob(base, blobId, token).then((blob) => URL.createObjectURL(blob));
  loaded.set(key, pending);
  void pending.catch(() => loaded.delete(key));
  return pending;
}

/// Upload bytes and get back the id that names them.
///
/// A raw `fetch` rather than a generated client call: `/v1/blobs` is on the
/// channel router, co-hosted on the admin listener, and is not in
/// `docs/openapi.json` at all — so there is no typed method to call and
/// regenerating the spec will not produce one.
///
/// `owner` stamps the blob's `uploader_identity`. It is written once, at
/// upload, and can never be filled in later, which is the whole reason to
/// pass it now: nothing reclaims board blobs today, and a blob stored
/// without an owner could not be reclaimed even once something does.
export async function uploadBlob(
  baseUrl: string,
  token: string | null,
  file: File,
  owner?: { projectId: string },
): Promise<{ blobId: string; mime: string }> {
  const base = (baseUrl || '').replace(/\/+$/, '');
  const mime = file.type || 'application/octet-stream';
  const res = await fetch(`${base}/v1/blobs`, {
    method: 'POST',
    headers: {
      Authorization: `Bearer ${token ?? ''}`,
      'content-type': mime,
      ...(owner === undefined ? {} : { 'x-baybo-project': owner.projectId }),
    },
    body: file,
  });
  if (!res.ok) throw new Error(`upload failed: ${res.status}`);
  const data = (await res.json()) as { blob_id: string };
  return { blobId: data.blob_id, mime };
}

/// Save a blob to disk under a real name.
///
/// The blob endpoint requires a bearer even for downloads, so a plain link
/// to the gateway would download a 401 response.
export async function downloadBlob(
  baseUrl: string,
  blobId: string,
  token: string | null,
  filename: string,
): Promise<void> {
  const url = URL.createObjectURL(await fetchBlob(baseUrl, blobId, token));
  const link = document.createElement('a');
  link.href = url;
  link.download = filename;
  document.body.appendChild(link);
  link.click();
  link.remove();
  // After the click has been dispatched, not before: revoking synchronously
  // cancels the download in some browsers. One macrotask is enough.
  setTimeout(() => {
    URL.revokeObjectURL(url);
  }, 0);
}

/// One blob, for a component that draws exactly one. Null while loading, on
/// failure, and without a blob id — callers render their own fallback.
export function useBlobUrl(
  blobId: string | null | undefined,
  baseUrl: string,
  token: string | null,
): string | null {
  const [url, setUrl] = useState<string | null>(null);
  useEffect(() => {
    setUrl(null);
    if (blobId == null || blobId === '') return;
    let alive = true;
    void blobObjectUrl(baseUrl, blobId, token).then(
      (resolved) => {
        if (alive) setUrl(resolved);
      },
      () => {
        // Callers render their fallback.
      },
    );
    return () => {
      alive = false;
    };
  }, [blobId, baseUrl, token]);
  return url;
}
