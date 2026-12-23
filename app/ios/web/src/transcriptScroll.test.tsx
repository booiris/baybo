import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, render } from "@testing-library/react";
import { Profiler } from "react";
import { I18nextProvider } from "react-i18next";

import i18n from "./i18n";
import { Transcript } from "./Transcript";
import type { ReadingPosition } from "./bridge";
import {
  HTML_PREVIEW_MAXIMIZED_CLASS,
  parkedThreadShift,
  parkThread,
  unparkThread,
} from "./htmlPreviewProtocol";
import type { PersistedState, Row, TranscriptRowItem } from "./types";

/// The scroll model, under a fake layout.
///
/// Every other suite here exercises pure reducers because jsdom has no layout —
/// `scrollHeight` is 0, `getBoundingClientRect` is all zeros, and every
/// follow/pin/anchor branch in `<Transcript>` degenerates to a no-op. So the one
/// half of this component that is nothing BUT those branches had no test at all,
/// and the regression it now pins is what that costs: a `sync_page` REPLACE
/// landing on a reader parked up in history threw away the pages they had
/// scrolled up for and slammed them to the newest edge.
///
/// The stubs below are the smallest layout that makes those branches mean
/// something: the document scrolls, every row of the log is `ROW_H` tall, and a
/// row's rect follows from its index. That is enough for the arithmetic under
/// test — `prevScrollTop + (scrollHeight - prevScrollHeight)` for a prepend, and
/// `top - anchor.top` for a REPLACE — to be exercised for real. It is NOT a
/// WKWebView: momentum, rubber-band overscroll and the UI-process scroll thread
/// are all outside what this can say anything about.

const VIEW = 800;
const ROW_H = 120;

let scrollTop = 0;
/// The live row height. A width change is modelled as every row rewrapping to
/// a new height at once, which is what moves rows under a parked reader.
let rowH = ROW_H;
/// The width the ResizeObserver reports for `.chat-log`'s content box.
let logWidth = 350;
let roCallbacks: (() => void)[] = [];
let realRect: typeof Element.prototype.getBoundingClientRect;

function logEl(): Element | null {
  return document.querySelector(".chat-log");
}

/// Every direct child of `.chat-log` — rows, the paging spinner, the "load
/// earlier" button — is one `ROW_H` band, so the document's height and any row's
/// position both fall out of the child list.
function rowIndex(el: Element): number {
  const log = logEl();
  return log === null ? -1 : Array.prototype.indexOf.call(log.children, el);
}

function contentHeight(): number {
  const log = logEl();
  return log === null ? VIEW : Math.max(VIEW, log.children.length * rowH);
}

function maxScroll(): number {
  return Math.max(0, contentHeight() - VIEW);
}

function rowIds(): string[] {
  return [...document.querySelectorAll("[data-row-id]")].map(
    (el) => el.getAttribute("data-row-id") ?? "",
  );
}

/// The row under the top of the viewport — what `captureRowAnchor` reads, and
/// what a reader parked in history must still be looking at afterwards.
function rowAtViewportTop(): string | null {
  for (const el of document.querySelectorAll("[data-row-id]")) {
    if (el.getBoundingClientRect().bottom > 0) return el.getAttribute("data-row-id");
  }
  return null;
}

function installLayout(): void {
  scrollTop = 0;
  rowH = ROW_H;
  logWidth = 350;
  // jsdom leaves `scrollingElement` null in its default (quirks) document, which
  // alone makes every scroll op in the component a no-op.
  Object.defineProperty(document, "scrollingElement", {
    configurable: true,
    get: () => document.documentElement,
  });
  Object.defineProperty(document.documentElement, "scrollHeight", {
    configurable: true,
    get: () => contentHeight(),
  });
  Object.defineProperty(document.documentElement, "clientHeight", {
    configurable: true,
    get: () => VIEW,
  });
  Object.defineProperty(document.documentElement, "scrollTop", {
    configurable: true,
    get: () => scrollTop,
    set: (v: number) => {
      const next = Math.min(Math.max(0, v), maxScroll());
      if (next === scrollTop) return;
      scrollTop = next;
      window.dispatchEvent(new Event("scroll"));
    },
  });
  // jsdom ships no `scrollIntoView` at all, so a jump throws rather than
  // scrolling. Model it the way the fake layout already models everything else:
  // a row's position IS its index, so parking one at the top of the viewport is
  // a scrollTop write — which also makes the landing assertable.
  Element.prototype.scrollIntoView = function (this: Element): void {
    const i = rowIndex(this);
    if (i < 0) return;
    document.documentElement.scrollTop = i * rowH;
  };
  realRect = Element.prototype.getBoundingClientRect;
  Element.prototype.getBoundingClientRect = function (this: Element): DOMRect {
    const i = rowIndex(this);
    // The thread's box reports the width it was laid out at, as WebKit's does:
    // `holdPlaceAcrossWidth` drops a scroll capture taken in the frame the
    // width changed by comparing it, and at jsdom's constant 0 a frame that
    // lands after `rewrap` (a loaded runner) captured the rewrapped layout.
    if (i < 0 && this.classList.contains("chat-log")) {
      return {
        top: 0,
        bottom: 0,
        height: 0,
        left: 0,
        right: logWidth,
        width: logWidth,
        x: 0,
        y: 0,
        toJSON: () => ({}),
      } as DOMRect;
    }
    if (i < 0) return realRect.call(this);
    const top = i * rowH - scrollTop;
    return {
      top,
      bottom: top + rowH,
      height: rowH,
      left: 0,
      right: 0,
      width: 0,
      x: 0,
      y: top,
      toJSON: () => ({}),
    } as DOMRect;
  };
}

/// The real ResizeObserver fires after layout on every `.chat-log` growth, and
/// its callback is one of the writes that can slam the log to the bottom — so
/// the tests drive it by hand rather than stubbing it inert.
function installObservers(): void {
  roCallbacks = [];
  vi.stubGlobal(
    "ResizeObserver",
    class {
      cb: () => void;
      constructor(cb: ResizeObserverCallback) {
        this.cb = () => {
          cb(
            [{ contentRect: { width: logWidth } } as ResizeObserverEntry],
            this as unknown as ResizeObserver,
          );
        };
      }
      observe(): void {
        roCallbacks.push(this.cb);
      }
      unobserve(): void {}
      disconnect(): void {
        roCallbacks = roCallbacks.filter((c) => c !== this.cb);
      }
    },
  );
  vi.stubGlobal(
    "IntersectionObserver",
    class {
      observe(): void {}
      unobserve(): void {}
      disconnect(): void {}
    },
  );
}

function row(ordinal: number): Row {
  return {
    id: `m${ordinal}`,
    role: ordinal % 2 === 0 ? "user" : "assistant",
    content: `row ${ordinal}`,
    ordinal,
  };
}

function item(ordinal: number): TranscriptRowItem {
  return {
    id: `m${ordinal}`,
    ordinal,
    kind: "message",
    role: ordinal % 2 === 0 ? "user" : "assistant",
    text: `row ${ordinal}`,
    created_at: "2026-08-01T00:00:00Z",
  };
}

function items(from: number, through: number): TranscriptRowItem[] {
  const out: TranscriptRowItem[] = [];
  for (let o = from; o <= through; o++) out.push(item(o));
  return out;
}

