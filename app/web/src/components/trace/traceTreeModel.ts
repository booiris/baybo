/**
 * Pure logic behind the trace tree: which nodes carry a failure, which are
 * expanded by default (the failure path + the current selection), which turns'
 * step trees must be fetched, and span/step lookups. No React, no rendering —
 * so it stays unit-testable and the `TraceTree` component reads as layout.
 */
import type {
  ExternalAgentKind,
  LifecycleState,
  ReplayStep,
  SessionMessageRow,
  Span,
  TurnInputKind,
  TraceTurnSummary,
  TurnStatusKind,
  TurnTrace,
} from '../../types/trace';
import { isChatTurn } from '../../types/trace';

/**
 * A node "needs attention" when its outcome is anything other than `ok` —
 * `failed` / `cancelled` (terminal problems) or `pending` (still in flight).
 * These are the nodes the tree auto-expands and badges.
 */
export function attention(state: LifecycleState): boolean {
  return state.outcome !== 'ok';
}

/** How one turn row is labelled: `short` for the sidebar chip, `long` for the tree header. */
export interface TurnLabel {
  short: string;
  long: string;
  /**
   * What kind of turn this is, for rows that are not the ordinary chat kind —
   * `null` when they are. The outline previews a turn by the text that started
   * it, which for an autonomous turn is agent-injected framing that reads the
   * same on every one of them; the kind is what tells two of them apart at a
   * glance.
   */
  kind: string | null;
}

/**
 * Turn kinds that need a more precise title than `Turn`.
 *
 * Deliberately not keyed off `isChatTurn`: that answers whether the user saw
 * the turn in the conversation, and a background notification did — its reply
 * is an ordinary bubble. What it does not have is a question of its own on
 * screen, so the outline previews it with agent-injected framing that reads
 * identically on every one of them. Naming the kind is what tells two apart.
 */
const TURN_KIND_LABEL: Partial<Record<TurnInputKind, string>> = {
  compact: 'Compaction',
  super_agent_delivery: 'SuperAgentSession delivery',
  super_agent_run: 'Worker run',
  cron_notification: 'Cron delivery',
  subagent_notification: 'Background results',
  resume: 'Resumed after answer',
  ask_settlement: 'Settled pending asks',
};

/**
 * Label every turn row, in the overview's own oldest-first order.
 *
 * Every recorded turn gets its storage-order position. Step and span markers
 * carry this number as their first path segment, so skipping maintenance turns
 * here would make `2.1` appear under a row labelled `Turn #1`.
 *
 * Returned as a whole array rather than a per-index lookup so the numbering is
 * one pass, not one per rendered row.
 */
export function turnLabels(turns: TraceTurnSummary[]): TurnLabel[] {
  return turns.map((turn, index) => {
    const number = index + 1;
    const kind = TURN_KIND_LABEL[turn.turn_input_kind] ?? null;
    // An unlabelled kind still says what it is when it is not a chat turn;
    // labelling every one of those by hand is what the fallback avoids.
    const title = kind ?? (isChatTurn(turn.turn_input_kind) ? 'Turn' : turn.turn_input_kind);
    return { short: `#${number}`, long: `${title} #${number}`, kind };
  });
}

export function turnFailed(status: TurnStatusKind): boolean {
  return status === 'failed' || status === 'stuck';
}

export function isTurnLive(status: TurnStatusKind): boolean {
  return status === 'pending' || status === 'in_progress' || status === 'stuck';
}

export function traceHasPendingSpan(trace: TurnTrace | undefined): boolean {
  if (!trace) return false;
  for (const rs of trace.steps) {
    if (rs.step.outcome.outcome === 'pending') return true;
    for (const s of rs.spans) {
      if (s.outcome.outcome === 'pending') return true;
    }
  }
  return false;
}

/**
 * Count the failing leaves in a loaded trace — spans whose outcome is
 * `failed`/`cancelled`, plus any span-less step that itself failed. Drives the
 * precise roll-up count on a turn/step row once its tree is loaded.
 */
export function failureCount(trace: TurnTrace, visit?: (target: JumpTarget) => void): number {
  let n = 0;
  for (const rs of trace.steps) {
    let stepSpanFailures = 0;
    for (const s of rs.spans) {
      if (s.outcome.outcome === 'failed' || s.outcome.outcome === 'cancelled') {
        n += 1;
        stepSpanFailures += 1;
        visit?.({ turnId: trace.turn_id, stepId: rs.step.id, spanId: s.id });
      }
    }
    if (
      stepSpanFailures === 0 &&
      (rs.step.outcome.outcome === 'failed' || rs.step.outcome.outcome === 'cancelled')
    ) {
      n += 1;
      visit?.({ turnId: trace.turn_id, stepId: rs.step.id, spanId: null });
    }
  }
  return n;
}

export interface TurnRollup {
  /** Whether this turn's subtree contains (or is presumed to contain) a failure. */
  hasFailure: boolean;
  /** Precise failing-leaf count once the trace is loaded; `null` when unknown. */
  count: number | null;
}

