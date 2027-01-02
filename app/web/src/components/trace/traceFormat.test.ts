import { describe, expect, it } from 'vitest';
import type {
  ChatMessage,
  LlmCallResult,
  ReplayStep,
  Span,
  Step,
  StepKind,
  TurnInputKind,
  TurnTrace,
} from '../../types/trace';
import {
  compressionTokens,
  stepSummaryText,
  sumLlmTokens,
  traceTokens,
  turnInputText,
  turnOutputText,
} from './traceFormat';

const T0 = '2026-01-01T00:00:00.000Z';
const T1 = '2026-01-01T00:00:01.000Z';

function llmBegin() {
  return { model_id: 'm', provider: 'p', input_messages: [] };
}

function llmSpan(result: LlmCallResult): Span {
  return {
    id: 'span-1',
    step_id: 'step-1',
    kind: {
      kind: 'llm_call',
      begin: llmBegin(),
      result,
    },
    parallel_group: null,
    started_at: T0,
    ended_at: T1,
    outcome: { outcome: 'ok' },
  };
}

function step(kind: StepKind): Step {
  return {
    id: 'step-1',
    turn_id: 'turn-1',
    kind,
    started_at: T0,
    ended_at: T1,
    outcome: { outcome: 'ok' },
  };
}

describe('compressionTokens', () => {
  it('does not re-add the cache buckets already inside input_tokens', () => {
    // `input_tokens` is the whole prompt on every provider — the cache figures
    // are a billing-tier breakdown of it, not extra context beside it. Adding
    // them back inflated the compacted window by the entire cache hit.
    expect(
      compressionTokens({
        input_tokens: 12_400,
        cached_input_tokens: 7_440,
        cache_creation_input_tokens: 1_240,
        output_tokens: 260,
      }),
    ).toEqual({ input: 12_400, output: 260 });
  });

  it('treats missing token fields as zero', () => {
    expect(compressionTokens({})).toEqual({ input: 0, output: 0 });
  });
});

describe('stepSummaryText — compression', () => {
  const result: LlmCallResult = {
    input_tokens: 12_400,
    cached_input_tokens: 7_440,
    cache_creation_input_tokens: 1_240,
    output_tokens: 260,
  };

  it('leads with why it ran', () => {
    expect(
      stepSummaryText(step({ kind: 'compression', trigger: 'threshold' }), [llmSpan(result)]),
    ).toBe('threshold · 12,400 → 260 tokens');
    expect(
      stepSummaryText(step({ kind: 'compression', trigger: 'forced' }), [llmSpan(result)]),
    ).toBe('forced · 12,400 → 260 tokens');
  });

  it('still names a compaction whose summarizer call left no result', () => {
    // A failed summarizer call has no token figures to report, but the row
    // still has to say a compaction was attempted here.
    expect(stepSummaryText(step({ kind: 'compression', trigger: 'threshold' }), [])).toBe(
      'threshold',
    );
  });

  it('omits the trigger on a legacy row that never recorded one', () => {
    expect(stepSummaryText(step({ kind: 'compression' }), [llmSpan(result)])).toBe(
      '12,400 → 260 tokens',
    );
  });

  it('falls back only when a legacy row says nothing at all', () => {
    expect(stepSummaryText(step({ kind: 'compression' }), [])).toBe('compression');
  });
});

describe('stepSummaryText — title_generation', () => {
  it('reads the title off the text-only retry when the call with images failed', () => {
    const failed = llmSpan({ output_content: '' });
    const retried = { ...llmSpan({ output_content: 'Login error dialog' }), id: 'span-2' };
    expect(stepSummaryText(step({ kind: 'title_generation' }), [failed, retried])).toBe(
      'Login error dialog',
    );
  });

  it('falls back when no call produced a title', () => {
    expect(
      stepSummaryText(step({ kind: 'title_generation' }), [llmSpan({ output_content: '' })]),
    ).toBe('conversation title');
  });
});

