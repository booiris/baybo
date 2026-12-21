import { act, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import "./i18n";
import { AttachmentBubble } from "./attachments";
import { downloadFile, playVideo, queryFileState, requestVideoPoster } from "./bridge";
import type { WireAttachment } from "./types";

vi.mock("./bridge", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./bridge")>()),
  downloadFile: vi.fn(),
  playVideo: vi.fn(),
  queryFileState: vi.fn(),
  requestVideoPoster: vi.fn(),
}));

const clip: WireAttachment = {
  kind: "file",
  blob_id: "sha256:clip.token",
  mime_type: "video/mp4",
  filename: "clip.mp4",
  size: 4096,
  duration_ms: 3000,
};
const blobId = clip.blob_id;

beforeEach(() => {
  vi.clearAllMocks();
  URL.revokeObjectURL = vi.fn();
  vi.mocked(requestVideoPoster).mockResolvedValue({
    url: "blob:poster", width: 640, height: 480, durationMs: 0,
  });
});

afterEach(() => vi.unstubAllGlobals());

it("gets an uncached video's poster on visibility, without a tap or autoplay", async () => {
  let enter!: () => void;
  vi.stubGlobal("IntersectionObserver", class {
    constructor(callback: (entries: { isIntersecting: boolean }[]) => void, options: IntersectionObserverInit) {
      expect(options.rootMargin).toBe("0px");
      enter = () => callback([{ isIntersecting: true }]);
    }
    observe() {}
    disconnect() {}
  });
  const { container, unmount } = render(<AttachmentBubble attachment={clip} connEpoch={1} />);
  expect(queryFileState).not.toHaveBeenCalled();
  await act(async () => enter());
  expect(queryFileState).toHaveBeenCalledWith(blobId);
  act(() => window.baybo.fileState({ blobId, state: "idle" }));
  expect(requestVideoPoster).toHaveBeenCalledWith(blobId, clip.filename, clip.mime_type);
  expect(container.querySelector(".video-poster")).toHaveAttribute("src", "blob:poster");
  expect(screen.getByText("0:03 · 4 KB")).toBeInTheDocument();
  expect(downloadFile).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Download video" }));
  expect(downloadFile).toHaveBeenCalledExactlyOnceWith(blobId);
  act(() => window.baybo.fileState({ blobId, state: "loading", loaded: 2048 }));
  expect(screen.getByText("2 KB / 4 KB")).toBeInTheDocument();
  await act(async () => window.baybo.fileState({ blobId, state: "ready" }));
  expect(requestVideoPoster).toHaveBeenCalledOnce();
  expect(container.querySelector(".video-poster")).toHaveAttribute("src", "blob:poster");
  expect(playVideo).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Play video" }));
  expect(playVideo).toHaveBeenCalledWith(blobId, clip.filename, clip.mime_type);
  unmount();
  expect(URL.revokeObjectURL).toHaveBeenCalledWith("blob:poster");
});

it("keeps a cached clip playable when no frame is usable", async () => {
  vi.mocked(requestVideoPoster).mockRejectedValueOnce(new Error("no visible frame"));
  const { container } = render(<AttachmentBubble attachment={clip} connEpoch={1} />);
  await act(async () => window.baybo.fileState({ blobId, state: "ready" }));
  expect(downloadFile).not.toHaveBeenCalled();
  expect(requestVideoPoster).toHaveBeenCalledOnce();
  expect(container.querySelector(".video-poster")).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "Play video" }));
  expect(playVideo).toHaveBeenCalledOnce();
});

it("leaves non-video downloads to the user", () => {
  render(<AttachmentBubble attachment={{ ...clip, mime_type: "application/pdf" }} connEpoch={1} />);
  act(() => window.baybo.fileState({ blobId, state: "idle" }));
  expect(downloadFile).not.toHaveBeenCalled();
});
