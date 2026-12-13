import { createContext, memo, useContext, useState, type ReactNode } from 'react';
import { RiArrowRightSLine } from 'react-icons/ri';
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

async function fetchDetail({ client, sessionId, run }: ToolSource, call_id: string, message_ordinal: number) {
  const { data } = run
    ? await client.GET('/v1/projects/{project_id}/issues/{number}/runs/{attempt}/tool-calls/{call_id}', {
        params: { query: { message_ordinal }, path: { ...run, call_id } },
      })
    : await client.GET('/v1/chat/sessions/{session_id}/tool-calls/{call_id}', {
        params: { query: { message_ordinal }, path: { session_id: sessionId, call_id } },
      });
  if (!data) throw new Error('Tool input unavailable');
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
          {Object.keys(options).length > 0 && <JsonBlock value={options} />}
          <CodeBlock code={text} language={tool === 'Bash' ? 'bash' : 'text'} />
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

function JsonBlock({ value }: { value: unknown }) {
  return <CodeBlock code={JSON.stringify(value, null, 2)} language="json" />;
}

type HeaderProps = { callId?: string; ordinal?: number; children: ReactNode };

export function ToolCallHeader({ callId, ordinal, children }: HeaderProps) {
  const source = useContext(ToolSourceContext);
  if (!source || ordinal === undefined || callId === undefined || callId === '') return children;
  return (
    <ExpandableCall key={JSON.stringify([source.sessionId, ordinal, callId])} source={source} callId={callId} ordinal={ordinal}>
      {children}
    </ExpandableCall>
  );
}

function ExpandableCall({ source, callId, ordinal, children }: Required<HeaderProps> & { source: ToolSource }) {
  const [open, setOpen] = useState(false);
  const [detail, setDetail] = useState<Detail | 'loading' | 'error'>();
  const load = () => {
    setDetail('loading');
    void fetchDetail(source, callId, ordinal).then(setDetail, () => setDetail('error'));
  };
  return (
    <>
      <button
        type="button"
        className="flex items-center gap-1 rounded text-left hover:bg-ink/5"
        aria-expanded={open}
        onClick={() => {
          if (!open && (detail === undefined || detail === 'error')) load();
          setOpen(!open);
        }}
      >
        <RiArrowRightSLine aria-hidden className={`shrink-0 text-sm ${open ? 'rotate-90' : ''}`} />
        {children}
      </button>
      {open && (
        <div className="ml-5 my-1 min-w-0 max-h-72 overflow-auto text-ink-soft">
          {detail === 'error' ? (
            <span role="alert">Tool input unavailable. <button type="button" className="underline" onClick={load}>Retry</button></span>
          ) : detail === 'loading' || detail === undefined ? (
            <span role="status">Loading input…</span>
          ) : <ToolInput {...detail} />}
        </div>
      )}
    </>
  );
}