/**
 * Roll-up badge state for a turn row. With the trace loaded we count failing
 * leaves exactly, but still honor `turn_status_kind` — a `stuck`/`failed` turn
 * whose recorded spans are all `ok` (the failure is the missing next step, or
 * recorded at the turn level) must keep its badge and survive the "failures
 * only" filter. Without a trace we fall back to status alone — a cheap
 * approximation (see PR1 deferred notes in docs/todo/trace-tree-redesign.md).
 */
export function turnRollup(summary: TraceTurnSummary, trace: TurnTrace | undefined): TurnRollup {
  const statusFail = turnFailed(summary.turn_status_kind);
  if (trace) {
    const count = failureCount(trace);
    return { hasFailure: count > 0 || statusFail, count: count > 0 ? count : null };
  }
  return { hasFailure: statusFail, count: null };
}

/** Resolve a node's expanded state: an explicit user toggle wins over the
 *  default. Turns and steps are expanded by default (nothing is hidden — the
 *  bench-web "show the whole flow" model), so the default is `true`; a chevron
 *  click records `false` to collapse a specific node. */
export function resolveExpanded(id: string, userToggles: Map<string, boolean>, def: boolean): boolean {
  const override = userToggles.get(id);
  return override === undefined ? def : override;
}

/** A full-session search omits the viewport constraint. Selection always wins. */
export function neededTurnIds(
  turns: TraceTurnSummary[],
  userToggles: Map<string, boolean>,
  selectedTurnId: string | null,
  visible?: ReadonlySet<string>,
): string[] {
  const out: string[] = [];
  for (const j of turns) {
    if (j.turn_id === selectedTurnId || ((!visible || visible.has(j.turn_id)) && resolveExpanded(j.turn_id, userToggles, true))) {
      out.push(j.turn_id);
    }
  }
  return out;
}

/** Locate a span (and its step) inside a loaded turn trace. */
export function findSpan(trace: TurnTrace | undefined, spanId: string): { span: Span; stepId: string } | null {
  if (!trace) return null;
  for (const rs of trace.steps) {
    const span = rs.spans.find((s) => s.id === spanId);
    if (span) return { span, stepId: rs.step.id };
  }
  return null;
}

export function findStep(trace: TurnTrace | undefined, stepId: string): ReplayStep | null {
  if (!trace) return null;
  return trace.steps.find((rs) => rs.step.id === stepId) ?? null;
}

/**
 * Whether a filter string is a bare trace id rather than search text.
 *
 * Step and span ids are ULIDs: 26 characters of Crockford base32, which
 * excludes I / L / O / U. Ordinary search words are shorter, lowercase, or
 * contain excluded letters, so the shape is a reliable discriminator — and
 * being wrong is harmless either way, since a "jump" that resolves to
 * nothing simply stays a text filter.
 */
const ULID_RE = /^[0-9ABCDEFGHJKMNPQRSTVWXYZ]{26}$/;

export function looksLikeTraceId(text: string): boolean {
  return ULID_RE.test(text.trim().toUpperCase());
}

/** The node a pasted id names, across every loaded turn. */
export interface JumpTarget {
  turnId: string;
  stepId: string | null;
  spanId: string | null;
}

/**
 * Resolve a pasted step/span id to the turn that holds it.
 *
 * Searches every loaded turn rather than the selected one: an id is pasted
 * precisely when the reader does not know where it lives. A text filter
 * forces every turn's tree to load, which is what makes this reach the whole
 * session rather than the turns that happened to be expanded.
 */
export function resolveJumpTarget(
  traces: Map<string, TurnTrace>,
  rawId: string,
): JumpTarget | null {
  const id = rawId.trim().toUpperCase();
  if (!looksLikeTraceId(id)) return null;
  for (const [turnId, trace] of traces) {
    const span = findSpan(trace, id);
    if (span) return { turnId, stepId: span.stepId, spanId: id };
    if (findStep(trace, id)) return { turnId, stepId: id, spanId: null };
  }
  return null;
}

/**
 * Resolve the hierarchical position marker printed by the tree: `#3` is the
 * third turn, `3.2` its second step, and `3.2.4` that step's fourth span.
 * A leading `#` is also accepted on step/span paths for paste compatibility.
 * A bare integer remains ordinary search text; only the turn form carries `#`.
 */
