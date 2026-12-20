import { act, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import "./i18n";
import { ToolSession } from "./ToolCall";
import type { WorkStep } from "./types";
import { WorkBlockView } from "./WorkBlock";

const postMessage = vi.fn<(message: unknown) => Promise<string>>();
const onToggle = vi.fn();
const input = { command: "echo hello", timeout: 5 };
const result = {
  output: JSON.stringify({ stdout: "hello", stderr: "warning", exit_code: 1 }),
  elapsed_ms: 72,
};
const response = JSON.stringify({ call_id: "c", tool: "Bash", input, result });

function view(changes: Partial<Extract<WorkStep, { kind: "tool" }>>, session?: string) {
  const step: WorkStep = {
    kind: "tool", tool: "Bash", callId: "c", messageOrdinal: 0, status: "ok", label: "echo hello", ...changes,
  };
  return (
    <ToolSession value={session}>
      <WorkBlockView row={{ role: "work", id: "w1", active: false, steps: [step] }} defaultExpanded onToggle={onToggle} />
    </ToolSession>
  );
}

beforeEach(() => {
  postMessage.mockReset();
  onToggle.mockClear();
  vi.stubGlobal("webkit", { messageHandlers: { toolCallDetail: { postMessage } } });
});
afterEach(() => vi.unstubAllGlobals());

function toggle() {
  fireEvent.click(screen.getByRole("button", { name: /Bash/ }));
}

it("copies a multiline Bash command without its prompt", () => {
  const command = "cd app/ios\ngit status --short";
  const writeText = vi.fn().mockResolvedValue(undefined);
  vi.stubGlobal("navigator", { clipboard: { writeText } });
  render(view({ input: { command } }, "chat"));
  toggle();
  expect(screen.getByText("$")).toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Copy code" }));
  expect(writeText).toHaveBeenCalledWith(command);
});

it("opens inline input offline, loads output once and keeps input visible when output folds", async () => {
  postMessage.mockResolvedValue(response);
  const { container } = render(view({ input, resultOrdinal: 4 }, "chat"));
  toggle();
  expect(onToggle).toHaveBeenCalledWith(true);
  expect(container.querySelector("code")).toHaveTextContent("echo hello");
  expect(screen.getByText("Options")).toBeInTheDocument();
  expect(postMessage).not.toHaveBeenCalled();
  fireEvent.click(screen.getByText("Show output"));
  expect(await screen.findByText("hello")).toBeInTheDocument();
  expect(screen.getByText("warning")).toBeInTheDocument();
  expect(screen.getByText("Exit 1")).toBeInTheDocument();
  expect(screen.getByText("72 ms")).toBeInTheDocument();
  expect(postMessage).toHaveBeenCalledWith({ sessionId: "chat", callId: "c", messageOrdinal: 0, resultOrdinal: 4 });
  fireEvent.click(screen.getByText("Hide output"));
  expect(screen.queryByText("warning")).toBeNull();
  expect(container.querySelector("code")).toHaveTextContent("echo hello");
  toggle();
  toggle();
  fireEvent.click(screen.getByText("Show output"));
  expect(screen.getByText("warning")).toBeInTheDocument();
  expect(postMessage).toHaveBeenCalledTimes(1);
});

it("only announces loading when the lookup takes time", async () => {
  let resolve!: (json: string) => void;
  postMessage.mockReturnValueOnce(new Promise<string>((done) => { resolve = done; }));
  render(view({ resultOrdinal: 4 }, "chat"));
  toggle();
  expect(screen.queryByRole("status")).toBeNull();
  expect(await screen.findByRole("status")).toHaveTextContent("Loading details");
  await act(async () => resolve(response));
  expect(screen.queryByRole("status")).toBeNull();
  expect(screen.getByText("warning")).toBeInTheDocument();
});

it("ignores an input-only response overtaken by completion and resets on retarget", async () => {
  let resolve!: (json: string) => void;
  postMessage.mockReturnValueOnce(new Promise<string>((done) => { resolve = done; })).mockResolvedValueOnce(response);
  const { rerender } = render(view({ status: "running" }, "a"));
  toggle();
  expect(postMessage).toHaveBeenCalledWith(expect.objectContaining({ resultOrdinal: null }));
  rerender(view({ resultOrdinal: 2 }, "a"));
  expect(await screen.findByText("warning")).toBeInTheDocument();
  await act(async () => resolve(JSON.stringify({ call_id: "c", tool: "Bash", input })));
  expect(screen.getByText("warning")).toBeInTheDocument();
  rerender(view({ resultOrdinal: 2 }, "b"));
  expect(screen.queryByText("warning")).toBeNull();
  expect(postMessage).toHaveBeenCalledTimes(2);
});

it("rejects mismatched replies and retries on demand", async () => {
  postMessage.mockResolvedValueOnce(JSON.stringify({ call_id: "other", input, tool: "Bash", result })).mockResolvedValueOnce(response);
  render(view({ resultOrdinal: 3 }, "run"));
  toggle();
  fireEvent.click(await screen.findByText(/Tap to retry/));
  expect(await screen.findByText("warning")).toBeInTheDocument();
  expect(postMessage).toHaveBeenCalledTimes(2);
});

it("leaves unsupported rows static but permits inline input without a remote source", () => {
  const { rerender, container } = render(view({}));
  expect(screen.queryByRole("button", { name: /Bash/ })).toBeNull();
  rerender(view({ tool: "Edit", label: "file", input: { old_string: "before", new_string: "after" }, resultOrdinal: 3 }));
  fireEvent.click(screen.getByRole("button", { name: /Edit/ }));
  expect(container.querySelector("code")?.textContent).toBe("- before\n+ after");
  expect(screen.queryByText("Show output")).toBeNull();
  expect(postMessage).not.toHaveBeenCalled();
});
