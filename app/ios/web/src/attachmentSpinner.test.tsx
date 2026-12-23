import { readFileSync } from "node:fs";
import { act, fireEvent, render, within } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import "./i18n";
import { AttachmentBubble, ImageDimsContext } from "./attachments";
import type { WireAttachment } from "./types";

vi.mock("./bridge", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./bridge")>()),
  blobObjectUrl: async () => "blob:image",
  queryFileState: vi.fn(),
  queryAudioState: vi.fn(),
}));

const styles = readFileSync("src/styles.css", "utf8");

afterEach(() => vi.unstubAllGlobals());

function row(attachment: WireAttachment, size?: [number, number]) {
  const { container } = render(
    <>
      <style>{styles}</style>
      <div className="msg-group" data-cv="done">
        <ImageDimsContext.Provider value={{ get: () => size, record: vi.fn() }}>
          <AttachmentBubble attachment={attachment} connEpoch={1} />
        </ImageDimsContext.Provider>
      </div>
    </>,
  );
  return container.querySelector<HTMLElement>(".msg-group")!;
}

it.each([false, true])("keeps the image row visible until decode (restored size: %s)", async (sized) => {
  vi.stubGlobal("URL", { revokeObjectURL: vi.fn() });
  const group = row(
    { kind: "image", blob_id: "img", mime_type: "image/png", size: 123 },
    sized ? [640, 480] : undefined,
  );
  const image = await within(group).findByRole("img");
  expect(group.querySelector(".attachment-spinner")).not.toBeNull();
  expect(getComputedStyle(group).contentVisibility).toBe("visible");
  fireEvent.load(image);
  expect(group.querySelector(".attachment-spinner")).toBeNull();
  expect(getComputedStyle(group).contentVisibility).toBe("auto");
});

it.each(["file", "audio"] as const)("keeps only a downloading %s row visible", (kind) => {
  const group = row({ kind, blob_id: "file", mime_type: "application/octet-stream", size: 123 });
  const push = (state: "loading" | "failed") =>
    act(() => window.baybo.fileState({ blobId: "file", state }));
  expect(getComputedStyle(group).contentVisibility).toBe("auto");
  push("loading");
  expect(group.querySelector(".file-spinner")).not.toBeNull();
  expect(getComputedStyle(group).contentVisibility).toBe("visible");
  push("failed");
  expect(getComputedStyle(group).contentVisibility).toBe("auto");
});
