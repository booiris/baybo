import { act, fireEvent, render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import type { WireAttachment } from '../../api/chatWs';
import { installObjectUrls } from '../../test/domGaps';
import { AttachmentList } from './AttachmentList';

const url = 'blob:clip';
installObjectUrls(url);
const fetchBlob = vi.fn();
const original = 'https://gateway/v1/blobs/sha256%3Aclip.token';

function show(overrides: Partial<WireAttachment> = {}) {
  const clip: WireAttachment = {
    kind: 'file',
    blob_id: 'sha256:clip.token',
    mime_type: 'video/mp4',
    filename: 'clip.mp4',
    size: 2048,
    ...overrides,
  };
  return render(
    <AttachmentList attachments={[clip]} baseUrl="https://gateway/" adminToken="test" />,
  );
}

beforeEach(() => {
  fetchBlob.mockReset().mockResolvedValue({
    ok: true,
    headers: new Headers({ 'content-type': 'image/jpeg' }),
    blob: async () => new Blob(['bytes'], { type: 'application/octet-stream' }),
  });
  vi.stubGlobal('fetch', fetchBlob);
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe('media attachments', () => {
  it('waits for visibility, fetches with the bearer and releases the URL on unmount', async () => {
    let enter!: () => void;
    vi.stubGlobal('IntersectionObserver', class {
      constructor(callback: (entries: { isIntersecting: boolean }[]) => void) {
        enter = () => callback([{ isIntersecting: true }]);
      }
      observe() {}
      disconnect() {}
    });
    const revoke = vi.spyOn(URL, 'revokeObjectURL');
    const { unmount } = show({ mime_type: 'VIDEO/MP4' });
    expect(fetchBlob).not.toHaveBeenCalled();
    await act(async () => enter());
    expect(screen.getByRole('button', { name: 'Play clip.mp4' }).querySelector('img'))
      .toHaveAttribute('src', url);
    expect(screen.queryByLabelText('clip.mp4')).toBeNull();
    expect(fetchBlob).toHaveBeenCalledExactlyOnceWith(original + '/poster', {
      headers: { Authorization: 'Bearer test' },
      signal: expect.any(AbortSignal),
    });
    unmount();
    expect(revoke).toHaveBeenCalledWith(url);
  });

  it.each([true, false])('waits for a click to fetch and play (poster available %s)', async (available) => {
    if (!available) fetchBlob.mockResolvedValueOnce({ ok: false, status: 422 });
    const user = userEvent.setup();
    const play = vi.spyOn(HTMLMediaElement.prototype, 'play').mockResolvedValue();
    const { container } = show();
    await act(async () => {});
    expect(fetchBlob.mock.calls.map(([path]) => path)).toEqual([original + '/poster']);
    expect(container.querySelector('video')).toBeNull();
    expect(Boolean(container.querySelector('img'))).toBe(available);
    expect(play).not.toHaveBeenCalled();
    await user.click(screen.getByRole('button', { name: 'Play clip.mp4' }));
    const video = await screen.findByLabelText<HTMLVideoElement>('clip.mp4');
    expect(video).toHaveAttribute('src', url);
    expect(video).toHaveAttribute('playsinline');
    expect(video.controls).toBe(true);
    expect(play).toHaveBeenCalledOnce();
    expect(screen.getByRole('link', { name: 'clip.mp4' })).toHaveAttribute('href', url);
    expect(fetchBlob.mock.calls.map(([path]) => path)).toEqual([original + '/poster', original]);
  });

  it.each([
    ['audio', 'audio/mpeg'],
    ['file', 'audio/wav'],
  ] as const)('provides audio controls for %s with %s and keeps the download on decode error', async (kind, mime) => {
    show({ kind, mime_type: mime, filename: 'voice' });
    const audio = await screen.findByLabelText('voice');
    expect(audio.tagName).toBe('AUDIO');
    expect(audio).toHaveAttribute('controls');
    expect(audio).not.toHaveAttribute('autoplay');
    fireEvent.error(audio);
    expect(audio).not.toBeInTheDocument();
    const download = screen.getByRole('link', { name: 'voice' });
    expect(download).toHaveAttribute('href', url);
    expect(download).toHaveAttribute('download', 'voice');
    expect(fetchBlob).toHaveBeenCalledOnce();
  });

  it('keeps a named download button if the original request fails', async () => {
    const user = userEvent.setup();
    show();
    fetchBlob.mockResolvedValueOnce({ ok: false, status: 503 });
    await user.click(screen.getByRole('button', { name: 'Play clip.mp4' }));
    expect(screen.queryByRole('button', { name: 'Play clip.mp4' })).toBeNull();
    expect(screen.getByRole('button', { name: 'clip.mp4' })).toBeEnabled();
  });
});
