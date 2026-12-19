import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen } from "@testing-library/react";
import { I18nextProvider } from "react-i18next";

import i18n from "./i18n";
import { Transcript } from "./Transcript";
import type { PersistedState, Row } from "./types";

/// The thread's TAIL, driven through the mounted component — because every bug
/// this pins lives in the difference between two tails that a pure reducer suite
/// reads as one.
///
/// A live frame asks "what is the last row that isn't a trailing notice", and
/// must STOP at an answer: past it lies a settled turn's card, and a bundle that
/// reaches it can relight a finished card (`closeWork` only ever freezes the
/// literal tail). A durable PLACEMENT asks the wider question — where the
/// trailing answer/notice run begins — because a re-delivered block has to be
/// weighed against its own turn's answer.
///
/// Both halves were once the same helper. The suite was green.
///
/// No fake layout (see transcriptScroll.test.tsx for why one exists): nothing
/// below reads geometry, only which cards are in the tree and what state they
/// are in.

vi.stubGlobal(
  "IntersectionObserver",
  class {
    observe(): void {}
    unobserve(): void {}
    disconnect(): void {}
  },
);

const TURN_START = "2026-08-16T12:00:00.000Z";

function mount(restored: PersistedState | null, expandUnansweredTail = false): void {
  render(
    <I18nextProvider i18n={i18n}>
      <Transcript
        restored={restored}
        initialConnEpoch={0}
        expandUnansweredTail={expandUnansweredTail}
      />
    </I18nextProvider>,
  );
}

function mirror(messages: Row[]): PersistedState {
  return { messages, lastOrdinal: null, oldestOrdinal: null, hasMoreOlder: false };
}

async function pushFrame(frame: Record<string, unknown>): Promise<void> {
  await act(async () => {
    window.baybo.pushFrame(JSON.stringify(frame));
  });
  await settle();
}

async function settle(): Promise<void> {
  await act(async () => {
    await new Promise((r) => setTimeout(r, 20));
  });
}

const cards = (): HTMLElement[] => [...document.querySelectorAll<HTMLElement>(".work-ladder")];
const liveCards = (): HTMLElement[] => [...document.querySelectorAll<HTMLElement>(".work.active")];
const pendingBox = (): HTMLElement | null => document.querySelector(".work-pending");

beforeEach(() => {
  vi.spyOn(console, "log").mockImplementation(() => {});
});

function trackSyncs() {
  const syncCalls: Array<{ sinceOrdinal: number | null; limit: number }> = [];
  vi.spyOn(console, "log").mockImplementation((...args: unknown[]) => {
    if (args[0] === "[baybo bridge]" && typeof args[1] === "object" && args[1] !== null) {
      const payload = args[1] as { type?: string; sinceOrdinal?: number | null; limit?: number };
      if (payload.type === "sync") {
        syncCalls.push({
          sinceOrdinal: payload.sinceOrdinal ?? null,
          limit: payload.limit ?? 0,
        });
      }
    }
  });
  return syncCalls;
}

describe("tool call details", () => {
  it("can expand an input received live before the tool completes", async () => {
    mount(null);
    await pushFrame({ kind: "turn_state", active: true, started_at: TURN_START });
    await pushFrame({ kind: "tool_started", call_id: "c", tool: "Bash", message_ordinal: 11, tool_input: { command: "pwd" } });
    fireEvent.click(screen.getByRole("button", { name: "Bash" }));
    await pushFrame({ kind: "tool_completed", call_id: "c", result_ordinal: 12, status: "ok" });
    expect(document.querySelector("code")).toHaveTextContent("pwd");
  });

  it.each([false, true])("checks legacy mirrors once (already checked %s)", async (checked) => {
    const calls = trackSyncs();
    const state = mirror([{
      id: "w3", role: "work", active: false, elapsedMs: 1000,
      steps: [{ kind: "tool", status: "ok", label: "Read", callId: "c" }],
    }]);
    mount({ ...state, lastOrdinal: 4, toolDetailsChecked: checked });
    await settle();
    expect(calls.map((call) => call.sinceOrdinal)).toEqual([checked ? 4 : null]);
  });
});

