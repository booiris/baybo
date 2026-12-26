import { act, render } from "@testing-library/react";
import { I18nextProvider } from "react-i18next";
import { beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "./i18n";
import { applySyncReplace, mergeSyncPage, sanitizeRestoredRows, Transcript } from "./Transcript";
import type { ChatMsg, PersistedState, Row, WorkRow } from "./types";

vi.stubGlobal("IntersectionObserver", class {
  observe() {}
  unobserve() {}
  disconnect() {}
});

const user = (ordinal: number): ChatMsg => ({
  role: "user", id: `send-${ordinal}`, ordinal, content: "继续",
});

const bash = (n: number, active: boolean): WorkRow => ({
  role: "work", id: `w${n}`, active, turnComplete: !active,
  steps: [
    { kind: "prose", text: "检查中" },
    { kind: "tool", callId: `bash-${n}`, label: "Bash", messageOrdinal: n, status: active ? "running" : "ok",
      resultOrdinal: active ? undefined : n + 1 },
  ],
});

function calls(rows: Row[]) {
  return rows.flatMap((r) => r.role === "work" ? r.steps.flatMap((s) => s.kind === "tool" ? [s.callId] : []) : []);
}

function random(seed: number) {
  let state = seed;
  return (n: number) => {
    state = (Math.imul(state, 1664525) + 1013904223) >>> 0;
    return Math.floor((state / 2 ** 32) * n);
  };
}

describe("interjections at Bash boundaries", () => {
  it("agrees with the gateway through repeated baselines, replay and reopening", { timeout: 30000 }, () => {
    for (let seed = 1; seed <= 2048; seed++) {
      const pick = random(Math.imul(seed, 0x9e3779b9));
      const server: Row[] = [user(0)];
      const steps: WorkRow["steps"] = [];
      const pending: Row[] = [];
      let n = 1;
      const rounds = 1 + pick(5);
      for (let i = 0; i < rounds; i++) {
        const work = bash(n, false);
        steps.push(...work.steps);
        server.push(work);
        n += 2;
        for (let j = 1 + pick(4); j > 0; j--) {
          const send = user(n++);
          server.push(send);
          pending.push({ ...send, ordinal: undefined, pendingPlacement: true });
        }
      }
      const next = pick(3);
      if (next === 1) {
        const work = bash(n, true);
        server.push(work);
        if (pick(2) === 1) steps.push(...work.steps);
      } else if (next === 2) {
        server.push({ id: `m${n}`, role: "assistant", ordinal: n, content: "done" });
      }
      const late: Row[] = Array.from({ length: pick(4) }, (_, i) => ({
        ...user(n + i + 1), ordinal: undefined, pendingPlacement: true,
      }));
      const owed = new Set(late.map((r) => r.id));
      const live: WorkRow = { ...bash(1, true), steps, id: pick(2) === 1 ? "w1" : "live" };
      let rows: Row[] = [server[0], live, ...pending, ...late];
      const delta = mergeSyncPage(rows, server.slice(1), []);
      const shape = (rows: Row[]) => rows.map((r) => r.role === "work"
        ? r.steps.map((s) => s.kind === "tool" ? s.callId : s.text).join(",")
        : r.id).join("|");
      const expected = [...server, ...late];
      expect(shape(delta), `difference, seed ${seed}`).toBe(shape(expected));
      expect(shape(mergeSyncPage(delta, server.slice(1), [])), `replay, seed ${seed}`).toBe(shape(expected));
      for (let repeat = 0; repeat < 2; repeat++) {
        rows = applySyncReplace(rows, server, owed);
        const label = `seed ${seed}, pass ${repeat}`;
        expect(rows.map((r) => r.id).join("|"), label).toBe(expected.map((r) => r.id).join("|"));
        expect(shape(rows), label).toBe(shape(expected));
        if (pick(2) === 1) rows = sanitizeRestoredRows(rows);
      }
    }
  });

  it("merges a difference into the work above pending sends and respects the server order", () => {
    const sends = [user(3), user(4), user(8)];
    const pending = sends.map((r) => ({ ...r, ordinal: undefined, pendingPlacement: true }));
    const initial = [user(0), { ...bash(1, true), id: "live" }, ...pending];
    const answer: ChatMsg = { id: "m7", role: "assistant", ordinal: 7, content: "done" };
    const page = [bash(1, false), ...sends.slice(0, 2), bash(5, false), answer, sends[2]];
    const rows = mergeSyncPage(initial, page, []);
    expect(calls(rows)).toEqual(["bash-1", "bash-5"]);
    expect(rows.map((r) => r.role === "work" ? "work" : r.id)).toEqual(
      ["send-0", "work", "send-3", "send-4", "work", "m7", "send-8"],
    );
    expect(rows.some((r) => r.role === "work" && r.active)).toBe(false);
  });

  it("splits the live card even when its reply beat the difference", () => {
    const reply: ChatMsg = { id: "m6", ordinal: 6, role: "assistant", content: "done" };
    const live: WorkRow = { role: "work", id: "live", active: false,
      steps: [...bash(1, false).steps, ...bash(4, false).steps] };
    const initial = [user(0), live, reply, { ...user(3), ordinal: undefined }];
    const rows = mergeSyncPage(initial, [bash(1, false), user(3), bash(4, false), reply], []);
    expect(rows.map((r) => r.role === "work" ? calls([r]) : r.id))
      .toEqual(["send-0", ["bash-1"], "send-3", ["bash-4"], "m6"]);
  });
});

const start = "2026-12-01T00:00:00Z";
const prompt = { kind: "message", role: "user", text: "run", ordinal: 0, id: "m0" };
const first = { kind: "tool", tool: "Bash", call_id: "bash-1", message_ordinal: 1, result_ordinal: 2 };
const second = { ...first, call_id: "bash-4", message_ordinal: 4, result_ordinal: undefined };
const narration = { kind: "prose", text: "检查中" };
const interjection = { ...prompt, id: "m3", text: "继续", ordinal: 3, platform_msg_id: "interrupt" };
const completed = { kind: "work", id: "w1", ordinal: 1, steps: [narration, first], turn_complete: true };
const ongoing = { kind: "work", id: "w4", ordinal: 4, steps: [narration, second], turn_complete: false };
const snapshot = { kind: "subscribe_state", turn: { active: true, started_at: start }, work_steps: [narration, first, narration, second] };
const baseline = <T extends { ordinal: number }>(rows: T[]) => ({
  kind: "sync_page", rows, oldest_ordinal: 0, next_cursor: rows[rows.length - 1].ordinal,
  since_ordinal: null, rebased: false, has_more_older: false,
});
const push = (frame: unknown) => act(() => window.baybo.pushFrame(JSON.stringify(frame)));
const ids = () => Array.from(document.querySelectorAll(".chat-log > [data-row-id]"), (r) => r.getAttribute("data-row-id"));
const send = () => window.baybo.userSent({ msgId: "interrupt", text: "继续", attachments: [] });

function mount(restored: PersistedState | null = null) {
  window.baybo.init({ sessionId: "chat", language: "zh", restoredState: restored, connEpoch: 1, bottomInset: 0, expandUnansweredTail: false });
  return render(<I18nextProvider i18n={i18n}><Transcript sessionId="chat" restored={restored} initialConnEpoch={1} /></I18nextProvider>);
}

let syncs: (number | null)[];
let mirror: PersistedState;
beforeEach(() => {
  syncs = [];
  vi.spyOn(console, "log").mockImplementation((...args: unknown[]) => {
    if (args[0] !== "[baybo bridge]") return;
    const data = args[1] as { type: string; sinceOrdinal: number | null; stateJson: string };
    if (data.type === "sync") syncs.push(data.sinceOrdinal);
    if (data.type === "persist") mirror = JSON.parse(data.stateJson) as PersistedState;
  });
});

it.each([true, false])("shows both Bash runs once when reopening (subscription first %s)", (subscribeFirst) => {
  mount();
  const page = baseline([prompt, completed, interjection, ongoing]);
  push(subscribeFirst ? snapshot : page);
  push(subscribeFirst ? page : snapshot);
  act(send);
  expect(ids()).toEqual(["m0", "w1", "interrupt", "w4"]);
  expect(document.querySelectorAll(".work-said")).toHaveLength(2);
  window.baybo.flushPersist();
  expect(calls(mirror.messages)).toEqual(["bash-1", "bash-4"]);
});

it("heals duplicated steps from an earlier gateway or its cached mirror", () => {
  const stale = { ...ongoing, steps: [...ongoing.steps, ...completed.steps] };
  mount();
  push(baseline([prompt, completed, interjection, stale]));
  window.baybo.flushPersist();
  expect(calls(mirror.messages)).toEqual(["bash-1", "bash-4"]);
  expect(document.querySelectorAll(".work-said")).toHaveLength(2);
  const old = [user(0), bash(1, false), user(3), {
    ...bash(4, true), steps: [...bash(4, true).steps, ...bash(1, false).steps],
  }];
  expect(calls(sanitizeRestoredRows(old))).toEqual(["bash-1", "bash-4"]);
});

it("recovers an interjection when leaving just after the reply but before its placement page", () => {
  const chat = mount();
  push(baseline([prompt]));
  push({ kind: "turn_state", active: true, started_at: start });
  act(send);
  push({ kind: "message", role: "user", content: "继续", platform_msg_id: "interrupt" });
  push({ kind: "message", role: "assistant", content: "done", ordinal: 4 });
  window.baybo.flushPersist();
  chat.unmount();
  mount(mirror);
  act(send);
  expect(syncs[syncs.length - 1]).toBeNull();
  push(baseline([prompt, completed, interjection, { ...prompt, id: "m4", ordinal: 4, role: "assistant", text: "done" }]));
  expect(ids()).toEqual(["m0", "w1", "interrupt", "m4"]);
});

it("places the accepted send during the next long Bash call without waiting for the reply", () => {
  mount();
  push(baseline([prompt]));
  push({ kind: "turn_state", active: true, started_at: start });
  push({ ...first, kind: "tool_started" });
  act(send);
  push({ ...first, kind: "tool_completed", status: "ok" });
  push({ ...second, kind: "tool_started" });
  expect(syncs).toEqual([null, null]);
  push(baseline([prompt, completed, interjection, ongoing]));
  expect(ids()).toEqual(["m0", "w1", "interrupt", "w4"]);
  expect(document.querySelectorAll(".work.active")).toHaveLength(1);
});

it("does not repeat an answer if its final message beats a snapshot of the stream", () => {
  mount();
  push({ kind: "turn_state", active: true, started_at: start });
  push({ kind: "answer_delta", text: "done" });
  push({ kind: "message", role: "assistant", ordinal: 6, content: "done" });
  push(baseline([prompt, completed, interjection, { ...ongoing, steps: [...ongoing.steps, { kind: "prose", text: "done" }] }]));
  expect(document.querySelectorAll(".work-said")).toHaveLength(2);
  expect(ids()).toEqual(["m0", "w1", "interrupt", "w4", "m6"]);
});

it("keeps a late send below the answer when inactive beats the final message", () => {
  mount();
  push(baseline([prompt]));
  push({ kind: "turn_state", active: true, started_at: start });
  push({ kind: "turn_state", active: false });
  act(send);
  push({ kind: "message", role: "assistant", ordinal: 2, content: "done" });
  act(() => window.baybo.sendConfirmed("interrupt", 3));
  expect(ids()).toEqual(["m0", "m2", "interrupt"]);
});

it("requests placement for a missing outbox row replayed after an offscreen reply", () => {
  const reply: ChatMsg = { id: "m4", ordinal: 4, role: "assistant", content: "done" };
  mount({ messages: [user(0), reply], lastOrdinal: 4, oldestOrdinal: 0, hasMoreOlder: false });
  const replay = () => window.baybo.userSent({ msgId: "interrupt", text: "继续", attachments: [], replay: true });
  act(replay);
  act(replay);
  push({ ...baseline([prompt]), since_ordinal: 4, next_cursor: 4, rows: [] });
  expect(syncs).toEqual([4, null]);
  push(baseline([prompt, completed, interjection, { ...prompt, id: "m4", ordinal: 4, role: "assistant", text: "done" }]));
  expect(ids()).toEqual(["m0", "w1", "interrupt", "m4"]);
});

it("keeps restored sends in both directions of ordinal order", () => {
  const early = { ...user(5), ordinal: undefined };
  const reply: ChatMsg = { id: "m4", ordinal: 4, role: "assistant", content: "done" };
  mount({ messages: [user(0), early, reply], lastOrdinal: 4, oldestOrdinal: 0, hasMoreOlder: false });
  act(() => window.baybo.sendConfirmed(early.id, 5));
  expect(ids()).toEqual(["send-0", "m4", "send-5"]);
});

it("survives re-entry, echoed sends and overlapping Bash frames in varied orders", { timeout: 60000 }, () => {
  for (let seed = 1; seed <= 64; seed++) {
    const pick = random(Math.imul(seed, 0x9e3779b9));
    const label = `seed ${seed}`;
    let chat = mount();
    const reopen = () => {
      window.baybo.flushPersist();
      chat.unmount();
      chat = mount(mirror);
    };
    push(baseline([prompt]));
    push({ kind: "turn_state", active: true, started_at: start });
    push({ kind: "answer_delta", text: narration.text });
    push({ kind: "tool_started", tool: "Bash", call_id: first.call_id, message_ordinal: 1 });
    const echo = () => window.baybo.pushFrame(JSON.stringify({
      kind: "message", role: "user", content: "继续", platform_msg_id: "interrupt",
    }));
    for (const fn of pick(2) === 1 ? [send, echo] : [echo, send]) {
      act(fn);
      if (pick(2) === 1) reopen();
    }
    push({ ...first, kind: "tool_completed", status: "ok" });
    const livePage = baseline([prompt, completed, interjection, ongoing]);
    const startSecond = { ...second, kind: "tool_started" };
    const incoming = [snapshot, livePage, startSecond];
    while (incoming.length > 0) {
      push(incoming.splice(pick(incoming.length), 1)[0]);
      if (pick(3) === 1) reopen();
    }
    act(send);
    window.baybo.flushPersist();
    expect(ids(), label).toEqual(["m0", "w1", "interrupt", "w4"]);
    expect(calls(mirror.messages), label).toEqual(["bash-1", "bash-4"]);
    expect(document.querySelectorAll(".work-said"), label).toHaveLength(2);
    const late = () => window.baybo.userSent({ msgId: "late", text: "继续", attachments: [] });
    act(late);
    if (pick(2) === 1) reopen();
    const answer = { ...prompt, id: "m6", ordinal: 6, role: "assistant", text: "done" };
    const finished = { ...ongoing, steps: [narration, { ...second, result_ordinal: 5 }], turn_complete: true };
    const finalPage = baseline([prompt, completed, interjection, finished, answer]);
    const reply = { ...answer, content: answer.text };
    for (const event of pick(2) === 1 ? [reply, finalPage] : [finalPage, reply]) {
      act(late);
      push(event);
      if (pick(2) === 1) reopen();
    }
    expect(ids(), label).toEqual(["m0", "w1", "interrupt", "w4", "m6", "late"]);
    expect(document.querySelectorAll(".work.active"), label).toHaveLength(0);
    chat.unmount();
  }
});
