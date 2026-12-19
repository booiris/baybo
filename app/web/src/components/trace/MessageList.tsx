import { useEffect, useMemo, useState } from 'react';
import {
  RiArrowDownSLine,
  RiArrowRightSLine,
  RiBrainLine,
  RiCornerDownLeftLine,
  RiRobot2Line,
  RiToolsLine,
  RiUser3Line,
  RiCpuLine,
} from 'react-icons/ri';
import type { ChatMessage, ContentBlock, Role, SecretKind } from '../../types/trace';
import { TraceRows, WINDOW_THRESHOLD, type TraceBlock } from './TraceRows';
import { renderWithSanitizeChips } from './SanitizeChip';

const ROLE_META: Record<Role, { label: string; icon: React.ComponentType<{ className?: string }>; accent: string }> = {
  system: { label: 'System', icon: RiCpuLine, accent: 'text-ink-soft' },
  user: { label: 'User', icon: RiUser3Line, accent: 'text-accent' },
  assistant: { label: 'Assistant', icon: RiRobot2Line, accent: 'text-ok' },
  tool: { label: 'Tool', icon: RiToolsLine, accent: 'text-warn' },
};

const TEXT_CLIP_THRESHOLD = 2_000;

function previewLine(blocks: ContentBlock[], toolNames: Map<string, string>): string {
  for (const b of blocks) {
    if ('Text' in b) return b.Text.slice(0, 160);
    if ('ToolUse' in b) return `→ ${b.ToolUse.name}(...)`;
    if ('ToolResult' in b) {
      const name = toolNames.get(b.ToolResult.tool_use_id);
      return name ? `← ${name} result` : `← result(${b.ToolResult.tool_use_id})`;
    }
    if ('Thinking' in b) return '(thinking)';
    if ('Image' in b) return '(image)';
    if ('Audio' in b) return '(audio)';
    if ('File' in b) return `(file: ${b.File.filename})`;
  }
  return '(empty)';
}

function ClippedText({
  text,
  kindHint,
  expanded = false,
}: {
  text: string;
  kindHint?: SecretKind;
  /** Start unclipped because someone was sent here. Still collapsible after —
   *  this sets the initial state, it does not lock it. */
  expanded?: boolean;
}) {
  const [open, setOpen] = useState(expanded);
  useEffect(() => {
    if (expanded) setOpen(true);
  }, [expanded]);
  if (text.length <= TEXT_CLIP_THRESHOLD) {
    return (
      <pre className="whitespace-pre-wrap wrap-anywhere font-sans text-sm leading-relaxed text-ink">
        {renderWithSanitizeChips(text, kindHint)}
      </pre>
    );
  }
  const visible = open ? text : `${text.slice(0, TEXT_CLIP_THRESHOLD)}\n…`;
  return (
    <div>
      <pre className="whitespace-pre-wrap wrap-anywhere font-sans text-sm leading-relaxed text-ink">
        {renderWithSanitizeChips(visible, kindHint)}
      </pre>
      <button
        type="button"
        onClick={() => setOpen((v) => !v)}
        className="mt-1 text-xs font-medium text-accent hover:underline cursor-pointer"
      >
        {open ? 'Collapse' : `Show full (${text.length.toLocaleString()} chars)`}
      </button>
    </div>
  );
}