describe("a send racing the last tool boundary", () => {
  const order = () => Array.from(document.querySelectorAll(".msg-group[data-row-id]"), (node) => node.getAttribute("data-row-id"));
  const initial = { id: "m11", ordinal: 11, kind: "message", role: "user", text: "start" };
  const answer = { id: "m17", ordinal: 17, kind: "message", role: "assistant", text: "done" };
  const page = (rows: (typeof initial)[]) => ({
    kind: "sync_page", since_ordinal: null, rebased: false, next_cursor: rows[rows.length - 1].ordinal,
    oldest_ordinal: 11, has_more_older: false, rows,
  });

  async function send(msgId: string) {
    await act(async () => {
      window.baybo.userSent({ msgId, text: "same text", attachments: [] });
      window.baybo.pushFrame(JSON.stringify({ kind: "message", role: "user", content: "same text", platform_msg_id: msgId }));
    });
  }

  it("keeps five late sends together below the reply through streaming, completion and resync", async () => {
    const calls = trackSyncs();
    mount(null);
    await pushFrame(page([initial]));
    await pushFrame({ kind: "turn_state", active: true, started_at: TURN_START });
    await pushFrame({ kind: "reasoning", text: "begin" });
    const ids = ["q1", "q2", "q3", "q4", "q5"];
    for (const id of ids) {
      await send(id);
      await pushFrame({ kind: "reasoning", text: "still working" });
    }
    await pushFrame({ kind: "answer_delta", text: "done" });
    expect(cards()).toHaveLength(1);
    expect(document.querySelector(".streaming + .msg-group")?.getAttribute("data-row-id")).toBe("q1");
    await pushFrame({ kind: "turn_state", active: false });
    await pushFrame({ kind: "message", role: "assistant", ordinal: 17, content: "done" });
    const expected = ["m11", "m17", ...ids];
    expect(order()).toEqual(expected);
    expect(calls.map((c) => c.sinceOrdinal)).toEqual([null, null]);
    await pushFrame(page([initial, answer]));
    expect(order()).toEqual(expected);
    const batch = ids.map((id, i) => ({ ...initial, id: `m${18 + i}`, platform_msg_id: id, ordinal: 18 + i }));
    await pushFrame(page([initial, answer, ...batch]));
    expect(order()).toEqual(expected);
    expect(calls).toHaveLength(2);
  });

  it("does not move a follow-up reply above its five sends when the previous page lands late", async () => {
    mount(null);
    await pushFrame(page([initial]));
    await pushFrame({ kind: "turn_state", active: true });
    const ids = ["a", "b", "c", "d", "e"];
    for (const id of ids) await send(id);
    await pushFrame({ kind: "message", role: "assistant", ordinal: 17, content: "done" });
    await pushFrame({ kind: "turn_state", active: true });
    await pushFrame({ kind: "message", role: "assistant", ordinal: 23, content: "next" });
    await pushFrame(page([initial, answer]));
    expect(order()).toEqual(["m11", "m17", ...ids, "m23"]);
  });

  it("retries an interrupted placement pull on reconnect and keeps the new stream live", async () => {
    const calls = trackSyncs();
    mount(null);
    await pushFrame(page([initial]));
    await pushFrame({ kind: "turn_state", active: true });
    await send("late");
    await pushFrame({ kind: "message", role: "assistant", ordinal: 17, content: "done" });
    await pushFrame({ kind: "sync_failed", error: "disconnected" });
    await act(async () => { window.baybo.setConnEpoch(2); });
    expect(calls.map((c) => c.sinceOrdinal)).toEqual([null, null, null]);
    await pushFrame({ kind: "turn_state", active: true });
    await pushFrame({ kind: "answer_delta", text: "next" });
    await pushFrame(page([initial, answer]));
    expect(document.querySelector(".streaming")?.textContent).toBe("next");
    expect(order()).toEqual(["m11", "m17", "late"]);
  });

  it("ends provisional placement after a cancelled turn without an answer", async () => {
    mount(null);
    await pushFrame(page([initial]));
    await pushFrame({ kind: "turn_state", active: true });
    await send("late");
    await pushFrame({ kind: "turn_state", active: false });
    await pushFrame({ kind: "turn_state", active: true });
    await pushFrame({ kind: "message", role: "assistant", ordinal: 17, content: "next" });
    expect(order()).toEqual(["m11", "late", "m17"]);
  });

  it("uses durable IDs to separate a real interjection from a later send, even with a pull in flight", async () => {
    const calls = trackSyncs();
    mount(null);
    await settle();
    await pushFrame({ kind: "turn_state", active: true, started_at: TURN_START });
    await pushFrame({ kind: "tool_started", call_id: "a", tool: "Read" });
    await send("accepted");
    await pushFrame({ kind: "tool_completed", call_id: "a", status: "ok" });
    await send("late");
    await pushFrame({ kind: "message", role: "assistant", ordinal: 17, content: "done" });
    expect(calls).toHaveLength(1);
    await pushFrame(page([initial]));
    expect(calls).toHaveLength(2);
    const accepted = { ...initial, id: "m16", ordinal: 16, platform_msg_id: "accepted" };
    await pushFrame(page([initial, accepted, answer]));
    expect(order()).toEqual(["m11", "accepted", "m17", "late"]);
    await pushFrame({ kind: "turn_state", active: true });
    await pushFrame({ kind: "message", role: "assistant", ordinal: 19, content: "next" });
    expect(order()).toEqual(["m11", "accepted", "m17", "late", "m19"]);
    expect(calls).toHaveLength(2);
  });
});