/// A mirror of `count` rows ending at `newest`, with older pages still on the
/// server — the shape every long conversation restores in. `cursor` is the
/// persisted sync watermark: pass it below `newest` to restore a thread whose
/// rows OUTRAN the cursor (which is what makes the next baseline a repair), or
/// `null` for a thread with no watermark at all.
function mirror(count: number, newest: number, cursor: number | null = newest): PersistedState {
  const rows: Row[] = [];
  for (let i = count - 1; i >= 0; i--) rows.push(row(newest - i));
  return {
    messages: rows,
    lastOrdinal: cursor,
    oldestOrdinal: newest - count + 1,
    hasMoreOlder: true,
  };
}

/// Let the mount effects, the deferred-head drain (two rAFs) and any pending
/// commit land, then run the ResizeObserver the way a real growth would.
async function settle(): Promise<void> {
  await act(async () => {
    await new Promise((r) => setTimeout(r, 60));
  });
  act(() => {
    for (const cb of [...roCallbacks]) cb();
  });
  await act(async () => {
    await new Promise((r) => setTimeout(r, 10));
  });
}

async function open(count: number, newest: number, cursor?: number | null): Promise<void> {
  render(
    <I18nextProvider i18n={i18n}>
      <Transcript restored={mirror(count, newest, cursor)} initialConnEpoch={0} />
    </I18nextProvider>,
  );
  await settle();
}

async function pushFrame(frame: Record<string, unknown>): Promise<void> {
  await act(async () => {
    window.baybo.pushFrame(JSON.stringify(frame));
  });
  await settle();
}

/// Model a drag whose first scroll reaches the page before the finger lifts.
async function scrollTo(top: number): Promise<void> {
  await act(async () => {
    window.dispatchEvent(new TouchEvent("touchstart"));
    document.documentElement.scrollTop = top;
    window.dispatchEvent(new Event("touchend"));
  });
  await settle();
}

/// Outbound bridge posts. Without `window.webkit` they degrade to console.log,
/// which is what the dev browser relies on too.
function posts(): Record<string, unknown>[] {
  const spy = console.log as unknown as { mock: { calls: unknown[][] } };
  return spy.mock.calls
    .filter((c) => c[0] === "[baybo bridge]")
    .map((c) => c[1] as Record<string, unknown>);
}

beforeEach(() => {
  installLayout();
  installObservers();
  vi.spyOn(console, "log").mockImplementation(() => {});
});

// Vitest 4's `vi.spyOn` hands back the existing spy when the method is already
// one, so without a restore `posts()` would read every earlier test's bridge
// traffic too.
afterEach(() => {
  Element.prototype.getBoundingClientRect = realRect;
  vi.restoreAllMocks();
});

describe("reopening a conversation with an old outbox entry", () => {
  const send = { msgId: "old-send", text: "after stop", attachments: [] };
  const bubble: Row = { id: send.msgId, role: "user", content: send.text };

  async function reopen(state: PersistedState) {
    render(
      <I18nextProvider i18n={i18n}>
        <Transcript restored={state} initialConnEpoch={0} />
      </I18nextProvider>,
    );
    await settle();
    act(() => window.baybo.userSent(send));
    await settle();
  }

  it("recognizes a send in the unmounted history and keeps it there across repeated attaches", async () => {
    const state = mirror(60, 999);
    state.messages.splice(2, 0, bubble);
    await reopen(state);
    act(() => window.baybo.userSent(send));
    expect(rowIds()).not.toContain(send.msgId);
    expect(document.querySelector(".work-pending")).toBeNull();
    await scrollTo(0);
    expect(rowIds()).toEqual(state.messages.map((r) => r.id));
  });

  it("repairs a duplicate already saved below the reply, even across the first paint split", async () => {
    const state = mirror(60, 999);
    state.messages.splice(2, 0, bubble);
    state.messages.push({ ...bubble, sendState: "sending" });
    await reopen(state);
    expect(rowIds().slice(-1)).toEqual(["m999"]);
    await scrollTo(0);
    expect(rowIds()).toEqual(state.messages.slice(0, -1).map((r) => r.id));
  });

  it("repairs a lone misplaced bubble when a point lookup supplies its ordinal", async () => {
    const state = mirror(12, 999);
    state.messages.splice(2, 1);
    state.messages.push(bubble);
    await reopen(state);
    act(() => window.baybo.sendConfirmed(send.msgId, 990));
    expect(rowIds()).toEqual(["m988", "m989", send.msgId, ...items(991, 999).map((r) => r.id)]);
  });

  it("keeps a failed send in the deferred history when a baseline overlaps the first paint", async () => {
    const state = mirror(60, 999, null);
    state.messages.splice(2, 0, { ...bubble, sendState: "failed" });
    await reopen(state);
    await pushFrame({
      kind: "sync_page", since_ordinal: null, rebased: false, rows: items(950, 999),
      oldest_ordinal: 950, next_cursor: 999, has_more_older: true,
    });
    expect(rowIds()).not.toContain(send.msgId);
    await scrollTo(0);
    expect(rowIds()).toEqual(state.messages.map((r) => r.id));
    expect(document.querySelector('[data-row-id="old-send"] .send-failed')).not.toBeNull();
  });

  it("uses the server position for a delayed send and keeps a new send with identical text", async () => {
    const state = mirror(60, 999);
    state.messages.splice(2, 0, bubble);
    await reopen(state);
    act(() => window.baybo.userSent({ ...send, msgId: "new-send" }));
    await pushFrame({
      kind: "sync_page", since_ordinal: 999, rebased: false,
      rows: [{ ...item(1000), platform_msg_id: send.msgId, text: send.text }],
      oldest_ordinal: 1000, next_cursor: 1000, has_more_older: true,
    });
    // Only the first send has a server position so far.
    expect(rowIds().slice(-2).sort()).toEqual(["new-send", send.msgId]);
    act(() => window.baybo.sendConfirmed("new-send", 1001));
    await scrollTo(0);
    expect(rowIds()).toEqual([...items(940, 999).map((r) => r.id), send.msgId, "new-send"]);
  });

  it("places a stale tail bubble at its server position when an older page proves delivery", async () => {
    const state = mirror(12, 999);
    state.messages.push(bubble);
    await reopen(state);
    await scrollTo(0);
    await pushFrame({
      kind: "history_page",
      rows: [item(985), { ...item(986), platform_msg_id: send.msgId }, item(987)],
      oldest_ordinal: 985,
      has_more: true,
    });
    expect(rowIds()).toEqual(["m985", send.msgId, "m987", ...items(988, 999).map((r) => r.id)]);
  });
});

