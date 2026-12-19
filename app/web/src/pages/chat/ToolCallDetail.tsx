import { createContext, memo, useContext, useEffect, useRef, useState, type ReactNode } from 'react';
import { RiArrowRightSLine, RiFileEditLine, RiFileTextLine, RiSearchLine, RiTerminalBoxLine, RiToolsLine } from 'react-icons/ri';
import type { AdminClient } from '../../api/client';
import type { components } from '../../api/schema';
import { CodeBlock } from '../../components/MarkdownCodeBlock';

type Detail = components['schemas']['ChatToolCall'];
export type ToolSource = {
  client: AdminClient;
  sessionId: string;
  run?: { project_id: string; number: number; attempt: number };
};

export const ToolSourceContext = createContext<ToolSource | undefined>(undefined);

async function fetchDetail({ client, sessionId, run }: ToolSource, call_id: string, message_ordinal: number, result_ordinal?: number) {
  const { data } = run
    ? await client.GET('/v1/projects/{project_id}/issues/{number}/runs/{attempt}/tool-calls/{call_id}', {
        params: { query: { message_ordinal, result_ordinal }, path: { ...run, call_id } },
      })
    : await client.GET('/v1/chat/sessions/{session_id}/tool-calls/{call_id}', {
        params: { query: { message_ordinal, result_ordinal }, path: { session_id: sessionId, call_id } },
      });
  if (!data) throw new Error('Tool details unavailable');
  return data;
}

const ToolInput = memo(function ToolInput({ tool, input }: Detail) {
  if (input !== null && typeof input === 'object' && !Array.isArray(input)) {
    const fields = input as Record<string, unknown>;
    const primary =
      tool === 'Bash' ? 'command' :
      tool === 'Write' ? 'content' :
      tool === 'spawn_subagent' ? 'prompt' : null;
    const text = primary && fields[primary];
    if (primary && typeof text === 'string') {
      const options = { ...fields };
      delete options[primary];
      return (
        <>
          <CodeBlock caption={tool === 'Bash' ? '$' : 'IN'} code={text} language={tool === 'Bash' ? 'bash' : 'text'} />
          {Object.keys(options).length > 0 && (
            <details>
              <summary className="cursor-pointer px-3 py-1 text-xs">Options</summary>
              <JsonBlock value={options} />
            </details>
          )}
        </>
      );
    }
    const { old_string, new_string, ...options } = fields;
    if (tool === 'Edit' && typeof old_string === 'string' && typeof new_string === 'string') {
      const removed = old_string.replace(/^/gm, '- ');
      const added = new_string.replace(/^/gm, '+ ');
      return (
        <>
          <JsonBlock value={options} />
          <CodeBlock code={removed + '\n' + added} language="diff" />
        </>
      );
    }
  }
  return <JsonBlock value={input} />;
});

function JsonBlock({ value, caption = 'IN' }: { value: unknown; caption?: string }) {
  return <CodeBlock code={JSON.stringify(value, null, 2)} language="json" caption={caption} />;
}

function bashResult(output: string) {
  try {
    const parsed: unknown = JSON.parse(output);
    if (parsed !== null && typeof parsed === 'object') {
      const { exit_code, stdout, stderr, ...extra } = parsed as Record<string, unknown>;
      if (typeof exit_code === 'number' && typeof stdout === 'string' && typeof stderr === 'string') {
        return { exit_code, stdout, stderr, extra };
      }
    }
  } catch {
    // A failure before Bash started or a truncated legacy result is plain text.
  }
  return null;
}

const ToolOutput = memo(function ToolOutput({ tool, result }: Detail) {
  if (!result) return null;
  const { output, elapsed_ms } = result;
  const bash = tool === 'Bash' ? bashResult(output) : null;
  return (
    <section>
      {bash ? (
        <>
          {bash.stdout !== '' && <CodeBlock language="stdout" caption="OUT" code={bash.stdout} />}
          {bash.stderr !== '' && <div className="tool-stderr"><CodeBlock language="stderr" caption="ERR" code={bash.stderr} /></div>}
          {bash.stdout === '' && bash.stderr === '' && <div className="px-3 py-2">No output</div>}
          {Object.keys(bash.extra).length > 0 && <JsonBlock value={bash.extra} caption="OUT" />}
        </>
      ) : output === '' ? <div className="px-3 py-2">No output</div> : <CodeBlock language="text" caption="OUT" code={output} />}
      {(bash || elapsed_ms != null) && (
        <div className="flex items-center gap-3 px-3 py-1 text-[11px] tabular-nums">
          {bash && <span className={bash.exit_code === 0 ? 'text-ok' : 'text-err'}>Exit {bash.exit_code}</span>}
          {elapsed_ms != null && <span>{elapsed_ms.toLocaleString()} ms</span>}
        </div>
      )}
    </section>
  );
});