export function resolveOrdinalTarget(
  turns: TraceTurnSummary[],
  traces: Map<string, TurnTrace>,
  text: string,
): JumpTarget | null {
  const raw = text.trim();
  const explicitTurn = raw.startsWith('#');
  const parts = (explicitTurn ? raw.slice(1) : raw).split('.');
  if ((!explicitTurn && parts.length === 1) || parts.length > 3) return null;
  // Positive integers only. Zero would otherwise index -1, and `.at(-1)` is
  // the last element — a marker nothing prints, silently selecting the wrong
  // row.
  if (parts.some((p) => !/^[1-9]\d*$/.test(p))) return null;

  const turn = turns.at(Number(parts[0]) - 1);
  if (turn == null) return null;
  if (parts.length === 1) return { turnId: turn.turn_id, stepId: null, spanId: null };

  const trace = traces.get(turn.turn_id);
  const step = trace?.steps.at(Number(parts[1]) - 1);
  if (step == null) return null;
  if (parts.length === 2) return { turnId: turn.turn_id, stepId: step.step.id, spanId: null };
  const span = step.spans.at(Number(parts[2]) - 1);
  return span == null
    ? null
    : { turnId: turn.turn_id, stepId: step.step.id, spanId: span.id };
}

/**
 * Where a node sits in the order the trace store returns.
 *
 * `steps` come back ordered by `started_at` within their turn and `spans`
 * likewise within their step (`ORDER BY started_at` in both queries), so a
 * node's position in the array it arrived in IS its recorded order. Numbers
 * are 1-based for display: turn `#2`, step `2.3`, span `2.3.2`.
 */
export interface StepOrder {
  turn: number;
  step: number;
  stepTotal: number;
}

export interface SpanOrder extends StepOrder {
  span: number;
  spanTotal: number;
}

export function stepOrder(trace: TurnTrace | undefined, stepId: string, turn: number): StepOrder | null {
  if (!trace) return null;
  const i = trace.steps.findIndex((rs) => rs.step.id === stepId);
  return i < 0 ? null : { turn, step: i + 1, stepTotal: trace.steps.length };
}

export function spanOrder(trace: TurnTrace | undefined, spanId: string, turn: number): SpanOrder | null {
  if (!trace) return null;
  for (let i = 0; i < trace.steps.length; i++) {
    const j = trace.steps[i].spans.findIndex((s) => s.id === spanId);
    if (j >= 0) {
      return {
        turn,
        step: i + 1,
        stepTotal: trace.steps.length,
        span: j + 1,
        spanTotal: trace.steps[i].spans.length,
      };
    }
  }
  return null;
}

/**
 * Whether a turn's trace is an external agent (claude/codex) whose
 * internal loop is opaque — it records no step/span tree ever, so its
 * transcript is the trace.
 *
 * `externalAgent` is the session-level wire marker (`TraceOverview.external_agent`).
 * When present it is authoritative and the turn qualifies **while it is still
 * running** — that is the whole point: a live external run would otherwise
 * show nothing at all until it terminated, because its steps are never coming.
 *
 * Without the marker (sessions written before the backend tag reached the
 * wire) we keep the old heuristic, `!isTurnLive` gate included: a pending /
 * in_progress *internal* turn can momentarily have zero recorded steps and must
 * NOT be mislabeled an external agent — it self-corrects as steps land.
 */
export function isExternalAgentTurn(
  trace: TurnTrace | undefined,
  status: TurnStatusKind,
  externalAgent?: ExternalAgentKind | null,
): boolean {
  // With the marker there is nothing to wait for — an external session's step
  // tree is never coming, and its turns are not even fetched, so an unfetched
  // trace must qualify too. Only an actual tree with steps in it disqualifies.
  if (externalAgent != null) return !trace || trace.steps.length === 0;
  return !!trace && trace.steps.length === 0 && !isTurnLive(status);
}

/**
 * Partition a session transcript across its turns.
 *
 * `session_messages` rows carry no `turn_id` — only an ordinal and a
 * timestamp — so a row belongs to the last turn that had started when it was
 * written. Rows predating the first turn (an external run persists its task
 * prompt around the same instant the turn opens, and the two orderings are not
 * guaranteed) fold into that first turn rather than vanishing, and the newest
 * turn's window stays open-ended so a live run's rows land as they arrive.
 *
 * Superseded rows are dropped: a compaction rewrote them, and replaying the
 * pre-compaction text as though it were still the transcript would show the
 * reader history the agent no longer has.
 *
 * Returns a map keyed by `turn_id`; turns with no rows are absent.
 */
export function partitionTranscript(
  messages: SessionMessageRow[],
  turns: TraceTurnSummary[],
): Map<string, SessionMessageRow[]> {
  const out = new Map<string, SessionMessageRow[]>();
  if (turns.length === 0) return out;
  // Ascending by start; the overview already sorts turns oldest-first, but a
  // local sort keeps this correct if a caller passes an unordered slice.
  const bounds = turns
    .map((t) => ({ id: t.turn_id, at: Date.parse(t.started_at ?? t.created_at) }))
    .sort((a, b) => a.at - b.at);

  for (const row of messages) {
    if (row.superseded_by != null) continue;
    const at = Date.parse(row.created_at);
    let idx = 0;
    for (let i = 0; i < bounds.length; i++) {
      if (Number.isNaN(at) || bounds[i].at <= at) idx = i;
      else break;
    }
    const key = bounds[idx].id;
    const bucket = out.get(key);
    if (bucket) bucket.push(row);
    else out.set(key, [row]);
  }
  return out;
}