describe("scroll-up paging holds the viewport", () => {
  it("preserves a reader's position across an automatic send and a shrinking queue", async () => {
    await open(60, 999);
    await scrollTo(maxScroll() - VIEW * 2);
    const before = rowAtViewportTop();
    await pushFrame({ kind: "message", role: "assistant", content: "done" });
    await act(async () => {
      window.baybo.userSent({ msgId: "queued", text: "next", attachments: [], automatic: true });
    });
    await settle();
    expect(rowIds()).toContain("queued");
    expect(rowAtViewportTop()).toBe(before);
    await act(async () => {
      window.baybo.userSent({ msgId: "typed", text: "now", attachments: [] });
    });
    await settle();
    expect(scrollTop).toBe(maxScroll());
  });

  it("keeps following automatic sends when already at the bottom", async () => {
    await open(60, 999);
    await act(async () => {
      window.baybo.userSent({ msgId: "queued", text: "next", attachments: [], automatic: true });
    });
    await settle();
    expect(scrollTop).toBe(maxScroll());
  });

  it("opens a restored thread on its newest rows", async () => {
    await open(60, 999);
    expect(scrollTop).toBe(maxScroll());
  });

  it("keeps deliberate small drags parked while the jump button is still hidden", async () => {
    await open(60, 999);
    for (const gap of [2, 24, 95, 17, 16, 4]) {
      const parked = maxScroll() - gap;
      await scrollTo(parked);
      act(() => window.dispatchEvent(new Event("resize")));
      expect(scrollTop).toBe(parked);
    }
    expect(posts().some((p) => p.type === "jumpVisible" && p.visible === true)).toBe(false);
  });

  it("lets native scrolling leave the bottom even when WebKit cancels touch delivery", async () => {
    await open(60, 999);
    const bottom = maxScroll();
    const write = vi.spyOn(document.documentElement, "scrollTop", "set");
    act(() => {
      window.dispatchEvent(new TouchEvent("touchstart"));
      window.dispatchEvent(new Event("touchcancel"));
      // The UI process can report the edge again before the first off-edge sample.
      for (const gap of [0, 3, 7, 18, 130]) {
        scrollTop = bottom - gap;
        window.dispatchEvent(new Event("scroll"));
      }
    });
    await pushFrame({ kind: "message", role: "assistant", ordinal: 1000, content: "More" });
    expect(write).not.toHaveBeenCalled();
    expect(scrollTop).toBe(bottom - 130);
    expect(posts()).toContainEqual(expect.objectContaining({ type: "jumpVisible", visible: true }));
  });

  it.each(["touchcancel", "touchend"])("does not catch up on %s before a drag's first scroll", async (end) => {
    await open(60, 999);
    const bottom = maxScroll();
    act(() => {
      window.dispatchEvent(new TouchEvent("touchstart", { touches: [{ clientY: 200 } as Touch] }));
      if (end === "touchend") {
        window.dispatchEvent(new TouchEvent("touchmove", { touches: [{ clientY: 245 } as Touch] }));
      }
    });
    await pushFrame({ kind: "message", role: "assistant", ordinal: 1000, content: "More" });
    expect(maxScroll()).toBeGreaterThan(bottom);
    act(() => {
      window.dispatchEvent(new Event(end));
      window.dispatchEvent(new Event("resize"));
    });
    expect(scrollTop).toBe(bottom);
    act(() => { document.documentElement.scrollTop = bottom - 30; });
    expect(scrollTop).toBe(bottom - 30);
  });

  it("catches up to a reply that grew during a stationary hold", async () => {
    await open(60, 999);
    const bottom = maxScroll();
    act(() => window.dispatchEvent(new TouchEvent("touchstart")));
    await pushFrame({ kind: "message", role: "assistant", ordinal: 1000, content: "More" });
    expect(scrollTop).toBe(bottom);
    act(() => window.dispatchEvent(new Event("touchend")));
    expect(scrollTop).toBeGreaterThan(bottom);
    expect(scrollTop).toBe(maxScroll());
  });

  it("does not write back fractional rounding or bottom overscroll on resize", async () => {
    await open(60, 999);
    const write = vi.spyOn(document.documentElement, "scrollTop", "set");
    act(() => {
      for (const gap of [0.5, -8, -1, 0]) {
        scrollTop = maxScroll() - gap;
        window.dispatchEvent(new Event("scroll"));
        window.dispatchEvent(new Event("resize"));
      }
    });
    expect(write).not.toHaveBeenCalled();
  });

  it("lets a cancelled touch interrupt a jump to latest before the next reply", async () => {
    await open(60, 999);
    const bottom = maxScroll();
    await scrollTo(bottom - VIEW);
    const glide = vi.fn();
    Object.defineProperty(document.documentElement, "scrollTo", { configurable: true, value: glide });
    try {
      act(() => window.baybo.jumpToLatest());
      expect(glide).toHaveBeenCalledWith({ top: bottom, behavior: "smooth" });
      act(() => { document.documentElement.scrollTop = bottom - 200; });
      const jumps = () => posts().filter((post) => post.type === "jumpVisible").map((post) => post.visible);
      expect(jumps()).toEqual([false, true, false]);
      act(() => {
        window.dispatchEvent(new TouchEvent("touchstart"));
        window.dispatchEvent(new Event("touchcancel"));
      });
      expect(jumps()).toEqual([false, true, false, true]);
      await pushFrame({ kind: "message", role: "assistant", ordinal: 1000, content: "More" });
      expect(scrollTop).toBe(bottom - 200);
    } finally {
      Reflect.deleteProperty(document.documentElement, "scrollTo");
    }
  });

  it("reports native jump button transitions without committing a transcript render", async () => {
    const commits = vi.fn();
    render(
      <I18nextProvider i18n={i18n}>
        <Profiler id="transcript" onRender={commits}>
          <Transcript restored={mirror(60, 999)} initialConnEpoch={0} />
        </Profiler>
      </I18nextProvider>,
    );
    await settle();
    commits.mockClear();
    for (const gap of [130, 180, 90, 0]) await scrollTo(maxScroll() - gap);
    expect(posts().filter((post) => post.type === "jumpVisible").map((post) => post.visible))
      .toEqual([false, true, false]);
    expect(commits).not.toHaveBeenCalled();
  });

  it("lets momentum stop short of the end and resumes following only on reaching it", async () => {
    await open(60, 999);
    const bottom = maxScroll();
    await scrollTo(bottom - 60);
    act(() => {
      window.dispatchEvent(new TouchEvent("touchstart", { touches: [{ clientY: 200 } as Touch] }));
      window.dispatchEvent(new TouchEvent("touchmove", { touches: [{ clientY: 160 } as Touch] }));
      document.documentElement.scrollTop = bottom - 20;
      window.dispatchEvent(new Event("touchend"));
    });
    act(() => {
      document.documentElement.scrollTop = bottom - 9;
      window.dispatchEvent(new Event("resize"));
    });
    expect(scrollTop).toBe(bottom - 9);
    await pushFrame({ kind: "message", role: "assistant", ordinal: 1000, content: "One more reply" });
    expect(maxScroll()).toBeGreaterThan(bottom);
    expect(scrollTop).toBe(bottom - 9);

    await scrollTo(maxScroll());
    const previousEnd = scrollTop;
    await pushFrame({ kind: "message", role: "assistant", ordinal: 1001, content: "Another reply" });
    expect(scrollTop).toBeGreaterThan(previousEnd);
    expect(scrollTop).toBe(maxScroll());
  });

  it("keeps following when late reflow moves the bottom before the resize observer runs", async () => {
    await open(60, 999);
    const previous = maxScroll();
    expect(scrollTop).toBe(previous);
    act(() => {
      // The markdown gets taller while the offset stays at the previous edge.
      rowH += 10;
      expect(maxScroll()).toBeGreaterThan(previous + 300);
      window.dispatchEvent(new Event("scroll"));
      expect(scrollTop).toBe(previous);
      roCallbacks.forEach((cb) => cb());
    });
    await settle();
    expect(scrollTop).toBe(maxScroll());
    expect(posts().some((p) => p.type === "jumpVisible" && p.visible === true)).toBe(false);
  });

  it("keeps the rows under the reader in place when an older page prepends", async () => {
    await open(60, 999);
    // First scroll-up consumes the withheld mirror head (the reservoir pages
    // in before the network is asked); the wire flow under test starts once
    // the reservoir is dry.
    await scrollTo(0);
    await settle();
    await scrollTo(0);
    expect(posts().some((p) => p.type === "fetchHistory")).toBe(true);

    const before = contentHeight();
    await pushFrame({
      kind: "history_page",
      rows: items(890, 939),
      oldest_ordinal: 890,
      has_more: true,
    });

    // Exactly the height the page added — the reader is looking at the same row.
    expect(scrollTop).toBe(contentHeight() - before);
    expect(scrollTop).toBeLessThan(maxScroll());
  });

  it("holds through a finger that stays down for the whole round trip", async () => {
    await open(60, 999);
    act(() => {
      window.dispatchEvent(new TouchEvent("touchstart"));
    });
    await scrollTo(0);
    await pushFrame({
      kind: "history_page",
      rows: items(890, 939),
      oldest_ordinal: 890,
      has_more: true,
    });
    const held = scrollTop;
    act(() => {
      window.dispatchEvent(new Event("touchend"));
    });
    await settle();
    // The lift must not read the prepend's coordinate shift as "content grew
    // under a reader sitting at the bottom" and catch up to the newest edge.
    expect(scrollTop).toBe(held);
  });
});