function ContentBlockView({
  block,
  kindHint,
  toolNames,
  expanded = false,
}: {
  block: ContentBlock;
  kindHint?: SecretKind;
  toolNames: Map<string, string>;
  /** This block's message is the target of a jump, so show its contents
   *  rather than the header someone has to click again. */
  expanded?: boolean;
}) {
  // Tool / structured blocks default-collapsed (they're noisy).
  const isStructured =
    'ToolUse' in block ||
    'ToolResult' in block ||
    'Thinking' in block ||
    'Image' in block ||
    'Audio' in block ||
    'File' in block;
  const [open, setOpen] = useState(!isStructured || expanded);
  useEffect(() => {
    if (expanded) setOpen(true);
  }, [expanded]);

  if ('Text' in block) {
    return <ClippedText text={block.Text} kindHint={kindHint} expanded={expanded} />;
  }

  let label = '';
  let body: React.ReactNode = null;
  if ('ToolUse' in block) {
    label = `tool_use → ${block.ToolUse.name}`;
    body = (
      <pre className="whitespace-pre-wrap break-all font-mono text-[13px] text-ink-soft bg-canvas border border-line rounded-xl p-2">
        {JSON.stringify(block.ToolUse.input, null, 2)}
      </pre>
    );
  } else if ('ToolResult' in block) {
    const name = toolNames.get(block.ToolResult.tool_use_id);
    label = name ? `tool_result ← ${name}` : `tool_result (${block.ToolResult.tool_use_id})`;
    body = (
      <pre className="whitespace-pre-wrap break-words font-mono text-[13px] text-ink bg-canvas border border-line rounded-xl p-2">
        {renderWithSanitizeChips(block.ToolResult.content, kindHint)}
      </pre>
    );
  } else if ('Thinking' in block) {
    label = 'thinking';
    body = (
      <div className="space-y-1">
        {block.Thinking.content.map((c, i) => (
          <pre
            key={i}
            className="whitespace-pre-wrap break-words text-[13px] text-ink-soft bg-canvas border border-line rounded-xl p-2 italic"
          >
            {c.kind === 'text' ? c.text : c.kind === 'summary' ? c.text : '(redacted)'}
          </pre>
        ))}
      </div>
    );
  } else if ('Image' in block) {
    label = `image (${block.Image.mime_type})`;
    body = <span className="font-mono text-[13px] break-all">blob: {block.Image.blob.blob_id}</span>;
  } else if ('Audio' in block) {
    label = `audio (${block.Audio.mime_type})`;
    body = <span className="font-mono text-[13px] break-all">blob: {block.Audio.blob.blob_id}</span>;
  } else if ('File' in block) {
    label = `file: ${block.File.filename}`;
    body = (
      <span className="text-[13px] break-all">
        {block.File.mime_type} — blob: {block.File.blob.blob_id}
      </span>
    );
  }

  return (
    <div className="border border-line rounded-xl bg-canvas">
      <button
        type="button"
        onClick={() => setOpen((v) => !v)}
        className="w-full flex items-center gap-2 px-2 py-1 text-left text-xs font-medium text-ink-soft hover:text-ink cursor-pointer break-all"
      >
        {open ? <RiArrowDownSLine className="shrink-0" /> : <RiArrowRightSLine className="shrink-0" />}
        {label}
      </button>
      {open && <div className="px-2 pb-2">{body}</div>}
    </div>
  );
}

function MessageCard({
  message,
  index,
  open,
  onToggle,
  focused,
  kindHint,
  toolNames,
}: {
  message: ChatMessage;
  /** Position in the whole input, so a caller that knows only a message
   *  number (the context breakdown) can scroll to this card. */
  index: number;
  open: boolean;
  onToggle: () => void;
  focused: boolean;
  kindHint?: SecretKind;
  toolNames: Map<string, string>;
}) {
  const meta = ROLE_META[message.role];
  const Icon = meta.icon;

  return (
    <div
      data-msg-index={index}
      className={`overflow-hidden border rounded-xl bg-surface ${
        focused ? 'border-brand ring-2 ring-brand' : 'border-line'
      }`}
    >
      <button
        type="button"
        onClick={onToggle}
        aria-expanded={open}
        className="w-full flex items-center gap-2 px-3 py-2.5 text-left hover:bg-hover cursor-pointer"
      >
        {open ? <RiArrowDownSLine className="text-ink-soft" /> : <RiArrowRightSLine className="text-ink-soft" />}
        <Icon className={`text-base ${meta.accent}`} />
        <span className="font-medium text-xs">{meta.label}</span>
        {message.source === 'user_interjection' && (
          <span
            title="Sent mid-turn while the agent was working (steering); folded into this turn's input"
            className="inline-flex items-center gap-1 border border-line rounded bg-warn/15 px-1.5 py-0.5 text-[11px] font-medium text-warn"
          >
            <RiCornerDownLeftLine className="text-xs" />
            Interjected
          </span>
        )}
        <span className="ml-auto text-ink-soft text-[13px] truncate max-w-[60%]">
          {previewLine(message.content, toolNames)}
        </span>
      </button>
      {open && (
        <div className="px-3 pb-3 pt-3 space-y-2 border-t border-line">
          {message.content.map((c, i) => (
            <ContentBlockView key={i} block={c} kindHint={kindHint} toolNames={toolNames} expanded={focused} />
          ))}
        </div>
      )}
    </div>
  );
}