it("times each burst of reasoning separated by rapid sends, even in the same millisecond", async () => {
  mount(null);
  await settle();
  let now = Date.parse(TURN_START);
  const clock = vi.spyOn(Date, "now").mockImplementation(() => now);
  try {
    await pushFrame({ kind: "turn_state", active: true, started_at: TURN_START });
    for (const [index, ms] of [2_000, 0, 350, 999, 4_000].entries()) {
      await act(async () => {
        window.baybo.userSent({ msgId: `pm-${index}`, text: "more", attachments: [], automatic: true });
      });
      await pushFrame({ kind: "reasoning", text: "considering" });
      now += ms;
    }
    await pushFrame({ kind: "message", role: "assistant", ordinal: 12, content: "done" });
    const summaries = [...document.querySelectorAll(".work-summary")].map((e) => e.textContent);
    expect(summaries).toEqual(["Worked 2s›", "Worked <1s›", "Worked <1s›", "Worked <1s›", "Worked 4s›"]);
  } finally {
    clock.mockRestore();
  }
});

describe("a subscribe_state bundle and the settled turn above it", () => {
  // The gateway keeps reporting `turn.active` through post-answer finalization
  // and ships a rolling in-flight window with it. On a cold open the bundle's
  // turn identity has never been seen END here, so nothing upstream discards it:
  // the tail read is the only thing standing between it and the finished card.
  it("leaves the card of a turn whose answer is already on screen alone", async () => {
    mount(
      mirror([
        { id: "pm-1", role: "user", content: "explain" },
        {
          id: "w11",
          role: "work",
          steps: [{ kind: "tool", callId: "c1", label: "Read a.rs", status: "ok" }],
          active: false,
          elapsedMs: 12_000,
        },
        { id: "m11", role: "assistant", ordinal: 11, content: "here you go" },
      ]),
    );
    await settle();

    await pushFrame({
      kind: "subscribe_state",
      turn: { active: true, started_at: TURN_START },
      work_steps: [{ kind: "tool", call_id: "c9", tool: "Grep", label: "Grep zzz" }],
      pending_approvals: [],
    });

    // One card, still closed, still carrying the duration it was persisted with
    // — a rebuild would relight it (`active: true`) and clear `elapsedMs`, and
    // the collapsed summary is where both show.
    expect(cards()).toHaveLength(1);
    expect(liveCards()).toHaveLength(0);
    expect(cards()[0].textContent).toContain("12s");
    expect(cards()[0].textContent).not.toContain("Grep zzz");
  });

  // …but a trailing NOTICE is not an answer. It keeps its own row beside the
  // block it interrupted (`severTerminalNoticeIn`), and a tail read that stops at
  // it opens a second card below the notice instead of extending the live one.
  it("still rebuilds the live block sitting behind a terminal notice", async () => {
    mount(null);
    await pushFrame({ kind: "turn_state", active: true, started_at: TURN_START });
    await pushFrame({ kind: "reasoning", text: "weighing the options" });
    await pushFrame({ kind: "notice", text: "a tool failed", level: "error", mid_turn: false });
    expect(cards()).toHaveLength(1);

    await pushFrame({
      kind: "subscribe_state",
      turn: { active: true, started_at: TURN_START },
      work_steps: [
        { kind: "reasoning", text: "weighing the options" },
        { kind: "tool", call_id: "c9", tool: "Grep", label: "Grep zzz" },
      ],
      pending_approvals: [],
    });

    expect(cards()).toHaveLength(1);
    expect(cards()[0].textContent).toContain("Grep zzz");
    // The block is live again behind the notice — so the pending box, which
    // exists only to cover the gap BEFORE a turn's first frame, must not paint a
    // second "Working" line under it.
    expect(pendingBox()).toBeNull();
  });
});