/// The turn indicator's box, under a reader sitting at the newest edge.
///
/// `turnActive` is server-driven — it arrives a round trip after the send — so
/// mounting the indicator on it inserted a row a beat AFTER the user's bubble
/// had settled, and the follow pin teleported the thread up for it: a second,
/// unprompted lurch (43px in the real layout; one whole `ROW_H` band here).
/// The box is now claimed by the send itself, in the same commit as the bubble.
describe("the post-send working indicator", () => {
  async function userSent(msgId: string): Promise<void> {
    await act(async () => {
      window.baybo.userSent({ msgId, text: "hi", attachments: [] });
    });
    await settle();
  }

  function pending(): { total: number; reserved: number } {
    return {
      total: document.querySelectorAll(".work-pending").length,
      reserved: document.querySelectorAll(".work-pending.reserved").length,
    };
  }

  it("claims its box with the send, so the turn starting moves nothing", async () => {
    await open(60, 999);
    await userSent("pm-1");
    const settled = scrollTop;

    await pushFrame({ kind: "turn_state", active: true });

    expect(scrollTop).toBe(settled);
  });

  it("holds the claimed box invisible until the turn actually starts", async () => {
    await open(60, 999);
    await userSent("pm-1");
    expect(pending()).toEqual({ total: 1, reserved: 1 });

    await pushFrame({ kind: "turn_state", active: true });

    expect(pending()).toEqual({ total: 1, reserved: 0 });
  });

  it("still shows for a turn this device did not start", async () => {
    await open(60, 999);
    await pushFrame({ kind: "turn_state", active: true });
    expect(pending()).toEqual({ total: 1, reserved: 0 });
  });

  it("retires the reserved box with the send that failed", async () => {
    await open(60, 999);
    await userSent("pm-1");
    await act(async () => {
      window.baybo.sendFailed("pm-1");
    });
    await settle();
    // No turn is coming, so the box must go away — a reserved
    // slot left behind would hold 43px of dead paper for the rest of the thread.
    expect(pending()).toEqual({ total: 0, reserved: 0 });
  });

  it("hands off to the live work block without a second reflow", async () => {
    await open(60, 999);
    await userSent("pm-1");
    await pushFrame({ kind: "turn_state", active: true });
    const settled = scrollTop;

    await pushFrame({ kind: "tool_started", call_id: "t1", tool: "read_file", label: "Read a.rs" });

    // Both are one line of the same 0.75rem chrome, so the swap is 0px in the
    // real layout — and one row in, one row out here.
    expect(pending()).toEqual({ total: 0, reserved: 0 });
    expect(scrollTop).toBe(settled);
  });
});