describe('turnInputText / turnOutputText — meta steps riding the turn', () => {
  const TITLE_PROMPT =
    'You are titling a brand-new conversation from the user\'s first message.\n\nUser\'s first message:\n<user_message>\nwhat broke the build?\n</user_message>';

  function userMsg(text: string): ChatMessage {
    return { role: 'user', content: [{ Text: text }], source: 'user' };
  }

  function injectedMsg(text: string): ChatMessage {
    return { role: 'user', content: [{ Text: text }], source: 'agent' };
  }

  function assistantMsg(text: string): ChatMessage {
    return { role: 'assistant', content: [{ Text: text }], source: 'agent' };
  }

  function inlineLlmSpan(id: string, messages: ChatMessage[], output: string): Span {
    return {
      id,
      step_id: `step-${id}`,
      kind: {
        kind: 'llm_call',
        begin: { model_id: 'm', provider: 'p', input_messages: messages },
        result: { output_content: output },
      },
      parallel_group: null,
      started_at: T0,
      ended_at: T1,
      outcome: { outcome: 'ok' },
    };
  }

  function replayStep(id: string, kind: StepKind, spans: Span[]): ReplayStep {
    return {
      step: { id, turn_id: 'turn-1', kind, started_at: T0, ended_at: T1, outcome: { outcome: 'ok' } },
      spans,
    };
  }

  function trace(steps: ReplayStep[], kind: TurnInputKind = 'user_chat'): TurnTrace {
    return { turn_id: 'turn-1', session_id: 'sess-1', turn_status_kind: 'completed', turn_input_kind: kind, steps };
  }

  it('uses the literal accepted input when an internal turn follows an owner receipt', () => {
    const input: ChatMessage = { ...userMsg('/work-guide later'), source: 'super_agent_input' };
    const t = trace([
      replayStep('s1', { kind: 'llm_iteration' }, [
        inlineLlmSpan('a', [userMsg('earlier'), input], 'Understood.'),
      ]),
    ]);
    expect(turnInputText(t, [])).toBe('/work-guide later');
  });

  // The title pass is spawned before the turn's first iteration, so its step
  // sorts first — reading "the turn's first LLM span" showed the prompt template
  // in the turn list and the turn-summary panel instead of the actual question.
  it('skips a leading title_generation step and reads the real question', () => {
    const t = trace([
      replayStep('s0', { kind: 'title_generation' }, [
        inlineLlmSpan('a', [userMsg(TITLE_PROMPT)], 'Build failure triage'),
      ]),
      replayStep('s1', { kind: 'llm_iteration' }, [
        inlineLlmSpan('b', [userMsg('what broke the build?')], 'The lint job failed.'),
      ]),
    ]);
    expect(turnInputText(t, [])).toBe('what broke the build?');
    expect(turnOutputText(t)).toBe('The lint job failed.');
  });

  // The observer and a compaction land AFTER the reply, so the trailing-span
  // read surfaced a progress notice / summary as the turn's answer.
  it('skips trailing progress_observer and compression steps for the output', () => {
    const t = trace([
      replayStep('s0', { kind: 'llm_iteration' }, [
        inlineLlmSpan('a', [userMsg('what broke the build?')], 'The lint job failed.'),
      ]),
      replayStep('s1', { kind: 'progress_observer' }, [
        inlineLlmSpan('b', [userMsg('summarize progress')], 'Still checking CI…'),
      ]),
      replayStep('s2', { kind: 'compression', trigger: 'threshold' }, [
        inlineLlmSpan('c', [userMsg('summarize the transcript')], 'Earlier: CI triage.'),
      ]),
    ]);
    expect(turnInputText(t, [])).toBe('what broke the build?');
    expect(turnOutputText(t)).toBe('The lint job failed.');
  });

  // A standalone `/compact` has no agent-loop step at all — its compaction is
  // the only thing the turn did, so it still gets shown rather than blanked.
  it('falls back to the turn own work when there is no llm_iteration', () => {
    const t = trace([
      replayStep('s0', { kind: 'compression', trigger: 'forced' }, [
        inlineLlmSpan('a', [userMsg('summarize the transcript')], 'Earlier: CI triage.'),
      ]),
    ]);
    expect(turnInputText(t, [])).toBe('summarize the transcript');
    expect(turnOutputText(t)).toBe('Earlier: CI triage.');
  });

  // An autonomous turn's only new row is agent-injected, so demanding
  // `source === 'user'` walked past it into an earlier question the user had
  // already been answered — and the turn that consumed three finished
  // background reports sat in the outline titled with somebody else's prompt.
  it('reads an autonomous turn own injected prompt, not the last human question', () => {
    const steps = [
      replayStep('s0', { kind: 'llm_iteration' }, [
        inlineLlmSpan(
          'a',
          [
            userMsg('how did claude run those cases?'),
            assistantMsg('Looking into it.'),
            injectedMsg('[3 background tasks finished since your last turn.]'),
          ],
          'Here is what the three reports found.',
        ),
      ]),
    ];
    expect(turnInputText(trace(steps, 'subagent_notification'), [])).toBe(
      '[3 background tasks finished since your last turn.]',
    );
  });

  // `expand_slash_command` persists the rendered skill body as an agent row
  // right AFTER the user's `/card …` line and before the first LLM call, so a
  // backwards walk that took any agent row would title the turn with the
  // template and show the request nowhere. Measured on the live store, 16 of
  // 1132 chat turns sit in exactly this shape today.
  it('keeps a slash command own line, not the skill body expanded after it', () => {
    const t = trace([
      replayStep('s0', { kind: 'llm_iteration' }, [
        inlineLlmSpan(
          'a',
          [
            userMsg('/card track the codex quota'),
            injectedMsg('# Authoring a deck card\n\nThe user invoked `/card` — the text after the command is their request.'),
          ],
          'Building it.',
        ),
      ]),
    ]);
    expect(turnInputText(t, [])).toBe('/card track the codex quota');
  });

  // Cron, subagent and issue-run turns carry their real prompt under their own
  // source, none of which is admitted — so the honest answer stays "nothing
  // recorded" rather than whichever agent-injected reminder sits last.
  it('reports nothing for a kind whose prompt is not an admitted source', () => {
    const t = trace(
      [
        replayStep('s0', { kind: 'llm_iteration' }, [
          inlineLlmSpan('a', [injectedMsg('<system-reminder>skills available: …')], 'done'),
        ]),
      ],
      'cron',
    );
    expect(turnInputText(t, [])).toBeNull();
  });

  // `'agent'` is the catch-all source and assistant rows carry it too, so the
  // role check is load-bearing: without it a turn reports the model's own
  // reply as the question it was asked.
  it('never reports an assistant row as the turn input', () => {
    const t = trace([
      replayStep('s0', { kind: 'llm_iteration' }, [
        inlineLlmSpan('a', [userMsg('what broke the build?'), assistantMsg('The lint job failed.')], 'ok'),
      ]),
    ]);
    expect(turnInputText(t, [])).toBe('what broke the build?');
  });

  // A turn that died before recording an iteration leaves the title step alone
  // in the turn. The fallback must NOT reach for it — that is the template again.
  it('reports nothing rather than falling back to a lone side pass', () => {
    const t = trace([
      replayStep('s0', { kind: 'title_generation' }, [
        inlineLlmSpan('a', [userMsg(TITLE_PROMPT)], 'Build failure triage'),
      ]),
    ]);
    expect(turnInputText(t, [])).toBeNull();
    expect(turnOutputText(t)).toBeNull();
  });
});