export function MessageList({
  messages,
  kindHint,
  foldHistory = true,
  focusIndex = null,
}: {
  messages: ChatMessage[];
  kindHint?: SecretKind;
  /**
   * Hide everything before the trailing non-assistant run behind a
   * "show earlier messages" toggle. Right for one LLM call's inputs
   * (focus on the new prompt); wrong for a full session transcript,
   * where every turn should render as its own visible card.
   */
  foldHistory?: boolean;
  /** Message to reveal and highlight — the target of a jump from the context
   *  breakdown. Folded history is force-opened when the target is inside it,
   *  or the jump would scroll to an element that is not mounted. */
  focusIndex?: number | null;
}) {
  // Build a lookup so ToolResult blocks can show the tool name they
  // pair with — the wire only carries `tool_use_id` on results.
  const toolNames = useMemo(() => {
    const m = new Map<string, string>();
    for (const msg of messages) {
      for (const block of msg.content) {
        if ('ToolUse' in block) m.set(block.ToolUse.id, block.ToolUse.name);
      }
    }
    return m;
  }, [messages]);

  // First index of the trailing run of non-assistant messages — the new
  // prompt or tool results that drove this LLM call. Everything before
  // is prior history and stays hidden behind a toggle so the current
  // input is visible without scrolling past long chat histories.
  const currentInputStart = useMemo(() => {
    if (!foldHistory) return 0;
    for (let i = messages.length - 1; i >= 0; i--) {
      if (messages[i].role === 'assistant') return i + 1;
    }
    return 0;
  }, [messages, foldHistory]);

  const [showHistory, setShowHistory] = useState(false);
  const [overrides, setOverrides] = useState(() => new Map<number, boolean>());
  useEffect(() => {
    if (focusIndex == null) return;
    if (focusIndex < currentInputStart) setShowHistory(true);
    setOverrides((prev) => new Map(prev).set(focusIndex, true));
  }, [focusIndex, currentInputStart]);

  if (messages.length === 0) {
    return <div className="text-ink-soft text-[13px]">No messages.</div>;
  }

  const first = showHistory ? 0 : currentInputStart;
  const cards: TraceBlock[] = messages.slice(first).map((message, i) => {
    const index = first + i;
    const open = overrides.get(index) ?? (message.role !== 'system' && index >= currentInputStart);
    return {
      key: String(index),
      selected: focusIndex === index,
      height: open ? 100 : 48,
      render: () => (
        <div className="pb-2">
          <MessageCard
            message={message}
            index={index}
            focused={focusIndex === index}
            open={open}
            onToggle={() => setOverrides((prev) => new Map(prev).set(index, !open))}
            kindHint={kindHint}
            toolNames={toolNames}
          />
        </div>
      ),
    };
  });

  return (
    <div className="space-y-2">
      <div className="text-xs text-ink-soft font-medium">
        <RiBrainLine className="inline mr-1" />
        {messages.length} {messages.length === 1 ? 'message' : 'messages'}
      </div>
      {currentInputStart > 0 && (
        <button
          type="button"
          onClick={() => setShowHistory((v) => !v)}
          className="w-full flex items-center gap-2 px-3 py-2 text-left text-xs font-medium text-ink-soft hover:text-ink border border-dashed border-line rounded-xl bg-canvas hover:bg-hover cursor-pointer"
        >
          {showHistory ? (
            <RiArrowDownSLine className="text-ink-soft" />
          ) : (
            <RiArrowRightSLine className="text-ink-soft" />
          )}
          {showHistory ? 'Hide' : 'Show'} {currentInputStart} earlier {currentInputStart === 1 ? 'message' : 'messages'}
        </button>
      )}
      <div className={cards.length > WINDOW_THRESHOLD ? 'max-h-[55vh] overflow-y-auto' : ''}>
        <TraceRows rows={cards} />
      </div>
    </div>
  );
}
