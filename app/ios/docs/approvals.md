# Chat questions and tool approvals

*The native tool-approval card and the pending-prompt queue behind it: `app/ios/App/Core/ChatApprovals.swift`, `ChatStore.approvalObserveFrame`, and `app/ios/App/Screens/ApprovalCardView.swift`.*

The gateway persists a prompt before sending `approval_requested` or
`question_asked`. Questions and resumable approvals survive a gateway restart
and have no deadline. A non-resumable approval during execution needs its
live tool and expires after 30 minutes. See [restart recovery](../../../docs/modules/human-ask.md#restart-survival).

## Questions in the conversation

When the agent calls `AskUser`, the chat store folds `question_asked` and
`subscribe_state.pending_questions` into its pending queue. The first prompt
appears after the latest message in the transcript. The chat store owns each
tab’s selections and written answer across renderer reloads and reconnects.
Tapping a single-choice option shows the selection for 220 ms before advancing
one tab when another follows. Another interaction cancels the pending advance.
Once the user taps a different tab, single-choice selections stay on the
current tab for the rest of that question set, including after reconnecting.
Multi-select and written answers advance one tab with **Next question**.
The last tab always shows **Submit answers**. It becomes available when every
question has an answer and the gateway is connected.
The options wrap at the reading column and scroll with the conversation.
**Write your own answer** opens a native editor in the composer’s space.
**Done** returns to the message composer with both drafts preserved.
Submit and confirmed cancellation use `chatAnswerQuestion`. A matching close
or tool completion retires the prompt. The transcript receives the pending
call ID to hide the duplicate tool step. Completed steps expand in place to
show the original questions, options, selections, and written answers.

Messages typed while answering join the session's [interjection queue](sync-and-outbox.md#interjection-queue).
The user can edit or cancel them while a question is pending. Sending resumes after a normal reply.
A typed `/stop` still goes to the live turn.

## Why the approval card is native

The card is **NATIVE**, mounted inside the composer dock above the pill (so it
rides the keyboard and inflates the web bottom inset), and the pending set is
derived **natively in `pushFrame`** — NOT mirrored from the webview:

- Frames buffered offscreen can overflow and be dropped.
- The sync loop restores rows but not pending prompts.

Keeping the pending set in the chat store lets the reader answer as soon as
they reopen the conversation.

## The detail never truncates — it scrolls, in a box sized to the window

What the call wants to do (the resource lines and the params preview) is **never
truncated**: a shell line's tail is where the teeth are. A body taller than its box
becomes a scroller with a bottom fade instead. The box's height is an INPUT,
`ApprovalCardView(maxDetailHeight:)`, computed by `ApprovalCardView.detailCap(available:)`
from the free height the HOST measures — `ChatScreen`, and `ProjectIssueScreen` for the
card dock that shares the view — outside the dock's inset, so it is the screen less the
keyboard and never depends on the dock's own rows:
`min(140, max(56, available × 0.3))`. A phone in portrait keeps the 140pt it always had;
a short window (a foldable's outer display in landscape, the inner display or any phone
in landscape with the keyboard up) gets a shorter box so the card cannot push the pill
off the bottom. Unmeasured reads as 140. `ApprovalDetailCapTests` pins the curve.

## Four inputs, one per way a prompt appears or goes away

- **`approval_requested`** — deduped, because the gate's waker re-fires on the
  newest queue entry.
- **`ask_resolved`** — sent on every close, decided or not; broadcast to EVERY
  session's sink, so it is matched by prompt id, never by session.
- **`subscribe_state.pending_approvals`** — the authoritative set, REPLACES the
  queue.
- **`tool_completed`** — the backstop for a close this device missed while its
  leg was down.

Answering dismisses optimistically and echoes `Frame::ResolveApproval` over the
FFI `chat_resolve_approval` (leg-generic; both legs share the outbound pump); a
leg that can't carry it raises a notice, because the decision is then lost and
the gate will deny on its own.

## Two ids, don't confuse them

- **`ask_id`** is minted per prompt (one call can prompt more than once via the
  mid-call `ApprovalHandle`) and is what a resolve answers with.
- **`tool_call_id`** is the BLOCKED TOOL CALL — the id `tool_started` /
  `tool_completed` carry — and is what the work block badges.

## Exactly two answers

**The card offers exactly two answers — approve and deny.** The gate also
accepts an `approve_always` (a standing, session-wide grant covering every
resource the call touches) and the web chat / TUI both offer it, but the phone
deliberately does not: a mis-tap is likeliest here, and a standing grant is the
one decision the user can't walk back by paying more attention next time. The
FFI enum (`api::ApprovalDecision`) omits the variant outright, so the app cannot
send it even by accident — but a verdict given on ANOTHER client still arrives
and renders (see the label under [What the transcript shows](#what-the-transcript-shows)).
Don't "restore" the third button without re-deciding this.

## What the transcript shows

The transcript shows the process, never the prompt: the blocked step reads
"waiting for approval" (glyph BREATHES rather than pulses — nothing is
executing), and after the decision it carries a permanent
approved / always-approved / denied label.

That label is **durable**: `ToolResultMeta::approval` persists it on the tool
result, so a reload re-labels the same step (`ChatWorkStep.approval` on REST
rows, `WireWorkStep.approval` in the `subscribe_state` snapshot). A `deny` also
still reads red via the existing `denied` tool status.

## Board approvals are a different plane

A project card's run can park on the same gate, and answering it is **not**
this code. The two differ in every layer:

| | Chat | Board |
|---|---|---|
| transport | live frames on the device channel | REST (`POST …/issues/{n}/approval`) |
| where the pending set comes from | `ChatStore.approvalObserveFrame` on the frame stream | replaying the card's `events` by `ask_id` |
| answers offered | approve / **approve-always** / deny | approve / deny only |
| where it is shown | the composer dock's `ApprovalCardView` | the board's Waiting strip, and the card's own dock |

**Approve-always is deliberately absent from the board.** It widens a policy,
and neither the Waiting strip's compact row nor a card's dock has room to show
*what* was widened — the same rule this file already states for why the chat
card offers three and not four.

The types are separate on purpose: `PendingApproval` is the chat's (it carries
a `toolCallId`, a params preview and the resource lines the frame supplies),
`IssueApprovalPrompt` is the board's (an `ask_id`, a tool, a summary and who
asked — everything a timeline entry has). They are genuinely different planes,
not two spellings of one, and `ApprovalCardView` is shared by taking the chat's
shape as its input.

The server's pending set is the truth on both sides. On the board that matters
more, because the pending set is *replayed from history*. Prompts no longer
time out and survive a gateway restart (the gateway re-queues them from its
ask ledger), but a prompt can still close without a decision — a `/stop`, a
settled run, the user moving on — so an entry can name a prompt nothing is
waiting for, which is why answering one tolerates a 404 and reads it as
"already closed". The board reads the gateway's REST compatibility field `approval_pending`.
In the chat list the gateway broadcasts `awaiting_human` whenever the session's
queue gains its first prompt or loses its last one.

## Related

- The chat-list row's parked-gate glyph is the
  [Chat-list approval mark](chat-list.md).
- The board's side is [projects.md](projects.md) §3.1 (the Waiting strip) and
  §3.3 (the card's dock).
- The `-baybo-demo-approval` harness flag is documented in [testing.md](testing.md).