describe("the working box retires with the turn", () => {
  // `turnActive` is the one run-state signal with no self-healing cap: the frame
  // that clears it is exactly the frame an offscreen buffer overflow drops, and
  // no `sync_page` carries turn state to rebuild it. Left to the server alone it
  // paints a spinner under the settled reply for the rest of the session.
  it("clears on the turn's own answer, without waiting for turn_state", async () => {
    mount(null);
    await pushFrame({ kind: "turn_state", active: true, started_at: TURN_START });
    expect(pendingBox()).not.toBeNull();
    expect(pendingBox()?.className).not.toContain("reserved");

    await pushFrame({ kind: "message", role: "assistant", ordinal: 12, content: "done" });

    expect(pendingBox()).toBeNull();
  });
});

describe("a read-only transcript's unanswered tail", () => {
  const baseline = (withOutput: boolean): Record<string, unknown> => ({
    kind: "sync_page",
    since_ordinal: null,
    next_cursor: withOutput ? 6 : 5,
    rebased: false,
    oldest_ordinal: 1,
    has_more_older: false,
    compaction_points: [{ ordinal: 4, at: "2026-08-16T12:00:04.000Z" }],
    rows: [
      {
        id: "m1",
        ordinal: 1,
        kind: "message",
        role: "user",
        text: "the errand",
      },
      {
        id: "w2",
        ordinal: 2,
        kind: "work",
        steps: [
          {
            kind: "tool",
            call_id: "c-before",
            tool: "bash",
            tool_label: "before compact",
            tool_status: "ok",
          },
        ],
        turn_complete: false,
      },
      {
        id: "w5",
        ordinal: 5,
        kind: "work",
        steps: [
          {
            kind: "tool",
            call_id: "c-after",
            tool: "bash",
            tool_label: "after compact",
            tool_status: "ok",
          },
        ],
        turn_complete: true,
      },
      ...(withOutput
        ? [
            {
              id: "m6",
              ordinal: 6,
              kind: "message",
              role: "assistant",
              text: "done",
            },
          ]
        : []),
    ],
  });

  it("opens every compact-split work half when no final output follows", async () => {
    mount(null, true);
    await pushFrame(baseline(false));

    expect(cards()).toHaveLength(2);
    expect(document.querySelectorAll(".work-steps")).toHaveLength(2);
    expect(document.body.textContent).toContain("before compact");
    expect(document.body.textContent).toContain("after compact");
    expect(document.querySelector(".compaction-divider")?.textContent).toContain("Compacted");
  });

  it("keeps the same work collapsed once a final output is present", async () => {
    mount(null, true);
    await pushFrame(baseline(true));

    expect(cards()).toHaveLength(2);
    expect(document.querySelectorAll(".work-steps")).toHaveLength(0);
    expect(document.body.textContent).toContain("done");
  });
});