describe('sumLlmTokens', () => {
  const a = llmSpan({
    input_tokens: 1_000,
    output_tokens: 50,
    cached_input_tokens: 600,
    cache_creation_input_tokens: 100,
  });
  const b = { ...llmSpan({ input_tokens: 200, output_tokens: 10 }), id: 'span-2' };

  it('adds each bucket across the spans', () => {
    expect(sumLlmTokens([a, b])).toEqual({
      input: 1_200,
      output: 60,
      cached: 600,
      cacheCreate: 100,
    });
  });

  it('treats a missing cache field as zero rather than dropping the span', () => {
    // Spans written before the cache fields existed still carry usage; a
    // step containing one must not report a hole in its totals.
    expect(sumLlmTokens([b])).toEqual({ input: 200, output: 10, cached: 0, cacheCreate: 0 });
  });

  it('ignores an in-flight call, which has no usage yet', () => {
    const pending: Span = {
      ...a,
      id: 'span-3',
      ended_at: null,
      outcome: { outcome: 'pending' },
      kind: { kind: 'llm_call', begin: llmBegin(), result: null },
    };
    expect(sumLlmTokens([pending])).toEqual({ input: 0, output: 0, cached: 0, cacheCreate: 0 });
  });

  it('is what traceTokens rolls a whole turn up with', () => {
    // The two used to be separate loops; a divergence would make a turn's
    // header disagree with the sum of its own step badges.
    const trace: TurnTrace = {
      turn_id: 't',
      session_id: 's',
      turn_status_kind: 'completed',
      turn_input_kind: 'user_chat',
      steps: [
        { step: step({ kind: 'llm_iteration' }), spans: [a] },
        { step: { ...step({ kind: 'llm_iteration' }), id: 'step-2' }, spans: [b] },
      ],
    };
    expect(traceTokens(trace)).toEqual(sumLlmTokens([a, b]));
  });
});
