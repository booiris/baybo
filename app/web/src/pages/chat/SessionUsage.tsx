import { useCallback, useEffect, useId, useRef, useState } from 'react';
import { RiArrowUpSLine, RiBarChartLine } from 'react-icons/ri';
import type { AdminClient } from '../../api/client';
import type { components } from '../../api/schema';
import { useDismiss } from '../../components/useDismiss';
import { formatTokens } from '../../formatTokens';

type Usage = components['schemas']['ChatSessionUsage'];

export function SessionUsage({
  client,
  sessionId,
  busy,
  lastRow,
}: {
  client: AdminClient;
  sessionId: string;
  busy: boolean;
  lastRow: string;
}) {
  const [usage, setUsage] = useState<Usage>();
  useEffect(() => {
    if (busy) return;
    const controller = new AbortController();
    const { signal } = controller;
    // Coalesce the last stream frame and sync echo. Cost records persist asynchronously.
    const timer = window.setTimeout(() => {
      void client
        .GET('/v1/chat/sessions/{session_id}/usage', {
          params: { path: { session_id: sessionId } },
          signal,
        })
        .then(({ data }) => {
          if (!signal.aborted) setUsage(data);
        })
        .catch(() => {
          if (!signal.aborted) setUsage(undefined);
        });
    }, 300);
    return () => {
      window.clearTimeout(timer);
      controller.abort();
    };
  }, [client, sessionId, busy, lastRow]);

  return usage && usage.calls > 0 ? <UsageDetails usage={usage} /> : null;
}

function UsageDetails({ usage }: { usage: Usage }) {
  const [open, setOpen] = useState(false);
  const id = useId();
  const root = useRef<HTMLDivElement>(null);
  const trigger = useRef<HTMLButtonElement>(null);
  const close = useCallback(() => setOpen(false), []);
  useDismiss({ open, root, trigger, onDismiss: close });
  const total = usage.input_tokens + usage.output_tokens;
  return (
    <div ref={root} className="contents tabular-nums">
      <button
        ref={trigger}
        type="button"
        title="Session usage"
        aria-expanded={open}
        aria-controls={open ? id : undefined}
        onClick={() => setOpen(!open)}
        className="absolute top-full mt-0.5 left-1/2 -translate-x-1/2 flex items-center gap-1.5 whitespace-nowrap rounded-md px-2 py-1 text-[11px] text-ink-soft hover:bg-hover hover:text-ink aria-expanded:bg-hover"
      >
        <RiBarChartLine aria-hidden className="text-sm" />
        {usage.calls.toLocaleString()} {usage.calls === 1 ? 'call' : 'calls'}
        <span aria-hidden>·</span>
        {formatTokens(total)} tokens
        <RiArrowUpSLine aria-hidden className={open ? 'rotate-180' : ''} />
      </button>
      {open ? (
        <section
          id={id}
          aria-label="Session usage"
          className="absolute bottom-full z-40 mb-2 left-1/2 -translate-x-1/2 w-64 max-h-[35vh] overflow-y-auto rounded-2xl bg-surface shadow-panel p-4 text-xs text-ink"
        >
          <h3 className="font-medium mb-3">Session usage</h3>
          <dl className="grid grid-cols-[1fr_auto] gap-y-2 text-ink-soft [&_dd]:text-right [&_dd]:text-ink">
            <dt>Model calls</dt>
            <dd>{usage.calls.toLocaleString()}</dd>
            <dt>Input tokens</dt>
            <dd>{usage.input_tokens.toLocaleString()}</dd>
            {usage.cached_input_tokens > 0 ? (
              <>
                <dt className="pl-3">Cache reads</dt>
                <dd>{usage.cached_input_tokens.toLocaleString()}</dd>
              </>
            ) : null}
            {usage.cache_creation_input_tokens > 0 ? (
              <>
                <dt className="pl-3">Cache writes</dt>
                <dd>{usage.cache_creation_input_tokens.toLocaleString()}</dd>
              </>
            ) : null}
            <dt>Output tokens</dt>
            <dd>{usage.output_tokens.toLocaleString()}</dd>
            <dt className="border-t border-line pt-2 font-medium text-ink">Total tokens</dt>
            <dd className="border-t border-line pt-2 font-medium">{total.toLocaleString()}</dd>
          </dl>
        </section>
      ) : null}
    </div>
  );
}