describe("a REPLACE under a reader parked in history", () => {
  /// Open, page one slice of history in, and park mid-thread — the state the
  /// reported bug fired from.
  async function readingHistory(cursor?: number | null): Promise<void> {
    await open(60, 999, cursor);
    // First scroll-up consumes the withheld mirror head (the reservoir pages
    // in before the network is asked); the wire flow under test starts once
    // the reservoir is dry.
    await scrollTo(0);
    await settle();
    await scrollTo(0);
    await pushFrame({
      kind: "history_page",
      rows: items(890, 939),
      oldest_ordinal: 890,
      has_more: true,
    });
    await scrollTo(ROW_H * 8);
  }

  const rebase = (rows: TranscriptRowItem[], oldest: number) => ({
    kind: "sync_page",
    rows,
    since_ordinal: 999,
    next_cursor: 999,
    rebased: true,
    oldest_ordinal: oldest,
    has_more_older: true,
    compaction_points: [],
  });

  // The scar. `rebased` says only that the difference outran the server's limit
  // — an agentic turn writes hundreds of invisible tool rows, so the scan bound
  // (`SYNC_SCAN_BOUND_MULTIPLIER`) is reached by ordinary use — and here is the
  // newest page instead. Ordinals are not rewritten, so the pages the reader
  // scrolled up for are still true.
  it("keeps the history the reader paged in", async () => {
    await readingHistory();
    const before = rowIds();
    expect(before).toContain("m890");

    await pushFrame(rebase(items(950, 999), 950));

    expect(rowIds()).toEqual(before);
  });

  it("leaves them looking at the same row", async () => {
    await readingHistory();
    const anchor = rowAtViewportTop();
    const at = scrollTop;
    expect(anchor).not.toBeNull();

    await pushFrame(rebase(items(950, 999), 950));

    expect(rowAtViewportTop()).toBe(anchor);
    expect(scrollTop).toBe(at);
    expect(scrollTop).toBeLessThan(maxScroll());
  });

  it("keeps the paging floor, so the next scroll-up asks for the right page", async () => {
    await readingHistory();
    await pushFrame(rebase(items(950, 999), 950));
    await scrollTo(0);

    const fetches = posts().filter((p) => p.type === "fetchHistory");
    expect(fetches[fetches.length - 1]?.beforeOrdinal).toBe(890);
  });

  // The other half of the rule: a reader who never left the newest edge still
  // gets snapped back to it, because that is where they were.
  it("still snaps a reader at the newest edge", async () => {
    await open(60, 999);
    expect(scrollTop).toBe(maxScroll());
    await pushFrame(rebase(items(950, 999), 950));
    expect(scrollTop).toBe(maxScroll());
  });

  const baseline = (rows: TranscriptRowItem[], oldest: number) => ({
    kind: "sync_page",
    rows,
    since_ordinal: null,
    next_cursor: 999,
    rebased: false,
    oldest_ordinal: oldest,
    has_more_older: true,
    compaction_points: [],
  });

  // A cursor-less baseline is a fresh install, or the `refreshRestoredWork`
  // demotion asking the gateway to re-time ONE block. It says nothing against
  // the rows on screen — which is why it must not throw them away. Before this
  // rule it did, once per open, for as long as the mirror held an untimed block.
  it("a cursor-less baseline keeps the history and the reader's place", async () => {
    await readingHistory(null);
    const before = rowIds();
    const anchor = rowAtViewportTop();
    const at = scrollTop;

    await pushFrame(baseline(items(950, 999), 950));

    expect(rowIds()).toEqual(before);
    expect(rowAtViewportTop()).toBe(anchor);
    expect(scrollTop).toBe(at);
  });

  // A REPAIR is the other one: `syncSince` refused a non-null cursor because a
  // rendered row outran it, so the thread may be out of ORDER and the rows it
  // drops are exactly the ones under suspicion.
  it("a repair baseline rebuilds the thread and lands on the newest edge", async () => {
    // Rows up to 999 restored under a cursor of 990 — the shape `syncSince`
    // refuses, so the mount sync goes out as a repair.
    await readingHistory(990);
    expect(rowIds().length).toBeGreaterThan(50);

    await pushFrame(baseline(items(950, 999), 950));

    expect(rowIds()).toEqual(items(950, 999).map((r) => r.id));
    expect(scrollTop).toBe(maxScroll());
  });

  // The cost of keeping the head: the page re-cuts a turn the head already
  // holds. A block cut at its START is flushed `turn_complete: true` — the
  // accumulator only ever learns about a block's END — so the kept half and the
  // page's half both claim to be whole turns, `sameContinuingTurn` declines, and
  // one turn renders as two "Worked" cards. It is sticky: the pair persists into
  // the mirror and `sanitizeRestoredRows` will not heal a head that says
  // complete, so it comes back on every open.
  describe("and the page re-cuts a turn the head still holds", () => {
    const workRow = (id: string, callId: string): Row => ({
      id,
      role: "work",
      steps: [{ kind: "tool", callId, label: `Bash(${callId})`, status: "ok" }],
      active: false,
      startedAt: 1_700_000_000_000,
      elapsedMs: 4_000,
      turnComplete: true,
    });

    const workItem = (id: string, callId: string): TranscriptRowItem => ({
      id,
      ordinal: Number(id.slice(1)),
      kind: "work",
      steps: [{ kind: "tool", call_id: callId, tool: "bash", tool_label: `Bash(${callId})`, tool_status: "ok" }],
      work_started_at: "2026-08-09T10:00:02.000Z",
      work_ended_at: "2026-08-09T10:00:06.000Z",
      turn_complete: true,
    });

    /// A mirror whose newest rows END on the turn's block, with the answer that
    /// closed it at an ordinal the page's window will claim.
    const straddling: PersistedState = {
      messages: [row(940), row(942), row(944), workRow("w946", "c1"), row(956)],
      lastOrdinal: null,
      oldestOrdinal: 940,
      hasMoreOlder: true,
    };

    async function openStraddling(): Promise<void> {
      render(
        <I18nextProvider i18n={i18n}>
          <Transcript restored={straddling} initialConnEpoch={0} />
        </I18nextProvider>,
      );
      await settle();
    }

    it("joins the two halves into one card instead of stacking a second", async () => {
      await openStraddling();
      expect(document.querySelectorAll(".work-ladder")).toHaveLength(1);

      await pushFrame(baseline([workItem("w950", "c2"), item(956)], 950));

      expect(document.querySelectorAll(".work-ladder")).toHaveLength(1);
      // The head's key survives, so the card re-times in place rather than
      // remounting, and it carries both halves' steps.
      expect(rowIds()).toEqual(["m940", "m942", "m944", "w946", "m956"]);
    });

    it("still refuses across a compaction watermark — those halves are two turns", async () => {
      await openStraddling();
      await pushFrame({
        ...baseline([workItem("w950", "c2"), item(956)], 950),
        compaction_points: [{ ordinal: 948, at: "2026-08-09T10:00:04.000Z" }],
      });

      expect(document.querySelectorAll(".work-ladder")).toHaveLength(2);
    });
  });
});

/// Jump-to-ordinal — the search-hit landing.
///
/// The window has no `hasMoreNewer` and every live frame appends to the end, so
/// reaching an old row can only ever mean paging BACKWARD until it is covered.
/// That loop is reply-driven (one `requestHistory` may be in flight at a time),
/// which makes its termination the whole risk: `prependOlder` advances the floor
/// only on a NON-EMPTY page while `hasMoreOlder` can stay true, so "the floor
/// moved" is not a condition anything may rely on.
/// A foldable closing or opening (or Split View) resizes the webview live, and
/// every row rewraps to a new height while `scrollTop` keeps its pixel value.
describe("a width change", () => {
  function topOf(rowId: string): number | null {
    const el = document.querySelector(`[data-row-id="${CSS.escape(rowId)}"]`);
    return el === null ? null : el.getBoundingClientRect().top;
  }

  async function rewrap(height: number, width: number): Promise<void> {
    rowH = height;
    logWidth = width;
    await settle();
  }

  it("keeps a reader parked in history on the row they were reading", async () => {
    await open(60, 999);
    await scrollTo(20 * ROW_H + 30);
    const id = rowAtViewportTop() ?? "";
    const top = topOf(id);

    await rewrap(200, 700);

    expect(rowAtViewportTop()).toBe(id);
    expect(topOf(id)).toBe(top);
  });

  it("holds the row through one resize after another", async () => {
    await open(60, 999);
    await scrollTo(20 * ROW_H + 30);
    const id = rowAtViewportTop() ?? "";
    const top = topOf(id);

    await rewrap(200, 700);
    await rewrap(90, 300);

    expect(rowAtViewportTop()).toBe(id);
    expect(topOf(id)).toBe(top);
  });

  it("does not move a parked reader when only the height changed", async () => {
    await open(60, 999);
    await scrollTo(20 * ROW_H + 30);
    const at = scrollTop;

    await rewrap(ROW_H, 350);

    expect(scrollTop).toBe(at);
  });

  it("keeps a reader at the newest edge on it", async () => {
    await open(60, 999);
    expect(scrollTop).toBe(maxScroll());

    await rewrap(200, 700);

    expect(scrollTop).toBe(maxScroll());
  });
});

