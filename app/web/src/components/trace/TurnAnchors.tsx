/**
 * The turn column — a document-outline-style list of the trace's turns that
 * doubles as jump-anchors. Each entry previews the user input that started the
 * turn, so you can tell the turns apart by what was asked rather than by number.
 * Clicking one selects the turn and scrolls the tree to it (`data-turn-id`).
 */
import { useLayoutEffect, useRef } from 'react';
import type { SessionMessageRow, TraceOverview, TurnTrace } from '../../types/trace';
import {
  formatDuration,
  formatTok,
  transcriptInputText,
  turnDurationMs,
  turnInputText,
  turnTokens,
} from './traceFormat';
import { partitionTranscript, turnLabels, turnRollup } from './traceTreeModel';
import { TraceRows, WINDOW_THRESHOLD } from './TraceRows';
import { scrollToAnchor, traceSelector } from './scrollToAnchor';

export function TurnAnchors({
  overview,
  turnTraces,
  messageLog,
  activeTurnId,
  onSelectTurn,
}: {
  overview: TraceOverview;
  turnTraces: Map<string, TurnTrace>;
  messageLog: SessionMessageRow[];
  activeTurnId: string;
  onSelectTurn: (turnId: string) => void;
}) {
  const jump = (turnId: string) => {
    onSelectTurn(turnId);
    scrollToAnchor(traceSelector({ turnId }));
  };

  const selected = useRef<HTMLButtonElement>(null);
  useLayoutEffect(() => {
    if (overview.turns.length <= WINDOW_THRESHOLD) selected.current?.scrollIntoView({ block: 'nearest' });
  }, [activeTurnId, overview.turns.length]);

  const labels = turnLabels(overview.turns);
  const transcripts = partitionTranscript(messageLog, overview.turns);

  return (
    <div className="flex-1 min-h-0 flex flex-col overflow-y-auto bg-canvas p-2 gap-1">
      <div className="flex items-center gap-2 px-2 py-2 text-[13px] font-medium sticky -top-2 bg-canvas">
        Turns <span className="text-xs tabular-nums text-ink-soft">{overview.turns.length}</span>
      </div>
      <div className="min-h-0 overflow-y-auto">
        <TraceRows
          rows={overview.turns.map((j, i) => ({
            key: j.turn_id,
            selected: j.turn_id === activeTurnId,
            height: 92,
            render: () => {
              const trace = turnTraces.get(j.turn_id);
              const rollup = turnRollup(j, trace);
              const active = j.turn_id === activeTurnId;
              const tokens = turnTokens(j, trace);
              const dur = turnDurationMs(j, trace);
              // A stepless turn (external agent) has no LLM span to read the prompt
              // off, so fall back to its own slice of the transcript — otherwise the
              // whole anchor column of an external session reads "no user input
              // recorded" over transcripts that open with exactly that prompt.
              const input =
                trace && trace.steps.length > 0
                  ? turnInputText(trace, messageLog)
                  : transcriptInputText(transcripts.get(j.turn_id) ?? []);

              return (
                <button
                  key={j.turn_id}
                  ref={active ? selected : undefined}
                  type="button"
                  aria-current={active}
                  onClick={() => jump(j.turn_id)}
                  title={input ?? `${labels[i].long} · ${j.turn_status_kind}`}
                  className={`w-full mb-1 px-2.5 py-2.5 rounded-xl shrink-0 text-left transition-colors ${
                    active ? 'bg-selected' : 'hover:bg-hover'
                  }`}
                >
                  <div className="flex items-center gap-1.5 min-w-0">
                    <span className="text-xs font-medium truncate" title={labels[i].long}>
                      {labels[i].long}
                    </span>
                    <span className="text-[11px] text-ink-soft truncate">
                      {j.turn_status_kind.replaceAll('_', ' ')}
                    </span>
                    {rollup.hasFailure && (
                      <span title="Contains failures" className="ml-auto shrink-0 w-1.5 h-1.5 rounded-full bg-err" />
                    )}
                  </div>
                  <div
                    className={`mt-1 text-[13px] leading-snug line-clamp-2 wrap-anywhere ${
                      input != null ? 'text-ink' : 'text-ink-soft italic'
                    }`}
                  >
                    {input ?? (trace ? 'no user input recorded' : 'loading…')}
                  </div>
                  <div className="mt-1.5 text-[11px] text-ink-soft tabular-nums">
                    ↑{formatTok(tokens.input)} ↓{formatTok(tokens.output)} · {formatDuration(dur)}
                  </div>
                </button>
              );
            },
          }))}
        />
      </div>
    </div>
  );
}