function toolIcon(tool?: string) {
  switch (tool) {
    case 'Bash': return RiTerminalBoxLine;
    case 'Read': return RiFileTextLine;
    case 'Write':
    case 'Edit': return RiFileEditLine;
    case 'Grep':
    case 'Glob': return RiSearchLine;
    default: return RiToolsLine;
  }
}

type HeaderProps = { input?: unknown; tool?: string; callId?: string; ordinal?: number; resultOrdinal?: number; children: ReactNode };

export function ToolCallHeader({ input, tool, callId, ordinal, resultOrdinal, children }: HeaderProps) {
  const source = useContext(ToolSourceContext);
  const Icon = toolIcon(tool);
  const row = (
    <>
      <Icon aria-hidden className="size-4 shrink-0 text-ink-soft group-hover/tool:hidden group-focus-visible/tool:hidden group-aria-expanded/tool:hidden" />
      {children}
    </>
  );
  const address = source && ordinal !== undefined && callId !== undefined && callId !== ''
    ? { source, callId, ordinal, resultOrdinal } : undefined;
  if (!address && input === undefined) {
    return <div className="flex min-h-6 items-center gap-1.5">{row}</div>;
  }
  return (
    <ExpandableCall key={JSON.stringify([source?.sessionId, ordinal, callId])} address={address}
      inline={input === undefined ? undefined : { input, tool: tool ?? '', call_id: callId ?? '' }}>
      {row}
    </ExpandableCall>
  );
}

type Address = { source: ToolSource; callId: string; ordinal: number; resultOrdinal?: number };

function ExpandableCall({ children, address, inline }: { address?: Address; inline?: Detail; children: ReactNode }) {
  const [showOutput, setShowOutput] = useState(inline === undefined);
  const [open, setOpen] = useState(false);
  const [detail, setDetail] = useState<Detail | 'error'>();
  const requested = useRef<number | null | undefined>(undefined);
  const localOnly = (inline !== undefined || detail !== undefined) && !showOutput;
  const input = inline ?? (detail === 'error' ? undefined : detail);
  useEffect(() => {
    if (!address || localOnly) return;
    const { source, callId, ordinal, resultOrdinal } = address;
    const version = resultOrdinal ?? null;
    if (!open || requested.current === version) return;
    requested.current = version;
    // A completion can arrive before the input-only request resolves.
    void fetchDetail(source, callId, ordinal, resultOrdinal).then(
      (data) => { if (requested.current === version) setDetail(data); },
      () => { if (requested.current === version) setDetail('error'); },
    );
  }, [open, address, localOnly, detail]);
  return (
    <>
      <button
        type="button"
        className="group/tool flex min-h-6 cursor-pointer items-center gap-1.5 rounded text-left"
        aria-expanded={open}
        onClick={() => setOpen(!open)}
      >
        <RiArrowRightSLine aria-hidden className={`size-4 shrink-0 ${open ? 'rotate-90' : 'hidden group-hover/tool:block group-focus-visible/tool:block'}`} />
        {children}
      </button>
      {open && (
        <div className="tool-detail my-1 ml-1 min-w-0 overflow-hidden rounded-xl border border-ink/10 bg-ink/3 text-xs text-ink-soft">
          {input && <ToolInput {...input} />}
          {address?.resultOrdinal !== undefined && input && (
            <button
              className="flex w-full cursor-pointer items-center gap-1 px-3 py-2 text-left hover:text-ink"
              type="button"
              aria-expanded={showOutput}
              onClick={() => setShowOutput((shown) => !shown)}
            >
              <RiArrowRightSLine aria-hidden className={showOutput ? 'rotate-90' : ''} />
              {showOutput ? 'Hide output' : 'Show output'}
            </button>
          )}
          {localOnly ? null : detail === 'error' ? (
            <span className="block p-3" role="alert">
              Tool details unavailable.{' '}
              <button type="button" className="underline" onClick={() => {
                requested.current = undefined;
                setDetail(undefined);
              }}>Retry</button>
            </span>
          ) : detail === undefined ? (
            <span className="block p-3" role="status">Loading details…</span>
          ) : (
            <ToolOutput {...detail} />
          )}
        </div>
      )}
    </>
  );
}