describe("jump to a search hit's ordinal", () => {
  function fetches(): number[] {
    return posts()
      .filter((p) => p.type === "fetchHistory")
      .map((p) => p.beforeOrdinal as number);
  }

  async function jumpTo(ordinal: number): Promise<void> {
    await act(async () => {
      window.baybo.jumpToOrdinal(ordinal);
    });
    await settle();
  }

  function ringedRowId(): string | null {
    const ring = document.querySelector(".jump-ring");
    return ring?.closest("[data-row-id]")?.getAttribute("data-row-id") ?? null;
  }

  it("jumps straight to a row already loaded, without asking for a page", async () => {
    await open(60, 999);
    await jumpTo(970);

    expect(fetches()).toEqual([]);
    expect(ringedRowId()).toBe("m970");
  });

  // The trap a naive port walks into. A user row is keyed by its
  // `platform_msg_id`, NOT `m<ordinal>` — the ordinal rides beside the id — so
  // resolving a hit by building `m${ordinal}` finds agent rows and silently
  // misses every user-authored one, which is most of what people search for.
  it("resolves a USER row by its ordinal, not by a reconstructed row id", async () => {
    await open(60, 999);
    await jumpTo(930);

    await pushFrame({
      kind: "history_page",
      rows: [
        {
          id: "pm-abc",
          ordinal: 930,
          kind: "message",
          role: "user",
          text: "数据库迁移怎么做",
          platform_msg_id: "pm-abc",
          created_at: "2026-08-01T00:00:00Z",
        },
        ...items(931, 939),
      ],
      oldest_ordinal: 930,
      has_more: true,
    });

    // The row is addressed by `platform_msg_id`; nothing named `m930` exists,
    // so a jump that built one would find no anchor and quietly do nothing.
    expect(rowIds()).toContain("pm-abc");
    expect(rowIds()).not.toContain("m930");
    expect(ringedRowId()).toBe("pm-abc");
  });

  it("pages backward until the ordinal is covered, then jumps", async () => {
    await open(60, 999);
    await jumpTo(900);

    // One page asked for, from the current floor.
    expect(fetches()).toEqual([940]);
    expect(ringedRowId()).toBeNull();

    await pushFrame({
      kind: "history_page",
      rows: items(890, 939),
      oldest_ordinal: 890,
      has_more: true,
    });

    // Covered now — it lands rather than asking for another page.
    expect(fetches()).toEqual([940]);
    expect(ringedRowId()).toBe("m900");
  });

  it("keeps paging across several pages before it lands", async () => {
    await open(60, 999);
    await jumpTo(850);

    await pushFrame({
      kind: "history_page",
      rows: items(890, 939),
      oldest_ordinal: 890,
      has_more: true,
    });
    expect(ringedRowId()).toBeNull();
    expect(fetches()).toEqual([940, 890]);

    await pushFrame({
      kind: "history_page",
      rows: items(840, 889),
      oldest_ordinal: 840,
      has_more: true,
    });
    expect(ringedRowId()).toBe("m850");
  });

  it("stops at the top of the thread and says so, rather than asking forever", async () => {
    await open(60, 999);
    await jumpTo(1);

    await pushFrame({
      kind: "history_page",
      rows: items(930, 939),
      oldest_ordinal: 930,
      has_more: false,
    });

    expect(fetches()).toEqual([940]);
    expect(document.querySelectorAll(".bubble.notice")).toHaveLength(1);
    expect(ringedRowId()).toBeNull();
  });

  // The infinite loop this design can actually produce: an empty page leaves the
  // floor PUT (`prependOlder`'s own rule) while `has_more` stays true, so every
  // re-entry sees the same un-covered ordinal and the same "there is more" —
  // forever. Only the budget stops it.
  it("is bounded when empty pages keep claiming there is more", async () => {
    await open(60, 999);
    // First scroll-up consumes the withheld mirror head (the reservoir pages
    // in before the network is asked); the wire flow under test starts once
    // the reservoir is dry.
    await scrollTo(0);
    await settle();
    await jumpTo(1);

    for (let i = 0; i < 30; i++) {
      await pushFrame({
        kind: "history_page",
        rows: [],
        oldest_ordinal: null,
        has_more: true,
      });
    }

    // JUMP_PAGE_BUDGET pages, and not one more.
    expect(fetches()).toHaveLength(12);
    expect(fetches().every((o) => o === 940)).toBe(true);
    expect(document.querySelectorAll(".bubble.notice")).toHaveLength(1);
  });

  // An ordinal INSIDE the loaded window that renders no row (a tool row, say)
  // can never be produced by paging — paging only ever loads rows further back.
  // Asking for pages anyway would drag the reader through the whole history to
  // fail at the end of it.
  it("gives up on an ordinal inside the window that renders no row", async () => {
    await open(60, 999);
    await jumpTo(935);

    // The page covers 930-939 but omits 935 — the shape a tool row leaves, since
    // the display read emits only the rows a reader can see.
    await pushFrame({
      kind: "history_page",
      rows: [...items(930, 934), ...items(936, 939)],
      oldest_ordinal: 930,
      has_more: true,
    });

    // Below the floor it would page; at or above it, paging can only ever load
    // rows FURTHER BACK, so no number of pages produces this one. Stop at one.
    expect(fetches()).toEqual([940]);
    expect(document.querySelectorAll(".bubble.notice")).toHaveLength(1);
    expect(ringedRowId()).toBeNull();
  });
});