describe("a mid-turn mirror re-opened after the turn finished past the cursor's ToolUse rows", () => {
  it("pulls one baseline to re-time the closed ladder when the difference carried no work row", async () => {
    const syncCalls = trackSyncs();

    const t0 = Date.parse("2026-12-15T00:00:00.000Z");
    const t1 = Date.parse("2026-12-15T00:00:12.000Z");
    const tEnd = Date.parse("2026-12-15T00:20:40.000Z");

    render(
      <I18nextProvider i18n={i18n}>
        <Transcript
          restored={{
            lastOrdinal: 103,
            oldestOrdinal: 100,
            hasMoreOlder: false,
            messages: [
              {
                id: "pm-1",
                role: "user",
                ordinal: 100,
                content: "rotate logs",
                createdAt: new Date(t0).toISOString(),
              },
              {
                id: "w101",
                role: "work",
                active: true,
                startedAt: t0,
                elapsedMs: 12_000,
                turnComplete: false,
                steps: [
                  { kind: "reasoning", text: "thinking", at: t1 },
                  { kind: "prose", text: "我会先保护旧日志", at: t1 },
                  { kind: "tool", callId: "c1", label: "Bash", status: "running", at: t1 },
                ],
              },
            ],
          }}
          initialConnEpoch={1}
        />
      </I18nextProvider>,
    );
    await settle();

    expect(syncCalls).toEqual([{ sinceOrdinal: 103, limit: 200 }]);

    await pushFrame({
      kind: "subscribe_state",
      turn: { active: false },
      work_steps: [],
      pending_approvals: [],
    });

    // Difference after ordinal 103 carries only the final reply (ordinal 104
    // was Role::Tool, which emits no work row without its preceding ToolUse).
    await pushFrame({
      kind: "sync_page",
      since_ordinal: 103,
      next_cursor: 105,
      rebased: false,
      oldest_ordinal: null,
      has_more_older: false,
      rows: [
        {
          id: "m105",
          ordinal: 105,
          kind: "message",
          role: "assistant",
          text: "comparison complete",
          created_at: new Date(tEnd).toISOString(),
        },
      ],
    });

    // The closed ladder lacks its anchor, so it asks for ONE baseline rebuild.
    expect(syncCalls).toEqual([
      { sinceOrdinal: 103, limit: 200 },
      { sinceOrdinal: null, limit: 50 },
    ]);

    await pushFrame({
      kind: "sync_page",
      since_ordinal: null,
      next_cursor: 105,
      rebased: false,
      oldest_ordinal: 100,
      has_more_older: false,
      rows: [
        {
          id: "m100",
          ordinal: 100,
          kind: "message",
          role: "user",
          platform_msg_id: "pm-1",
          text: "rotate logs",
          created_at: new Date(t0).toISOString(),
        },
        {
          id: "w101",
          ordinal: 101,
          kind: "work",
          turn_complete: true,
          work_started_at: new Date(t0).toISOString(),
          work_ended_at: new Date(tEnd).toISOString(),
          steps: [
            { kind: "reasoning", text: "thinking", at: new Date(t1).toISOString() },
            { kind: "prose", text: "我会先保护旧日志", at: new Date(t1).toISOString() },
            {
              kind: "tool",
              call_id: "c1",
              tool: "Bash",
              tool_label: "Bash",
              tool_status: "ok",
              at: new Date(t1).toISOString(),
            },
          ],
        },
        {
          id: "m105",
          ordinal: 105,
          kind: "message",
          role: "assistant",
          text: "comparison complete",
          created_at: new Date(tEnd).toISOString(),
        },
      ],
    });

    const summaries = [...document.querySelectorAll(".work-summary")].map((e) => e.textContent);
    expect(summaries).toEqual(["Worked 12s›", "Worked 20m 28s›"]);
    // Self-limiting: no third sync fires once healed.
    expect(syncCalls).toHaveLength(2);
  });
});