/// The scroll-up "whole page shakes" fix, pinned at the seams jsdom can see.
///
/// The jolt itself is WebKit's: a row that has never been laid out sits at its
/// `contain-intrinsic-size` guess and snaps to its real height as it crosses the
/// top edge, and WebKit has no scroll anchoring to absorb it. None of that
/// paints here. What CAN be held is the contract around it — a row mounts with
/// no `data-cv` (so styles.css renders it fully) and is handed to
/// `content-visibility: auto` only two frames later; one page per scroll-up
/// gesture; a band a whole viewport tall; and an affordance whose box does not
/// change size when a fetch starts.
describe("scroll-up paging without the jolt", () => {
  /// A frame clock the test advances by hand, so "two frames after mount" is a
  /// statement rather than a race against `settle()`'s timers.
  let frames = new Map<number, FrameRequestCallback>();
  let nextFrameId = 1;
  let realRaf: typeof window.requestAnimationFrame;
  let realCancel: typeof window.cancelAnimationFrame;

  function frame(): void {
    act(() => {
      const due = [...frames.values()];
      frames = new Map();
      for (const cb of due) cb(performance.now());
    });
  }

  function cv(id: string): string | null {
    return document.querySelector(`[data-row-id="${id}"]`)?.getAttribute("data-cv") ?? null;
  }

  function fetches(): number {
    return posts().filter((p) => p.type === "fetchHistory").length;
  }

  describe("content-visibility hand-off", () => {
    beforeEach(() => {
      frames = new Map();
      nextFrameId = 1;
      realRaf = window.requestAnimationFrame;
      realCancel = window.cancelAnimationFrame;
      window.requestAnimationFrame = (cb: FrameRequestCallback): number => {
        const id = nextFrameId++;
        frames.set(id, cb);
        return id;
      };
      window.cancelAnimationFrame = (id: number): void => {
        frames.delete(id);
      };
    });

    afterEach(() => {
      window.requestAnimationFrame = realRaf;
      window.cancelAnimationFrame = realCancel;
    });

    it("mounts rows fully rendered and retires them after two frames", async () => {
      await open(60, 999);
      const mounted = rowIds();
      expect(mounted.length).toBeGreaterThan(0);
      expect(mounted.every((id) => cv(id) === null)).toBe(true);

      frame();
      // One frame is not enough: WebKit has laid the row out but the pass that
      // stamps it is still queued behind the frame that did.
      expect(mounted.every((id) => cv(id) === null)).toBe(true);

      frame();
      expect(mounted.every((id) => cv(id) === "done")).toBe(true);
    });

    it("gives a prepended page its own two frames", async () => {
      await open(60, 999);
      frame();
      frame();
      const settled = rowIds();

      await scrollTo(0);
      const paged = rowIds().filter((id) => !settled.includes(id));
      expect(paged.length).toBeGreaterThan(0);
      expect(paged.every((id) => cv(id) === null)).toBe(true);
      // Re-rendering never strips the stamp — React does not own the attribute.
      expect(settled.every((id) => cv(id) === "done")).toBe(true);

      frame();
      expect(paged.every((id) => cv(id) === null)).toBe(true);
      frame();
      expect(paged.every((id) => cv(id) === "done")).toBe(true);
    });

    // A streaming reply commits every frame. Were a pass cancelled by the next
    // commit, rows would never be retired while one streams; were a later pass
    // to sweep up rows mounted after it was scheduled, those rows would skip
    // their own layout frame.
    it("lets an earlier pass finish across a later commit, without stamping the later rows", async () => {
      await open(60, 999);
      const first = rowIds();
      frame();

      await act(async () => {
        window.baybo.userSent({ msgId: "pm-cv", text: "hi", attachments: [] });
      });
      expect(rowIds()).toContain("pm-cv");

      frame();
      expect(first.every((id) => cv(id) === "done")).toBe(true);
      expect(cv("pm-cv")).toBeNull();

      frame();
      expect(cv("pm-cv")).toBe("done");
    });

    // A remembered size is only true at the width it was laid out at; after a
    // fold every offscreen row would scroll in at its old height and snap.
    it("re-measures every mounted row once a width change has settled", async () => {
      await open(60, 999);
      frame();
      frame();
      const mounted = rowIds();
      expect(mounted.every((id) => cv(id) === "done")).toBe(true);

      logWidth = 700;
      act(() => {
        for (const cb of [...roCallbacks]) cb();
      });
      // Debounced: a Split View drag streams resizes, and each pass lays out
      // the whole mounted thread.
      expect(mounted.every((id) => cv(id) === "done")).toBe(true);

      await act(async () => {
        await new Promise((r) => setTimeout(r, 300));
      });
      expect(mounted.every((id) => cv(id) === null)).toBe(true);

      frame();
      frame();
      expect(mounted.every((id) => cv(id) === "done")).toBe(true);
    });

    it("leaves the stamps alone when only the height changed", async () => {
      await open(60, 999);
      frame();
      frame();
      const mounted = rowIds();

      act(() => {
        for (const cb of [...roCallbacks]) cb();
      });
      await act(async () => {
        await new Promise((r) => setTimeout(r, 300));
      });
      expect(mounted.every((id) => cv(id) === "done")).toBe(true);
    });
  });

  describe("one page per gesture", () => {
    // A reservoir pop is synchronous, but its rows only reach the DOM on the
    // next commit — and every scroll event in the band before then saw the same
    // top-of-log position and popped another page. On device a fling's burst of
    // events stacked page on page under the reader.
    it("refuses a second trigger while a reservoir page is uncommitted", async () => {
      await open(200, 999);
      expect(rowIds()).toHaveLength(40);

      act(() => {
        window.dispatchEvent(new TouchEvent("touchstart"));
        document.documentElement.scrollTop = 0;
        // Same position, before React has committed the first page.
        window.dispatchEvent(new Event("scroll"));
        window.dispatchEvent(new Event("scroll"));
        window.dispatchEvent(new Event("touchend"));
      });
      await settle();

      expect(rowIds()).toHaveLength(90);
      expect(fetches()).toBe(0);
    });

    it("pages again once the first page has committed", async () => {
      await open(200, 999);
      await scrollTo(0);
      expect(rowIds()).toHaveLength(90);
      await scrollTo(0);
      expect(rowIds()).toHaveLength(140);
    });
  });

  describe("the paging band", () => {
    // A page asked for at the very top landed its scrollTop write while a fling
    // was still running into the 0 clamp; a viewport of runway lands it on rows
    // nobody is looking at yet.
    it("is a whole viewport tall", async () => {
      await open(200, 999);
      expect(rowIds()).toHaveLength(40);

      await scrollTo(VIEW + 10);
      expect(rowIds()).toHaveLength(40);

      await scrollTo(VIEW - 10);
      expect(rowIds()).toHaveLength(90);
    });

    it("keeps its floor when the viewport is too short to measure", async () => {
      Object.defineProperty(document.documentElement, "clientHeight", {
        configurable: true,
        get: () => 0,
      });
      await open(200, 999);

      await scrollTo(100);
      expect(rowIds()).toHaveLength(40);

      await scrollTo(50);
      expect(rowIds()).toHaveLength(90);
    });
  });

  describe("the older-page affordance", () => {
    function slot(): Element | null {
      return document.querySelector(".chat-log > .older-slot");
    }

    // The pill and the in-flight ring swap inside one box, so starting a fetch
    // never changes the log's height under a reader scrolling into it.
    it("swaps the button and the spinner inside one slot", async () => {
      await open(40, 999);
      expect(slot()?.querySelector(".load-older")).not.toBeNull();
      expect(document.querySelectorAll(".load-older")).toHaveLength(1);

      await scrollTo(0);
      expect(fetches()).toBe(1);
      expect(slot()?.querySelector(".older-spinner")).not.toBeNull();
      expect(slot()?.querySelector(".load-older")).toBeNull();
      expect(document.querySelectorAll(".older-spinner")).toHaveLength(1);

      await pushFrame({
        kind: "history_page",
        rows: items(910, 959),
        oldest_ordinal: 910,
        has_more: false,
      });
      expect(slot()).toBeNull();
    });

    it("leaves a reader at the newest edge alone, however short the thread", async () => {
      // Pinned at the bottom of 12 rows, the viewport already sits inside the
      // band — but nobody has asked for history yet.
      await open(12, 999);
      // jsdom fires no scroll event for the pin's own write; WebKit does.
      await act(async () => {
        window.dispatchEvent(new Event("scroll"));
      });
      await settle();
      expect(document.documentElement.scrollTop).toBeLessThan(VIEW);
      expect(fetches()).toBe(0);

      await scrollTo(0);
      expect(fetches()).toBe(1);
    });

    it("stops scroll-driven retries after a failed page; the pill still retries", async () => {
      await open(40, 999);
      await scrollTo(0);
      expect(fetches()).toBe(1);

      await pushFrame({ kind: "history_failed", error: "offline" });
      await scrollTo(30);
      await scrollTo(10);
      expect(fetches()).toBe(1);

      await act(async () => {
        document.querySelector<HTMLButtonElement>(".load-older")?.click();
      });
      await settle();
      expect(fetches()).toBe(2);
    });
  });
});

/// The resume recycle replaces the whole webview under a reader, and the new
/// page would otherwise open on the newest edge. Native reads the old page's
/// place (`readingPosition`) and hands it to the new one
/// (`restoreReadingPosition`), which parks the row quietly — no ring, and no
/// notice when the row cannot be found.
describe("a replaced page puts the reader back", () => {
  function fetches(): number[] {
    return posts()
      .filter((p) => p.type === "fetchHistory")
      .map((p) => p.beforeOrdinal as number);
  }

  function capture(): ReadingPosition | null {
    return JSON.parse(window.baybo.readingPosition() ?? "null") as ReadingPosition | null;
  }

  async function restore(position: ReadingPosition): Promise<void> {
    await act(async () => {
      window.baybo.restoreReadingPosition(position);
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 500));
    });
    await settle();
  }

  function topOf(rowId: string): number | null {
    const el = document.querySelector(`[data-row-id="${CSS.escape(rowId)}"]`);
    return el === null ? null : el.getBoundingClientRect().top;
  }

  it("has no place to carry while the reader follows the newest edge", async () => {
    await open(60, 999);
    expect(capture()).toBeNull();
  });

  it("carries the row at the top of the viewport and its offset", async () => {
    await open(60, 999);
    await scrollTo(20 * ROW_H + 30);

    const position = capture();

    expect(position?.rowId).toBe(rowAtViewportTop());
    expect(position?.ordinal).toBe(Number(position?.rowId.slice(1)));
    expect(position?.offset).toBe(topOf(position?.rowId ?? ""));
  });

  // A full-screen preview locks the scroller, which can clamp its offset. The
  // reader is still where they left the thread, so that is what is carried.
  it("measures from where a full-screen preview parked the thread", async () => {
    await open(60, 999);
    await scrollTo(20 * ROW_H + 30);
    const expected = capture();

    const parkedAt = document.documentElement.scrollTop;
    parkThread(document.querySelector(`[data-row-id="${expected?.rowId ?? ""}"]`) as Element);
    document.documentElement.classList.add(HTML_PREVIEW_MAXIMIZED_CLASS);
    try {
      // Clamped short of the top: reaching it would page older rows in and
      // move the thread under the measurement.
      await act(async () => {
        document.documentElement.scrollTop = parkedAt - 5 * ROW_H;
      });

      expect(capture()).toEqual(expected);
    } finally {
      document.documentElement.classList.remove(HTML_PREVIEW_MAXIMIZED_CLASS);
      unparkThread();
    }
  });

  // The parking is the card's slot, not a pixel offset: a foldable closing or
  // opening under the preview rewraps every row, and the same offset would then
  // point at different content. What is carried is where CLOSING the preview
  // will put the reader — the card back at its old top.
  it("measures from where closing the preview will put a rewrapped thread", async () => {
    await open(60, 999);
    await scrollTo(20 * ROW_H + 30);
    const expected = capture();
    parkThread(document.querySelector(`[data-row-id="${expected?.rowId ?? ""}"]`) as Element);
    document.documentElement.classList.add(HTML_PREVIEW_MAXIMIZED_CLASS);
    try {
      rowH = 200;
      expect(capture()).toEqual(expected);

      document.documentElement.classList.remove(HTML_PREVIEW_MAXIMIZED_CLASS);
      await act(async () => {
        document.documentElement.scrollTop += parkedThreadShift() ?? 0;
      });
      expect(capture()).toEqual(expected);
    } finally {
      document.documentElement.classList.remove(HTML_PREVIEW_MAXIMIZED_CLASS);
      unparkThread();
    }
  });

  it("parks a loaded row at the same offset, without the landing ring", async () => {
    await open(60, 999);
    await scrollTo(20 * ROW_H + 30);
    const position = capture() as ReadingPosition;
    cleanup();

    await open(60, 999);
    await restore(position);

    expect(rowAtViewportTop()).toBe(position.rowId);
    expect(topOf(position.rowId)).toBe(position.offset);
    expect(document.querySelector(".jump-ring")).toBeNull();
    expect(fetches()).toEqual([]);
  });

  // On device the mount's own pin keeps landing in the follow band while the
  // restore waits out its two frames, and onScroll re-arms following there —
  // a park that disarmed following only up front then read as drift and was
  // pinned straight back to the newest edge.
  it("holds the park when following re-arms while it waits", async () => {
    await open(60, 999);
    await scrollTo(20 * ROW_H + 30);
    const position = capture() as ReadingPosition;
    cleanup();

    await open(60, 999);
    await act(async () => {
      window.baybo.restoreReadingPosition(position);
      window.dispatchEvent(new Event("scroll"));
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 500));
    });
    await settle();

    expect(rowAtViewportTop()).toBe(position.rowId);
  });

  it("pages back for a row the new page's window does not reach", async () => {
    await open(60, 999);
    await restore({ rowId: "m900", ordinal: 900, offset: 0 });
    expect(fetches()).toEqual([940]);

    await pushFrame({
      kind: "history_page",
      rows: items(890, 939),
      oldest_ordinal: 890,
      has_more: true,
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 500));
    });

    expect(rowAtViewportTop()).toBe("m900");
    expect(document.querySelector(".jump-ring")).toBeNull();
  });

  it("stays on the newest edge, silently, when the row is gone", async () => {
    await open(60, 999);
    const atNewest = document.documentElement.scrollTop;

    await restore({ rowId: "pm-vanished", ordinal: null, offset: 0 });

    expect(document.documentElement.scrollTop).toBe(atNewest);
    expect(document.querySelector(".bubble.notice")).toBeNull();
  });
});

it("promotes a deferred batch without an empty or duplicated frame", async () => {
  const snapshots: string[][] = [];
  render(
    <I18nextProvider i18n={i18n}>
      <Profiler id="queue" onRender={() => {
        snapshots.push(Array.from(document.querySelectorAll(".bubble.user"), (bubble) => bubble.textContent));
      }}>
        <Transcript sessionId="first" restored={null} initialConnEpoch={0} />
      </Profiler>
    </I18nextProvider>,
  );
  await settle();
  const rows = [{ id: "first-send", text: "a".repeat(4000) }, { id: "second-send", text: "b".repeat(3000) }];
  await pushFrame({ kind: "chat_deferred", session_id: "first", rows });
  snapshots.length = 0;
  await pushFrame({ kind: "message", role: "assistant", content: "done" });
  for (const row of rows) {
    await act(async () => {
      window.baybo.userSent({ msgId: row.id, text: row.text, attachments: [], automatic: true });
    });
    await settle();
  }
  expect(document.querySelectorAll(".bubble.deferred")).toHaveLength(0);
  expect(snapshots.length).toBeGreaterThan(1);
  for (const snapshot of snapshots) expect(snapshot).toEqual(rows.map((row) => row.text));
});

it("shows deferred interjections only under their own reply and removes them on cancellation", async () => {
  render(
    <I18nextProvider i18n={i18n}>
      <Transcript sessionId="first" restored={null} initialConnEpoch={0} />
    </I18nextProvider>,
  );
  await settle();
  const update = { kind: "chat_deferred", session_id: "first", rows: [{ id: "q", text: "Wait here" }] };
  await pushFrame({ ...update, session_id: "second" });
  expect(document.querySelector(".bubble.deferred")).toBeNull();
  await pushFrame({ kind: "answer_delta", text: "Working" });
  await pushFrame(update);
  expect(document.querySelector(".streaming + .msg-group .bubble.deferred")?.textContent).toBe("Wait here");
  await pushFrame({ ...update, rows: [] });
  expect(document.querySelector(".bubble.deferred")).toBeNull();
});
