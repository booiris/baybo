# The transcript webview

_The single reused transcript `WKWebView` and everything that feeds it: `BayboClient`/`ChatStore` lifecycle, the native ⇄ web bridge, keyboard insets, markdown/LaTeX rendering, and the message index. Governs `app/ios/App/Core/TranscriptHost.swift`, `app/ios/App/Web/TranscriptBridge.swift`, `app/ios/App/Web/TranscriptWebView.swift`, `app/ios/App/Core/ChatStore.swift`, `app/ios/App/Core/MessageOutline.swift`, `app/ios/App/Screens/MessageIndexSheet.swift`, and `app/ios/web/src/` (`bridge.ts`, `Transcript.tsx`, `resizeAnchor.ts`, `mathDelimiters.ts`, `wireSentinel.ts`, `restSentinel.ts`)._

## BayboClient and store lifecycle

**BayboClient** (ffi) is a long-lived singleton (`Baybo.client`); the chat pump and
parked pairing sessions live inside it between calls. Frames cross the FFI as JSON on a
`FrameSink` callback; `onDisconnected` fires ONLY on unsolicited pump death (deliberate
disconnect aborts first) — the reconnect state machine in `ChatStore` depends on that
contract.

### The LRU store cache

`AppStore` owns a cached `ChatStore` per opened session, LRU-bounded to
`maxResidentStores` (12): after each activation, the least-recently-used stores beyond
the cap that are idle (not in `chatPath` — the pushed session, or the one docked
beside the list in the split view) are evicted via
`ChatStore.evict()`, which cancels the store's timers so it can deallocate and calls
`chat_unsubscribe` to drop just that session's sink. Routine eviction also
keeps stores waiting for a live reply to advance a queue or send a deferred batch.

A memory warning (`AppDelegate.applicationDidReceiveMemoryWarning` →
`evictAllIdleStores`) evicts every idle store regardless of the cap.

Re-opening an evicted session mints a fresh store that re-subscribes and re-syncs from
the gateway (the webview's mount-edge sync — see [sync-and-outbox.md](sync-and-outbox.md)).

### One global chat leg

The FFI transport owns one global chat leg per binding (relay content or direct channel
WS); opening a session sends a `Subscribe` on that leg and registers/replaces that
session's sink. Switching sessions does not redial or disconnect the old subscription.

Relay bindings also call `relay_preconnect()` on launch/foreground to warm the content
leg before a chat is opened; it dials + handshakes but sends no `Subscribe`.

`chat_unsubscribe` drops one session's sink without touching the leg; logout, rebind, or
explicit app teardown calls `chat_disconnect`, which drops the global leg and all
registered sinks.

### The offscreen frame buffer

Backing out to the list only detaches the `TranscriptBridge`; frames that arrive while no
webview is attached buffer in the store (capped at `maxBufferedFrames`; **on overflow the
buffer is dropped and the transcript refetched from the durable floor on re-attach rather
than flushed with a hole**) and flush in order on the next attach.

## One persistent webview

There is ONE transcript `WKWebView` + `TranscriptBridge`, reused across EVERY
conversation — held by a single `TranscriptHost`
(`app/ios/App/Core/TranscriptHost.swift`) on `AppStore` (`transcriptHost`), booted once
(prewarm / first open) and torn down only on logout/rebind. The bundle is parsed and the
web-content process spun up exactly once for the app's bound lifetime; opening a chat
never re-boots the runtime.

Each screen gives the shared webview a native container. SwiftUI measures the
container during navigation. The document keeps its previous size until the new
container lays out, so its rows retain their wrapping and scroll range during
the handoff.

### `retarget(to:)`

`ChatScreen.onAppear` calls `TranscriptBridge.retarget(to:)`:

- a return to the **SAME** conversation the webview still holds just re-attaches +
  flushes buffered frames (React tree intact → instant, no remount, no fade);
- a **DIFFERENT** session flushes the old mirror, then `deliverInit` re-renders the
  transcript (`main.tsx` keys `<Transcript>` on `sessionId` → React unmounts the old tree
  and mounts the new from its own `restoredState`), then flushes the new store's buffered
  frames after `init`, and replays the inset/jump/reveal the `ready` handler would have
  (no page reload fires).

The incoming chat covers the shared webview with paper until it receives
`shown` for its own session. WebKit continues rendering behind the cover.
A cross-session `init`
synchronously veils `#root` (`concealForRetarget` in `bridge.ts`) so the
outgoing conversation vanishes on the next frame instead of lingering under
the incoming commit. Once its own inset is known, the incoming tree pins the
newest edge and checks it over two consecutive animation frames before revealing.
WebKit can briefly replay the outgoing native scroll offset after the incoming
DOM has already positioned itself. Explicit jumps retain their own position.
A timeout can lift the retarget veil after a failed mount, but cannot
bypass an unknown inset. And the mount is
BOUNDED: only the mirror's newest `FIRST_PAINT_ROWS` mount at open, and the
older half is a paging RESERVOIR (`popDeferredHeadPage`), fed to `loadOlder`
one page at a time before the network is ever asked. It must never be
drained wholesale: rendered markdown costs WebKit roughly three orders of
magnitude more resident memory than its source bytes (a 560KB mirror
measured ~320MB on desktop WebKit, past the ~2.2GB per-process jetsam limit
at device scale), so mounting a whole heavy mirror killed WebContent on
every entry — a white flash per entry, a terminally blank page once the
crash-reload budget gave up. While rows are withheld, `persistLatest` writes
head + rendered rows together, so a back-out never truncates the mirror.

### Cross-session isolation

Isolation is enforced on the WEB side because the webview is shared:

- **(a)** `bridge.ts`'s `init` clears the per-session `buffer` / `blobPending` /
  `pendingPersist` so nothing leaks into the new tree;
- **(b)** `persist` messages carry their originating `sessionId` (native writes under
  THAT id, never the current store) so a late debounced flush can't corrupt the session
  now on screen;
- **(c)** `key={sessionId}` fully resets the React tree (`Transcript.tsx` has no module
  state; blob object URLs are revoked on unmount).

### Per-session resync (the escape hatch)

A device once rendered a session with a whole span of conversation missing that a
freshly installed simulator rendered correctly off the same server data — live
state accumulated across a compaction. `ChatStore.resync(transcript:)` is the
hatch (not the fix): it puts one conversation back into the state a COLD OPEN
would produce, by re-running the cold path rather than by adding a second
synchronisation routine.

**It is reached by long-pressing a conversation ROW** — the second entry in its
`.contextMenu`, under Rename (`AppStore.requestResync`). The header capsule's
`ModelMenuPanel` carried it first and no longer does: a row needs no conversation
opened first, does not depend on `ModelCatalog` having loaded, and already owns
the other session-level operations (archive / delete / pin).

**It commits straight off the menu row, with no confirm.** It used to raise the
one `ConfirmDialog` that did not wear red, on the grounds that the thread blanks
under a reader who may be mid-way through it. That was a poor trade: the gateway
is authoritative, the row and the outbox are untouched, and the rebuild it kicks
off is the same one a cold open runs — so the honest cost of an accidental tap is
one refetch, which is not worth a stop-and-decide. A haptic marks the commit.

**Every screen that lists a conversation carries it**, via the one
`sessionContextMenu` modifier (`ChatListScreen.swift`): the chat list, a cron
job's fires (`CronGroupScreen`), and the archived screen. It shipped on the chat
list alone, which left a cron fire — a long, unattended, tool-heavy thread, the
exact shape the hatch exists for — as the one conversation with no way to reach
it. Where a row happens to be listed is not a property of the conversation, so a
new list surface gets the modifier too.

Two steps: **delete the mirror** (`SessionIndex.dropTranscriptMirror` — the row
stays), then **reload the page IF the webview is standing on that session**
(`TranscriptBridge.rebuildIfShowing` → the same `webView.load(indexURL)`
`TranscriptHost.init` runs). The reload is the point: a `reset` bridge message
could only clear the state we thought to enumerate, and state that was *not*
cleared when it should have been is the bug being escaped — so the document dies
instead, taking the rows, the cursor and every live latch (open work block,
`waitingForFinal`, the streaming buffer) with it. The rebuilt page then does its own
baseline pull (`sync` with `sinceOrdinal: null`).

The condition is what the list entry point adds, and it is not an optimisation.
From the list most sessions have no page to reload and their next open IS the
cold path. But the chat the user just backed out of still holds the mounted
document, and re-entering it takes `retarget`'s same-session early return — the
live React tree, rows and all — so *that* page has to die now or the hatch reads
as a no-op. The bridge decides, from `shownSessionId`: a stored value, **not**
`store?.sessionId`, because the LRU can evict and deallocate that store while its
transcript is still on screen, and `<Transcript key={sessionId}>` does not remount
when the same id is re-inited.

Three things the hatch must NOT break, and how:

- **The outbox.** Queued sends live in `OutboxStore`, a sibling file — untouched.
  But their optimistic BUBBLES live in the thread that was just thrown away, and
  the gateway has no row to bring a queued send back from; a `failed` one would
  also lose the red dot, its only retry affordance (the payload lives in the web
  row). `ChatStore.replayUnconfirmedSends` re-seeds them, oldest first, with
  `sendFailed` for the failed ones — see
  [sync-and-outbox.md](sync-and-outbox.md#the-re-seed-runs-on-every-mount) for why
  it runs on EVERY mount rather than only after a resync.
- **The mirror coming back from the dead.** The outgoing document's `pagehide`
  flushes its debounced `persist`, which lands *after* the delete and would write
  the discarded state straight back — `deliverInit` would then restore it and the
  hatch would silently do nothing. `TranscriptBridge` drops `persist` writes from
  `rebuildIfShowing()` until the fresh `ready`.
- **Pending approvals.** Native and frame-derived; a sync page carries rows, not
  prompts. Dropping one leaves a gate nobody can answer (asks never time out), so
  `resync` leaves the queue alone.

### The crash reload (the hatch's involuntary twin)

`webViewWebContentProcessDidTerminate` → `TranscriptBridge.contentProcessDied`
runs the SAME document reload for a WebContent process that died. WebKit
reloads nothing for us here, visible or offscreen: implementing that delegate
method opts the view out of WebKit's automatic recovery (a probe kept a killed
offscreen view's pid at 0 through re-attach and window toggles until it was
reloaded by hand). Without it, `ready` stays latched true and every `call()`
silently no-ops against a blank page. Two deliberate differences from
`rebuildIfShowing`, both load-bearing:

- **The mirror is NOT dropped and `discardPersist` stays false.** A late
  `persist` from the dead process carries the freshest pre-crash state —
  exactly what the mirror should hold and what the fresh `ready`'s init
  restores. The resync hatch inverts this because *it* deleted the mirror
  first.
- **A crash-loop budget** (`CrashReloadBudget`, shared with the deck and issue
  bridges). The kill is memory pressure and the reload rebuilds the same
  footprint, so an uncapped handler would flicker forever while hammering the
  gateway with mount-edge syncs. Three reloads per 30s window, re-armed by TIME
  ONLY — a death landing more than the window after the previous one resets the
  count. It must never re-arm on a paint: the white-flash loop that motivated
  this painted on every reload (re-arming the then-`shown`-based budget) and
  re-exploded to the 2.2GB per-process jetsam limit within ~1s, six kills in
  five seconds with the cap never firing. Past the cap the page **parks**:
  `call()` drops (nothing would flush `pending`), and the next user-driven edge
  — `retarget` (opening any conversation) or returning to the foreground —
  revives it with ONE more reload; a death within the window of that reload
  parks it again. The cap used to be permanent, which left the one shared
  webview blank for every conversation until the app was killed.

The LEG is untouched — no unsubscribe, no redial. An in-flight turn keeps running
and its frames keep arriving through the reload (they buffer in the bridge's
`pending` and flush after the fresh `init`), so the rebuilt thread shows that
turn's TAIL only: there is no fresh `SubscribeState` to reconstruct its opening
work block, and no durable row for it yet either. Its terminal `message` lands
authoritatively, and the block fills back in on the next sync after the turn
persists.

Feedback is the composer's notice line ("Rebuilding this chat from the server…"),
raised by `resync` and retracted by the rebuild's own sync answer — a blanking
transcript is ambiguous on a slow link. Reached from the list it lands on the
NEXT visit, which is when the rebuild is actually visible; a store the user has
already left refuses the write (`chatOpen`) and gets no banner, having rebuilt its
page immediately instead. It cannot strand: any later writer takes ownership of
the line (`ChatStore.notice`'s setter clears the flag), and the visit retracts it
(`leaveChat`).

### The resume recycle

`AppStore.recycleWebHostsIfStale`: a return to the foreground after at least
`webHostRecycleInterval` (5 minutes) in the background replaces the shared
transcript, deck and issue webviews with brand-new `WKWebView`s, and bumps
`webHostGeneration`, which the deck content and the project-run sheet are keyed
on so they are rebuilt with their own webview.

A conversation ON SCREEN is double-buffered instead of torn down under the
reader. The replacement is inserted BEHIND the old webview in the same
container, loads there, has the reader's place restored, and only once it has
both painted (`shown`) and settled the restore (`readingPositionSettled`) — or
`transcriptSwapTimeout` passes — does `transcriptHostGeneration` bump. The
pushed `ChatScreen` is keyed on that (`ChatScreenIdentity` — which also closes
the subagent sheet presented over it, and that sheet's child transcript with
it), so the reader sees one swap. The first device build swapped at once and
read as heavy flicker: a blank, a newest-edge paint and a jump in quick
succession. What remains is one frame where the reparented webview hides its
tiles until its next commit.

Re-keying the `ChatScreen` replaces it with a screen for the SAME session, and
SwiftUI may run the new screen's `onAppear` before the old one's
`onDisappear`. The old screen therefore leaves the session (foreground marker,
paste target) only while it still owns the store's bridge — the new host
attached the store to ITS bridge when it was built.

A reader parked up in the history is put back where they were: before the old
page is torn down, native asks it for the row at the top of the viewport and
its offset (`readingPosition`, null while following the newest edge — measured
as if a full-screen HTML preview had already put its card back
(`parkedThreadShift`), since the lock can clamp the live offset and the thread
can rewrap under the box) and hands
that to the new page (`restoreReadingPosition`), which parks the row quietly —
paging back for it if the mirror's window does not reach it, and staying at the
newest edge if it cannot be found — then posts `readingPositionSettled`.

Why: while an app is suspended, iOS reclaims its WebKit **GPU and Networking**
processes and leaves the WebContent processes alive. Nothing terminates, so
`contentProcessDied` never runs. On device the surviving view then kept
addressing the reclaimed GPU process on every attach (`BERenderingVisibilitySink
… does not exist`), and every conversation the shared transcript webview showed
stayed white — JS still ran and WebKit still un-hid the layer tree — until the
process was killed. No public API reports those helpers' deaths, so suspension
length stands in for it, and a reload of the same view is not enough: the stale
bindings belong to the view, not the document.

The rebuilt pages restore from the mirror and the stores exactly as a cold
launch would. The outgoing transcript host is torn down after a short grace so
the old `ChatScreen`'s `onDisappear` flush can still land its `persist`.

Every `ready`, first paint, retarget, death, park, revive and recycle is appended to
`Application Support/baybo/diagnostics/web-lifecycle.log` (`WebLifecycleLog`) —
on a device NSLog's dynamic arguments are `<private>` for a home-screen launch,
so this file is the only witness a field report has. It holds lifecycle facts
only, never content.

### Reparenting, prewarm, detach

`TranscriptWebView` is a reparenting shim (`makeUIView` returns the host's webview,
`dismantleUIView` only unparents). `prewarmTranscriptHost` boots the webview at home so
the first open is warm; `startNewChat` adopts that prewarmed draft — unless an UNSENT
new-chat draft is waiting on disk, which it re-opens instead (see
[attachments.md](attachments.md#compose-returns-to-the-draft-it-left): a draft session has
no row anywhere, so its uuid is the only handle to what the user typed).
`ChatScreen.onDisappear` calls `detachCurrent` (flush mirror + detach), so the offscreen
frame-buffering contract above is unchanged.

## Frame ordering

Sink callbacks hop to the main queue via GCD (FIFO), **not** `Task` — reordered
`answer_delta`s would corrupt the transcript.

## connState

`connState` has exactly one `offline` trigger: a failed dial. Unsolicited drops go back
to `connecting` + 2s backoff; foreground reconnects debounce 400ms; the core coalesces
concurrent dials.

**`connected` means the gateway acknowledged the subscription, not that a `Subscribe`
was queued.** `SessionRegistry::connect` waits for that session's `SubscribeState` —
the bundle the gateway sends the moment a `Subscribe` registers — under
`SUBSCRIBE_ACK_TIMEOUT` (8s). Do not "optimise" that wait away. Enqueueing proves only
that a process-local unbounded mpsc accepted the frame; it says nothing about the
socket. And a cold start is the one path where the chat screen never dials for itself —
it always inherits the leg `relay_preconnect`/`direct_preconnect` opened at launch — so
without the ack a leg that died silently showed up as `connected`, with no `wifi.slash`,
until the pump's 45s `INBOUND_LIVENESS_TIMEOUT` noticed.

When the ack does not come, the core decides whether the LEG or the SESSION is at fault
from the leg's `last_inbound` stamp: a leg that carried nothing at all is retired (the
handle is **dropped**, not aborted, so the pump exits normally and its `on_disconnected`
fan-out sends every session on it back around the reconnect ladder); a leg that kept
delivering other traffic is left alone and only this connect fails.

## The native ⇄ web bridge

`app/ios/App/Web/TranscriptBridge.swift` ⇄ `app/ios/web/src/bridge.ts`.

**native→web:**
`init` / `pushFrame` / `setConnEpoch` / `userSent` / `sendFailed` / `blobResult` /
`retryBlob` / `fileState` / `audioState` / `videoPoster` / `setLanguage` / `setBottomInset` /
`jumpToLatest` / `jumpToMessage` / `outlineLoadOlder` / `requestOutlineHere` /
`requestSync` / `collapseHtmlPreview` / `flushPersist`.

**Language rides two of those, and the second one is not optional.** Everything
inside the webview — the copy-confirm pill, the code-block tooltips, the
work-block labels — is rendered by the bundle's own i18next, so native has to
say which language to speak. `init` carries it, and `setLanguage` pushes a
change. For a long time `setLanguage` had NO caller, and `init` is not enough on
its own: `retarget` skips `deliverInit` when the store is unchanged, which is
exactly what re-entering the SAME conversation does — so an EN/中 toggle
re-rendered every native string on the screen and left the transcript speaking
the old language until the reader opened a different chat.

The watch lives on the **bridge** (`TranscriptBridge.init` subscribes to
`Lang.shared.$code`), not on the screen, and that placement is the point: three
screens own a `TranscriptBridge` — the chat, the subagent child transcript, and
a project run — so a `.onChange` on one of them fixes one webview and leaves the
next author to remember. `DeckBridge` carries the same watch for the same
reason, and there the failure was the mirror image: its push lived in
`DeckContent.body`, which has not necessarily ever run, because the deck shell
is prewarmed at home. `dropFirst()` on both, since `init` already carries the
current value.

Two things this does NOT reach, because they are frozen at mint time rather than
translated at render: the compaction status line inside a work block
(`pushWorkStep` stores the rendered string) and client-minted notice rows
(`appendNotice` takes an already-rendered sentence). Both are persisted into the
mirror, so they keep their original language across cold opens forever. Fixing
either means storing the KEY beside the text and re-resolving at render.

**web→native:**
`ready` / `shown` / `sync` / `mark_read` / `persist` (`stateJson`, stringified in the
WebContent process) / `fetchHistory` / `requestBlob` /
`queryFileState` / `downloadFile` / `previewFile` / `shareFile` / `viewImage` /
`audioToggle` / `audioSeek` / `queryAudioState` / `playVideo` / `requestVideoPoster` /
`retry` / `openUrl` / `copy` / `log` / `jumpVisible` / `outline` /
`outlineHere` / `subagents` / `htmlPreviewMaximized`.

(The blob/file/audio/video messages are covered in [attachments.md](attachments.md).)

`copy` is a user-bubble long-press: native writes `UIPasteboard` + fires a haptic,
because a `file://` WKWebView rejects `navigator.clipboard` outside a live gesture.

Tool approvals deliberately add **NO** bridge message in either direction: the card is
native and reads the frame stream directly, and the transcript's own badges come off
frames it already receives (see [approvals.md](approvals.md)).

### The stop button

`ChatStore.agentRunning` derives directly from the native turn phase. An empty
composer shows Stop while waiting for a new turn or receiving live work. Typing
a draft changes the button to queue it. The transcript reserves space for its
own progress indicator and has no authority over the native button.

Removing a parked message leaves a running turn stoppable. When the turn
ends, the button returns to Send even if the user is confirming removal.
A send or manual retry opens a bounded wait for its turn. If all sends in
that window fail, the wait ends immediately. An older failure cannot clear
the next send's window. Only a live completion can advance the
[interjection queue](sync-and-outbox.md#interjection-queue).

A user echo confirms delivery before the actor decides which turn can take
the message. A mid-turn send stays visible below the ongoing work and streamed
reply until its placement is known. Reasoning and tool events keep updating
the same work block. The first tool start after a send requests a newest
page, so a second long Bash call can appear below the interjection while
the agent is still working. The final reply requests placement again for
sends that may have missed the last tool boundary. The mirror carries
`placementPending` until the page arrives. A difference from the reply's
ordinal would skip the messages the agent already accepted.

The gateway's subscription can cover several work cards. Each durable
user ordinal separates the preceding tool batch and its narration from
later work. The client matches sends by platform message ID and tools by
their declaring ordinal and call ID. This also repairs repeated work in
older mirrors. The text itself may legitimately repeat. Messages that
missed the boundary stay together after the reply.

A native `chat_deferred` frame replaces the temporary dimmed bubbles below the
streaming answer. They are scoped to the mounted session and kept separate
from the mirror and outbox replay. The bridge delivers a final reply and its
automatic sends in one WebKit evaluation. Each optimistic row replaces the
deferred bubble with the same ID in the same React commit. Clearing the
deferred batch first could collapse a long thread's scroll range for a frame.

### The turn indicator claims its box at send

`handleUserSent` sets `awaitingReply` in the same commit as the optimistic
bubble. This reserves a hidden `.work-pending` row so the turn start one
round trip later does not shift the conversation by 43px. The row and the
first live work header both measure 19px. The hidden reservation expires after
`AWAITING_MAX_MS` if no turn starts.

Once the turn starts, `waitingForFinal` keeps “Working” visible without a
timeout. An open work card takes over the indicator when steps arrive.
Streamed text, an inactive `turn_state` and an idle `subscribe_state` can
all precede the final message. Only the final assistant message, a stop or
a terminal failure clears the indicator. A blank reply is reported as a
terminal warning. A tool failure marked `mid_turn` leaves the turn running.

A sync page can supply the missing outcome. A replay of an earlier reply
cannot finish a later turn. On reopen, ordinary chats resume the newest
uncancelled work block if the server marked it incomplete. Older pages can
have the same flag at a page boundary, so only the newest edge qualifies.
The native send queue tracks gateway activity separately.

Other paths also pin the transcript to `maxScrollTop(el)`. The
ResizeObserver on `document.body` re-pins any height change the layout effect misses, so a fix
that only guards one of them does nothing. `transcriptScroll.test.tsx` pins the no-move.

### Sync and persistence

The `sync` message carries the webview's cursor (`sinceOrdinal`, null = baseline) +
elected page size; native answers with a synthesized `sync_page` frame (or `sync_failed`).

Transcript persistence is the per-session mirror file, a pure `{rows, cursor}` cache
(**NOT** webview localStorage — `file://` storage is unreliable and upgrade-fragile). See
[sync-and-outbox.md](sync-and-outbox.md).

## Keyboard

The transcript webview is FULL-BLEED and its frame **never** tracks the keyboard — a
keyboard-resized WKWebView relayouts once, async, at the final size, so content sits
still through the slide and snaps at the end.

Instead `ChatScreen` measures the composer's top edge (it rides the keyboard via safe
area) and feeds the covered strip over `setBottomInset`. The composer derives its
clearance above the keyboard from the available screen bounds. This keeps a tap
that clears focus from moving the dock before the keyboard starts to descend.
The spacer after `.chat-log` takes its final height immediately, with 36 px of
clearance above the composer in both regular chat and inline questions. A
ResizeObserver watches the page height and pins a following reader to the
new reachable bottom. This covers both the composer spacer and changes to
the log's top padding when WebKit resolves the safe area after first paint.
Observing the two content boxes separately misses padding changes.
Earlier builds animated the message list's bottom padding for 250 ms and
scheduled JavaScript scroll corrections for 350 ms after an inset update.
The spacer removes both sources of repeated layout and scroll work.
`TranscriptKeyboardMotion` tracks a native view attached to the composer.
For a following reader it mirrors the movement of the dock's top edge onto the
scroll layer. This includes the dock's position and any height change about
each layer's anchor point, with the original animation timing. A presentation
offset compensates for WebKit committing the new scroll
position asynchronously. Short threads move only as their content reaches the
dock. Interactive drags return control to the scroll view.

When only the composer's height changes, the dock's bottom stays put. The
bridge resets the native correction and lets WebKit settle the spacer. An
automatic send can remove a queue row and append a long bubble in the same
frame. Applying the keyboard offset calculated from the previous document in
that case can move the visible content entirely offscreen. Sending a bubble
also retires any keyboard correction already in progress. During keyboard
motion, a scroll range or offset change larger than the dock's travel cancels
the correction, including when WebKit reports the offset before its new content
size. Automatic sends preserve the current follow state so a reader in history
keeps their place.

During navigation SwiftUI can measure the incoming composer near the middle of
the screen before docking it at the bottom. Keyboard motion requires two
positions from the same attached composer and a visible transcript.

The scroll listener tracks whether the reader is following. It never writes
the bottom offset back in response to a scroll. WebKit can deliver native
motion after cancelling touch events, even after reporting the bottom again.
Writing back on each such event can pull the page down on every frame of a
drag. The listener compares the offset with the last bottom the page followed.
If the document grows under a stationary reader, the layout effect or resize
observer moves them to the new bottom. WebKit can replay an old offset a
frame later, so a resize schedules one check two frames out. A touch cancels
it immediately. Once layout settles, movement back into history suspends
following even when the page received no touch events.

While a finger is down, automatic positioning pauses. Only a stationary hold
can catch up on lift when content grew. A cancelled touch yields to native
scrolling. A tap that dismisses the keyboard keeps following through refocus.

Manual drags and momentum settle at their natural offset. Incoming replies
and keyboard changes preserve that position while it remains reachable. During
keyboard dismissal, a reader near the end stays still until the shrinking scroll
range reaches their position, then follows its edge for the rest of the motion.
The page and native scroll layer allow one point for rounding at the bottom.
Scrolling to the end or tapping the jump button resumes following. The button
appears beyond 96 px.

The bottom scroll target is the document height minus the layout viewport
height. During keyboard transitions WebKit can expose an out-of-range target
for a frame before clamping it. Targeting the full document height moved the
questions a whole viewport offscreen when the written-answer editor took focus.

The inset ALSO rides the `init` payload (`bottomInset`, null until native has
measured it), and `applyBottomInset` in `bridge.ts` is the only writer of the
variable. Both exist for the first paint: the `bottomInset` event is buffered
until the tree subscribes in a passive effect, and a separate `setBottomInset`
evaluation can land after the page's first commit — either way the mount pin
measured a zero inset, painted the newest rows under the composer and then
jumped up by its height.

If `init.bottomInset` is null, `awaiting-inset` keeps the page hidden until the
first inset event. The transcript then pins and posts `shown` when it reveals.
Scheduling a notification immediately after
`root.render` does not prove the layout is ready. The retarget timeout cannot
lift this geometry gate. Read-only hosts declare `hasComposer: false` and send
zero, and the browser preview does the same. A staged replacement inherits the
old bridge's composer geometry before attachment, so it can settle behind the
old page without waiting for its own composer to mount.

Composer measurements belong to their `TranscriptTarget` instance, not the
shared webview. Retargeting cannot seed a new conversation with the outgoing
composer's height (including its keyboard or draft). A measurement that arrives
before `onAppear` is retained for that target; a late outgoing callback cannot
change the incoming inset. Detaching a target discards its measurement.
Inset bridge calls also carry the session id, so a queued call from the old
session cannot resolve the incoming page's first-layout gate.

One signal covers keyboard, composer growth, and the notice line.

## Width changes and the reading band

The keyboard never resizes the webview, but the window does. For years that
meant a rare rotation, and the web side was written as if the width were fixed.
iPhone Duo made it routine: closing or opening the phone moves the app between
the outer display (~466pt) and the inner one (~951pt, regular width) **live**,
and Split View on the inner display gives a half-width window with unequal left
and right safe areas. Every row rewraps, and WebKit has no scroll anchoring, so
`scrollTop` keeps its pixel value and points at different content.

**The reader's place is held by a row, not a pixel.** `resizeAnchor.ts` is the one
scheme, shared with the card page so the two cannot drift: capture the first row
still on screen and its offset, then write `scrollTop` so it sits there again. The
REPLACE anchor uses the same two functions. On a width change the page
observer follows the new bottom and the log's width observer restores a
parked reader's row.

**A long row is held by its block, not its top.** One agent reply can run several
screens, and a fold rewraps every line of it. With only the row's top kept at its
offset, the reader landed a paragraph or more away from where they were, which was
measured on the 300-message test thread. The transcript passes
`ROW_PART_SELECTOR` (paragraphs, list items, code blocks, headings, table rows,
display math). When a row straddles the top edge, the anchor also records which of
those blocks crossed it and where, and the restore puts that block back. Two
refinements came out of the simulator pass:
- A straddling row whose only on-screen part is its tail (the timestamp, with every
  block above the edge) gives way to the NEXT row, whose top is on screen and exact.
- Blocks with no box (hidden, not laid out) are ignored. Under jsdom every block
  measures zero, and treating zero as "above the edge" skipped rows that were on
  screen.

The card page does not pass a selector: its `data-anchor` rows are already
block-sized, and its anchor round-trips through native (`IssueStore.ScrollAnchor`),
whose wire shape this does not change.

**Known residual (2026-10-24, iPhone Duo simulator, iOS 27.1):**
- Folding (inner → outer) holds the edge row to within 1pt.
- Unfolding (outer → inner) can land the reader 24–76pt off: same rows, the edge one
  part-way off screen. Not chased to the root. The suspect is the
  `CV_REFRESH_DEBOUNCE_MS` pass below. Its restore covers the un-stamping, but the
  re-stamp two frames later is not followed by one, and a row above the reader whose
  remembered size is still the old width's would move the thread then.
- To diagnose it, log `captureRowAnchor()` around the width-change restore, the
  refresh, and the re-stamp, then compare.

**The place has to be captured BEFORE the reflow, and that is the subtle part.**
The observer runs after layout, so a row read inside its callback is already at the
new width — the anchor would faithfully restore the wrong place. Nor can it be read
on the way in: any geometry read in the frame the viewport changed forces the new
layout. So `holdPlaceAcrossWidth` keeps the place warm instead — re-read once per
frame while the reader scrolls, and after every observed resize (the log changes
size whenever its content does) — and hands the width change the copy from the
layout before. The transcript first checks whether the previous row still crosses
the viewport edge. When the reader moves past it, a binary search over the
stacked children locates the new row before measuring its paragraph offset.
A scroll capture that finds the box's width changed under it skips
that frame: WebKit clamping `scrollTop` to a shorter thread can fire a scroll event
in the very frame of the resize, and reading there would overwrite the one good copy.
Width means the CONTENT width: inside the capped band the viewport can change
without a single row rewrapping, and then there is nothing to hold.

**Containment's remembered sizes go stale too.** `contain-intrinsic-size: auto`
remembers a row's height at the width it was last laid out at, so after a fold every
offscreen row would scroll in at its old height and snap — the scroll-up shake,
back one row at a time. Once the width has held still for `CV_REFRESH_DEBOUNCE_MS`
(a Split View drag streams a resize per frame, and each pass lays out the whole
mounted thread), `data-cv` comes off every mounted row and the ordinary stamping
pass hands them back two frames later. Taking the stamps off reflows rows ABOVE the
reader too, so the refresh captures the place first and puts it back in the same
task, before anything paints. It renders every mounted row once — the bounded mount
is what keeps that affordable; don't let it become the whole mirror.

**The reading band.** Uncapped on the inner display, assistant prose ran ~125
characters a line and an 80% user bubble ~730pt wide. `--reading-width` (720px,
gutters included; native mirrors it as `Theme.readingWidth`) caps it, cut out of
`.chat-log` with `padding-left`/`padding-right` — never `max-width` on the log: the
document is the scroller, the whole width must still scroll, and the fixed
full-screen HTML preview must not inherit the cap. The 1.25rem gutter applies
inside the band, and each side clears its OWN `env(safe-area-inset-*)`
(`--reading-band-left/right`); never assume the two are equal. Today the native
side keeps the webview out of the side safe areas (`ChatScreen` ignores only top
and bottom), so those insets read 0 — the `env()` terms are what keep it right
if that changes. The card page uses the same band.

The bridge retains the composer edge even before the webview has a window.
`InsetTrackingWebView` (shared with the issue page) retries the inset on window attachment and layout, with
whole-pixel deduplication in the bridge. Notification entry can measure the
composer and finish page readiness before attachment; neither event is guaranteed
to fire again afterward. Window layout also retries when the window height changes
without a new composer edge. Page readiness still forces a replay after a reload.

## Wire-type sentinels

Two compile-time pins, both type-only, both enforced by `pnpm build` (`ios-web` in CI is
the only place they are ever evaluated):

`app/ios/web/src/wireSentinel.ts` (and `app/web/src/api/wireSentinel.ts` for the web chat)
pin the hand-written frame mirrors to the ts-rs-generated contract
(`sidecars/sdk/channel-ts/src/generated/`) — a wire-side rename/retype fails the build.
`bigint`→`number` is mapped (this bundle receives JSON, not the SDK's msgpack).

`app/ios/web/src/restSentinel.ts` does the same for `TranscriptRowItem`, the shape the
`sync_page` / `history_page` rows arrive in. That one is not a ts-rs type — the ffi passes
each row through as an untouched `serde_json::Value`, so what lands here is the gateway's
utoipa DTO `ChatTranscriptItem`, which `scripts/check-ts-bindings.sh` does not cover.
The sentinel reads `app/web`'s generated schema across the project boundary (type-only,
so `tsc` follows the path and no bundler or pnpm resolution is involved) rather than
generating a second byte-identical copy here — a second copy would be a second thing to
regenerate, i.e. a new drift surface inside the gate built to close one. It asserts
assignability BOTH ways: every generated key must be mirrored (an addition nobody reads
yet is invisible otherwise — how `turn_complete` sat unused for months) and every
mirrored key must still exist. Two deliberate
exemptions, both explained in the file: `Option<T>` fields carry
`skip_serializing_if = "Option::is_none"`, so their `null` never rides the wire, and
`ChatAttachment` stringifies the wire's `AttachmentKind` enum.

## Transcript rendering

Web-chat parity, mobile-restyled: user messages keep the black bubble; assistant replies
are bubble-less full-width `react-markdown` + `remark-gfm` prose, rendered live WHILE
streaming (rAF-coalesced; the web app only applies markdown on finalize).

`reasoning` / `tool_started` / `tool_completed` / transient-notice frames fold into a
per-turn collapsible work block ("处理中" card → "处理了 Xs ›"); answer text interrupted by
more work settles into the block as a prose step.

**The collapse hides the machinery, not the words.** `segmentWorkSteps` (`WorkBlock.tsx`)
splits the step list into maximal alternating runs of *speech* (`prose`) and *machinery*
(reasoning / tool / status / notice); only machinery answers to the "处理了 Xs ›" toggle,
and the chevron is rendered — and the button enabled — only when there is machinery to
hide. Speech renders in every state at `.work-said`, which is deliberately the same
reading band as `.msg.assistant` (1rem Inter / 1.6). That equality is the point:
mid-turn text arrives as an ordinary streaming reply and is reclassified as intermediate
only retroactively, so `foldStreamingIntoProse` used to shrink the paragraph the user was
mid-way through reading from 1rem to 0.85rem and slide it into the step feed, then hide it
altogether at turn end. Matching the destination to the source makes the fold a visual
no-op. Ordering derives from `steps[]`, which the live leg, the `subscribe_state` bundle
and the REST reconstruction all agree on, so a cold reload paints the same shape as the
live view. The web chat implements the same rule under the same function name
(`app/web/src/pages/ChatPage.tsx`), with the same case table in both test suites — there
is no gate enforcing that, so change the two together.

A finished run with a measured duration under one second displays “Worked <1s”
(「处理了不到 1 秒」), including runs closed by an interjection in the same millisecond.
Missing or invalid bounds still give a bare “Worked”. The live counter and cancelled
label continue to omit subsecond durations.

The zh label is 「处理中」/「处理了 Xs」, deliberately NOT 「思考」. It used to say "thinking",
which was already loose and became wrong once the collapse stopped covering narration: what is
left behind the toggle is reasoning, tool calls and status lines, so a tool-heavy turn was being
labelled as time spent thinking. 处理 is the neutral verb that covers both halves and mirrors the
en copy's Working/Worked. Don't "fix" it back.

The two REST-only readers (a subagent child and an issue run) set
`TranscriptTarget.expandsUnansweredTail`. REST reconstructs every work row as closed, so when no
final assistant message follows the tail, reducing it to `Worked` falsely reads as a normal sign-off.
Those readers default every machinery run in the trailing work sequence open.
Ordinary chats show live progress only for the current turn. A compaction watermark can
split the unanswered tail into two adjacent work rows, and both stay open with the `Compacted`
divider at the server-declared seam. A real assistant output after them restores the ordinary
collapsed default. This is initial state only—an arriving answer never snaps shut work already under
the reader, and a manual collapse is respected. An issue run has no sync route, so its synthesized
baseline `sync_page` must forward `ChatSessionDetail.compaction_points`; replacing them with an empty
list leaves the two work halves but silently loses the divider.

`bundleAnswer` is three-valued about the reply on screen, and the third value is the trap:
`recovered` (the bundle's trailing prose IS the answer in flight — paint it into `streamingText`),
`superseded` (it carries answer text but has moved past it — the reply on screen is stale, clear it)
and `unknown` (**no answer text at all — say nothing, leave it alone**). An empty or machinery-only
bundle is not evidence of staleness: `AgentEvent::Message` / `TurnState` clears the channel's
in-flight buffer while `active_turn_started_at` keeps reporting the turn active through post-answer
finalization, and the buffer stops recording at `MAX_INFLIGHT_ENTRIES` — clearing there deletes a
paragraph the user is mid-read of. The web chat mirrors this by name.

The REST plane needs the same hoist the `subscribe_state` bundle gets. `build_history_page` folds
the live channel's in-flight buffer into the trailing work block, and an `AnswerDelta` lands there
as a `prose` step — so a BASELINE sync taken mid-answer returns a page whose trailing block ends
with the text `streamingText` is already painting below it. `dropInFlightAnswerStep` strips it in
`applySyncPage`'s REPLACE branch while the server is active or the stream still holds text. Otherwise the paragraph
renders twice, and because the collapse no longer hides prose the duplicate survives turn end and
is written into the mirror. Safe because a persisted prose step is never a block's last — an
intermediate row's Text and its ToolUse are one persisted row.

Prose step identity is load-bearing for this: `mergeWorkSteps` keys a prose step by the
tool call it PRECEDES, not by its text, because two identical short paragraphs in one turn
("我看下测试。") would otherwise collapse to one — a silently deleted paragraph now that
narration renders. See `workStepKeys` in `Transcript.tsx` and the `repeated narration
survives` cases in `transcript/rows.test.ts`.

A reconstructed row's own judgements are read, not re-derived: a `/stop`ped turn's block
carries `cancelled` and its closed card says so ("已取消 · 处理了 Xs") instead of reading as
an ordinary completion — the live block learns it only when the reconstruction reconciles
in, so either side carrying it cancels the card. A reloaded notice keeps its
`notice_level` (the same warn/error ramp a folded notice step uses), and a persisted tool
step with no `tool_status` stays NEUTRAL — the old "ok" default painted every
result-less call green.

### Tool inputs and results

Tap a tool step to inspect its input. A small sanitized `tool_input` comes
with live starts, reconnect snapshots and REST history and works offline.
Show output fetches the result after `result_ordinal` arrives. If the input
is absent, opening the step fetches both the input and any available result.
The mounted step keeps the response across collapse. A remounted step checks
the native disk cache before contacting the gateway. The loading indicator
appears after 150 ms so a quick disk read stays quiet. Only the inline input
and lookup fields go into the mirror. AskUser keeps its question renderer.

`ToolCallLookup` saves each valid response on demand in the gateway's
`tool-details/` directory under Application Support, excluded from backups.
Each filename hashes the chat or run identity, session, call ID, declaring
message ordinal and optional result ordinal. An input fetched while a tool
is running cannot mask the finished result. There is no per-entry or total
size limit and no expiry. A damaged file falls back to the gateway. An
unbound client skips disk caching, and a failed write still returns the
response to the page.

`TranscriptHost` registers the WebKit reply handler `toolCallDetail` for chat
and project run readers. Only the transcript's main frame can use it.
The native target supplies the chat session or the project, issue and attempt.
The page supplies the call ID and the declaring step's `message_ordinal`,
which can differ from the work row's ordinal. The bridge checks the session
before dispatch and the target again before replying. A subagent has no
lineage-scoped detail route and can display inline input only.

### Scroll-up paging and row containment

Every `.msg-group` / `.work-ladder` is `content-visibility: auto` so offscreen
rows release their rendering (the memory story above). The cost is that a row
which has NEVER been laid out sits at its `contain-intrinsic-size` guess (160px)
and, as it scrolls in, takes its real height in one frame. WebKit has no scroll
anchoring, so everything under the reader moves by the difference — one jolt per
row, from -100px to several thousand, alternating in sign as short and long rows
come in. That is what a scroll up through history felt like once both the
bounded mount and containment landed: the whole page shaking. Correcting it
after the fact does not work. WebKit paints the snap before any ResizeObserver
or scroll handler runs, so a JS anchor only adds a bounce back on the next
frame (measured: more bad frames, not fewer).

So a row is never skippable before it has been measured once. Rows mount with no
`data-cv` and render fully (`:not([data-cv="done"])` → `visible`). That also
gives the prepend anchor real heights to do its arithmetic on. Two frames after
`document.fonts.ready`, Transcript stamps them `data-cv="done"`, and from then
on `contain-intrinsic-size: auto` remembers their real size. The attribute is
written imperatively and never by React, so a re-render keeps it and a remount
(a compaction divider re-keys its row) starts the row fresh again. In a macOS
WKWebView probe, the old CSS made 335 uncommanded shifts over a cold mount plus six 50-row pages,
up to 2377px each; the new CSS made 0. Memory on the paging path stayed at the
old level.

WebKit can freeze a rotating attachment ring after skipping an offscreen row.
A message containing an image, file or audio spinner keeps
`content-visibility: visible` until the last spinner disappears. The row then
returns to automatic containment. Images still start fetching only near the viewport.

The rest of paging is built not to move rows either:

- **The band is a viewport tall** (`max(SCROLL_TOP_THRESHOLD_PX, clientHeight)`).
  Paging at the very top made the prepend's scrollTop write land while a fling
  was running into the 0 clamp or the rubber-band. A screen of runway lands the
  page on rows nobody is looking at yet.
- **Only a reader who has left the newest edge pages** (`!followRef`). Without
  that, a thread under two screens tall would fetch a page on every open.
- **A failed page latches scroll-driven paging off** (`pagingFailedRef`) until a
  page lands or the connection turns over. Otherwise a fling through a
  screen-tall band stacks one notice per scroll event. The pill still retries
  on a tap.
- **One page per gesture.** A reservoir pop is synchronous, so `loadOlder`
  refuses while `prependAnchor` is armed (an uncommitted page).
- **The pill and the in-flight ring share one fixed `.older-slot`**, so starting
  a fetch changes no heights. An empty FINAL page still arms the anchor, because
  retiring the slot moves the rows below it.

### Timestamps

Every message row carries a **timestamp under its last bubble** (`.msg-time`), sided by
the group's `align-items` — the agent's at the reply's bottom-LEFT, the user's at the
bubble's bottom-RIGHT (web-chat parity; notices, which are centered marks, get none).

`ChatMsg.createdAt` is the server's `created_at` on a reconstructed row; the wire
`Frame::Message` has **no time field**, so a live reply and an optimistic send are stamped
on arrival and a later sync redelivery adopts the server's clock over that stamp (else the
time under a bubble would shift between the live session and the next cold open). Rows in
a mirror written before this existed simply have none.

### Links

Markdown links post `openUrl` to native (system browser) — an in-webview navigation would
replace the thread.

### Fenced code

`MarkdownCodeBlock.tsx` is the one fenced-code renderer used by the ordinary transcript,
read-only run transcripts, and the project card page. A declared fence language selects a
registered `highlight.js` grammar; an untagged fence is auto-detected, `text` / `plaintext`
stays plain, and an unknown grammar or highlighting failure preserves the original source.
The token markup is safe to mount because `highlight.js` escapes the source before adding
its own spans.

Every block has an always-visible copy button in its upper-right corner. It sends the raw
code (without the fence or CommonMark's synthetic trailing newline) through the existing
`copy` native bridge and briefly changes to a check. Both `TranscriptBridge` and
`IssueBridge` handle that message with `UIPasteboard`; do not replace it with
`navigator.clipboard`, which is unreliable in the `file://` WKWebView. The language label,
button, scroll/wrap bound, and syntax palette all live in the shared `styles.css`, so chat
and issue do not grow separate code-block skins. The token colours and code surface use
Panda Syntax Light while the surrounding controls follow the native Baybo chrome. The
theme maps parameters, properties, operators, escapes, and language variables explicitly;
leaving those token classes at the base foreground makes ordinary source look nearly plain.

### Agent-authored HTML previews

An assistant opts into a live preview with one fenced marker whose body is a blob
capability id, never the HTML source:

````markdown
```baybo-html
sha256:<64-lower-hex-digest>.<lower-hex-read-token>
```
````

The owner-only built-in `html-gen` skill authors a self-contained page and calls
the owner-only, content-generic `PutBlob` tool with `mime_type: "text/html"` and
a 16 MiB caller cap. The tool returns structured metadata; the skill takes its
`blob_id` and writes this marker into the final reply. `PutBlob` returns no
attachment, so `AttachFile` keeps its normal send-file semantics and no duplicate
file card is added. Ordinary `html` fences remain ordinary source code.

`HtmlPreview` renders the marker as a 420pt inline iframe from
`baybo-transcript://localhost/html-preview/<blob-id>`. The scheme handler reads
the blob cache-first (no base64 bridge copy), fixes the response MIME to
`text/html`, and supplies the CSP:

```
default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline';
img-src data:; connect-src 'none'; frame-src 'none'; object-src 'none';
base-uri 'none'; form-action 'none'
```

The iframe is `sandbox="allow-scripts"` with no `allow-same-origin`, so it has
an opaque origin: no storage/cookies, parent DOM, or same-origin access.
`TranscriptBridge` also rejects every non-main-frame script message because
WKWebView exposes native handlers inside subframes; the preview cannot bypass
the sandbox by calling `window.webkit.messageHandlers.baybo`. The response is
not stored in WebKit's cache and its Permissions Policy disables device-facing
APIs. Finally, `TranscriptNavigationPolicy` permits only the transcript index
in the main frame and `/html-preview/` in a subframe, so page code cannot
replace its frame with an external URL to escape the no-network CSP.

The card is a framed window: a surface-tinted chrome bar (line-art window glyph
+ label, then stroked reload / expand controls in the transcript's own 20-unit
1.2-weight glyph hand) over the page. Its height is `--html-preview-h` —
nothing on this side can measure an opaque-origin page, so the card picks a
height rather than fitting one, capped as a share of the viewport so a small
phone still shows the reply around it.

The toolbar reloads and expands the SAME iframe. Fullscreen is CSS-fixed rather
than reparented (no page reload or JS-state loss), while
`htmlPreviewMaximized` hides the native header/composer; the trusted parent
toolbar owns the close button. Detach/session-switch sends
`collapseHtmlPreview`, so a reopened chat never gets stranded behind an old
fullscreen preview — and that path alone is instant, because the page is about
to be repointed at another session.

#### Expanding and collapsing — the rect morph

**The maximize engine is Deck's**, down to the timing (`--html-preview-morph`
mirrors `.deck-max-animate`), for the reason Deck's exists: an `<iframe>`
reloads when its node MOVES in the DOM, so the box never moves. It lifts to
`position: fixed` at the exact rect the inline card occupied and animates by
RECT — `left/top/width/height` — so the page inside is laid out at every
intermediate size rather than drawn scaled. The `<pre>` holds that slot open
(`--html-preview-h`) so the collapse has somewhere true to land, and the
collapse re-measures the slot rather than replaying a remembered rect (rows keep
arriving while a preview is up, so its home may have moved down the thread).

The thread under the box is **parked by geometry, not by offset**
(`previewParking`): the expand records the slot and its viewport top, and a
dismissal — button, swipe or native collapse — first scrolls the slot back to
that top (clamped to what the thread can reach), THEN measures it as the morph's
destination. It used to park `window.scrollY` and restore it verbatim when the
class came off, after the morph had already measured its home. A fold or unfold
while the preview was up then rewrapped the thread, so the restored pixel offset
pointed at different content and the box shrank into a slot that moved out from
under it at the last frame. Nothing scrolls at the far end any more.

The transition itself is declared in `styles.css` and the geometry is written
from `HtmlPreview.tsx`, which waits on `transitionend`; its timer is a loose
upper bound, not a copy of the duration. Three writes are load-bearing:

- `flushSync` puts the fullscreen class on in the SAME synchronous block that
  pinned the starting rect — a scheduled render would paint the box at full
  screen first;
- the chrome bar sheds its status-bar padding one morph EARLY on the way out,
  since the class that would do it only flips at the far end; and
- **the morph is scaled to the distance actually left**
  (`--html-preview-morph-scale`), and a box already home is retired on the spot.
  Leaving `position: fixed` tears the box's compositing layer down and repaints
  every glyph in it — unavoidable, but it has to land WITH the motion. A release
  after a long edge drag has almost no travel left, and running the full
  duration anyway parked the box for a quarter second and THEN repainted:
  measured on a real agent page at 60fps as a single 280ms-late flash of the
  whole card. The scale is a custom property so the bar's own transition
  inherits it and lands with the box. It has a floor
  (`MIN_MORPH_SCALE`) from both directions: a transition scaled to nothing never
  runs, and a tail under ~5 frames stops reading as motion.

#### The morph's end state must BE the final state

Everything above is one rule: when the class flips, nothing may still be
mid-flight. Two ways it was broken, both found by diffing 60fps frames of a real
agent page and both fixed:

- **`.is-maximized` differed from the card in more than the rect** — it carried
  `padding-bottom: env(safe-area-inset-bottom)`, no border and square corners.
  Parked on the slot's rect the box was still reserving a home indicator, so the
  page inside grew ~34pt at the bottom the instant the class flipped. All of it
  now derives from `--html-preview-expansion` (0 = card, 1 = full screen), which
  `HtmlPreview.tsx` writes EARLY — a dismissal starts at 0, a drag rides
  `1 - travelled` — so the values travel with the box. **Anything added to
  `.is-maximized` that is not position/rect has to go through that variable.**
  (That bottom inset is gone entirely now — see below. What survives it is the
  rule: the class flip may change nothing.)
- **the settle retired the box on the first `transitionend`** — that event fires
  PER PROPERTY, and the morph moves seven of them. Whichever landed first flipped
  the class while the rest were a pixel or two short. It now waits on
  `getAnimations()`, the whole set.

**A fade was tried first and cannot work here.** The card can only be in one
place, so the moment the fullscreen box drops below full opacity the reader is
looking at the EMPTY reserved slot behind it. Measured off a 60fps capture:
~80ms of blank screen at the end of every dismissal, and a blank first frame on
every expand. Do not reintroduce an opacity-based enter or exit.

#### Full screen runs UNDER the home indicator

The expanded box clears no bottom safe area, and must not start: nothing on this
side can paint that strip in the page's own colours (the preview is
opaque-origin, unmeasurable and unreadable), so an inset drawn in
`--color-paper` is a **white band across the bottom of every agent page that
isn't white** — which the fixture's own white dashboard hid for as long as it
existed. An indicator over the last ~34pt of a scrollable page is the smaller
cost, and it is what a full-bleed web surface does everywhere else in the app.
The top is different and keeps its clearance: the chrome bar is OURS, and
`--html-preview-safe-top` pads it off the status bar.

`HtmlPreviewUITests.testTheFullScreenPreviewReachesTheBottomEdge` samples the
screenshot's bottom rows for brightness, because this is a claim about PIXELS —
by `exists` and `isHittable` the band was invisible, the box was full screen and
the iframe was in it. The demo document is deliberately DARK for the same
reason; a white one takes the assertion with it.

The message row hosting a maximized preview also opts out of
`content-visibility: auto` while the preview is up. That optimization implies
layout/paint containment, so it otherwise becomes the containing block for the
`position: fixed` card: the preview starts at the message row instead of the
viewport and cannot reach the screen bottom. The exception is scoped with
`:has(.html-preview.is-maximized)` to that one row; every other offscreen row
keeps its rendering containment.

**Paint containment is the general trap, and it applies while the row is on
screen too**: it clips the row to its own box, so anything a row deliberately
paints OUTSIDE itself is erased — correct node, correct rect, no pixels. Two
marks do exactly that and were both silently gone until
`:has(.copy-toast, .jump-ring)` gave them the same one-row opt-out: the copy
pill (which hangs above the bubble, or below it near the top of the scroll)
painted nothing at all in its default placement and kept only ~7px of 19px when
flipped below, and the jump ring's `inset: -4px` paper channel lost its top and
right edges on a user row and the entire ring on an assistant one. Any future
mark that hangs outside its row needs the same treatment, and only a PIXEL
assertion can catch its absence — `CopyPillUITests` reads ink out of the band
above the bubble for precisely that reason. The pill unmounts on its own
`animationend` event, restoring row containment. A second long press mounts a
fresh animation. The pixel test pauses the animation with a DEBUG launch flag.

Two ways out, both the same morph home:

- the toolbar's close button; and
- **a left-edge swipe**, which native lends to the preview
  (`EdgeSwipeOverride`, see [`navigation.md`](navigation.md)): with a preview up,
  the interactive pop is held off and the drag arrives here as
  `htmlPreviewDragBegin` / `…Move(px)` / `…End(dismiss)`.

  The finger drives the SAME morph — the box shrinks toward its slot, it does
  not slide. A translate would be a second, unrelated motion that the release
  then has to hand over to a shrink, and it drags a full-screen page sideways,
  which reads as the conversation itself moving. A full screen-width drag
  arrives all the way home; native commits the dismissal well before that, so
  the release always has travel left to animate. Rects are written straight to
  the element — no React state, so a drag costs no re-render — and the chrome
  bar sheds its status-bar padding along the way rather than in one step at the
  release (it is the only part of the box whose height a class flip owns).

Two more things keep the uncovered thread still, because the swipe reveals it
*while it travels*:

- native's chrome stays at FULL HEIGHT behind the preview (opacity 0, inert) —
  the composer's geometry is what native reports as the thread's bottom
  obstruction, and collapsing it moved that edge; and
- `postHtmlPreviewMaximized(false)` fires when the dismissal STARTS, not when it
  finishes — but the native chrome CROSS-FADES with the morph rather than
  cutting (`ChatScreen.chromeFade`). It is composited ABOVE the webview, so a
  hard cut showed at both ends: on the way in it vanished a beat before the box
  had grown over the thread (three raw frames of headerless conversation), and
  on the way out the back button and composer pill were drawn ON TOP of a
  still-full-screen agent page.

And one more, in the stylesheet: the rule that lifts `.md`'s clip (an ancestor's
`overflow: clip` also clips a `position: fixed` descendant) is scoped with
`:has` to the ONE message hosting the box. Applied to every `.md` under the
document class — which is how it started — it relaid every message in the thread
on the way in and again on the way out.

### LaTeX math

**LaTeX math** renders via `remark-math` + `rehype-katex` + `katex` (CSS/fonts bundled by
Vite, served by the transcript scheme handler — no CDN), preprocessed by `normalizeMath`
(`app/ios/web/src/mathDelimiters.ts`):

- `\(..\)` / `\[..\]` are rewritten to dollars in the raw source (CommonMark eats the
  backslashes before any remark plugin runs);
- a whole-line column-0 `$$..$$` is promoted to its own lines so it renders as a centered
  DISPLAY block (**NOT** via `\n\n` injection — that fractures a list/table/blockquote
  holding display math), while an embedded `$$` stays inline;
- and `guardDollars` (a linear pandoc-style pairing scanner) escapes any `$` that is not
  part of a valid inline math span — a `$...$` is math only if a valid CLOSER exists (not
  after whitespace, not before a digit), which is the "Balanced" `$` policy: `$x$`,
  `$3.14$`, `$2 + 2 = 4$` render, but prose money "$5 and $3" / "$12.50" stays literal (a
  local `$`+digit heuristic was tried and **rejected** — it destroyed decimal/arithmetic
  math).

Code is masked by a linear line scanner (no ReDoS; any-indent fences so a list-nested
fence is caught; an unclosed fence — the mid-stream state — masks to end-of-input).

Display math centers when it fits and left-scrolls when it doesn't
(`.katex-display > .katex { width: fit-content; margin-inline: auto }`, **not**
`text-align: center` — a centered wide equation clips its own unreachable left edge under
`overflow-x`), and `.md { overflow-x: clip }` keeps a wide inline expression from
scrolling the whole transcript sideways.

## Message index

`app/ios/App/Screens/MessageIndexSheet.swift` + `app/ios/App/Core/MessageOutline.swift` ⇄
`Transcript.tsx`'s `outlineEntries`: the chat header's trailing glass circle
(`text.alignright`) opens a sheet listing the user's OWN sends, each glossed with the
agent's answer; a tap parks the transcript on that message.

### The web layer owns the list

**The WEB layer owns the list** and native only renders it — `ChatStore.send` seeds the
optimistic bubble over the bridge and never routes through `pushFrame`, so anything
derived from the native frame stream would not see this device's own message until the
server echoed it back, and an offline send would never appear at all (the web tree also
filters `/stop` echoes and holds the loaded window).

Deriving from the same `messages` array the transcript renders is what guarantees every
listed row has a `data-row-id` anchor — the sheet can never offer a jump it cannot reach.
It is therefore a WINDOW over the loaded thread, surfaced honestly as `24+` plus a "load
earlier" row that runs the transcript's own backward paging.

### The jump

The page cancels any jump-to-latest glide and clears `followRef` synchronously
before jumping to a message. This keeps layout changes from pulling the
reader back to the bottom. The resulting scroll event updates the native
jump button just as it does for a manual scroll.

Landing clearance is `scroll-margin-top` on `.msg-group.user` AND
`.msg-group.assistant`, not arithmetic at the call site. The arrival ring mounts inside
`.bubble.user` (or the last `.attachment-bubble`), and for an agent row inside
`.msg.assistant`, because `.msg-group` is unpositioned; it replays off a NONCE — a boolean
would `Object.is`-bail a repeat jump to the same row. Both sides carry the clearance and
the ring because a SEARCH hit lands on agent prose as often as on a user send, even though
the message index only ever offers the latter.

### Jumping to a search hit

`jumpToOrdinal(ordinal)` is the search entry (`bridge.ts` → `Transcript.tsx`), and it
differs from `jumpToMessage` in two ways that matter.

**It addresses by ordinal, never by row id.** A user row is keyed by its
`platform_msg_id` with the ordinal carried beside it, so `m${ordinal}` resolves agent rows
and silently misses every user-authored hit. Resolution goes through `rowCoverageOrdinal`,
which knows both shapes.

**The row is usually not loaded, so it pages for it.** The window is tail-anchored with
only a BACKWARD frontier — there is `oldestOrdinal` + `hasMoreOlder`, no `newestOrdinal`
and no `hasMoreNewer` — and every live frame appends to the end. A window that stopped
short of the newest edge would weld the next reply onto an ancient row, so paging backward
until the ordinal is covered is the only way to reach it that keeps the invariant. It is
exactly what the reader's own scroll-up does, just driven.

The loop is **reply-driven, not a `for` loop**: `requestHistory` allows one request in
flight and its reply lands in the frame switch, so a `pendingJump` ref is re-evaluated
from a `useEffect` on `messages` — which covers the first paint, a `history_page` prepend
and a `sync_page` REPLACE alike, without the frame switch knowing the loop exists.

Three termination conditions, and the third is the one that bites:

1. **covered** — jump, clear the ref;
2. **at or above the floor but no row** — an ordinal inside the loaded window that renders
   nothing (a tool row). Paging only ever loads rows FURTHER BACK, so no number of pages
   produces it: stop immediately rather than dragging the reader through the whole history
   to fail at the end of it;
3. **`JUMP_PAGE_BUDGET` spent** — `prependOlder` advances the floor only on a NON-EMPTY
   page while `hasMoreOlder` can stay true, so "the floor moved" is not a condition
   anything may rely on and an empty-page loop would spin forever. The budget is
   decremented per REQUEST and is the only thing that bounds it.

Giving up appends a notice and leaves the reader where the paging got to — further back
than they started, which is worth something. `transcriptScroll.test.tsx` pins all three,
including the spin.

**`superseded_by` is not a jump target** — see [`chat-list.md`](chat-list.md#jumping-to-a-hit).

### Two traps

1. The `@Published` outline mirrors — plus `subagentsPresent`, which rides the same
   reset — clear in BOTH `retarget(to:)` and `case "ready"` (one webview, every
   conversation). The header entry they drive is PERMANENT for the index and
   presence-gated for subagents; neither is gated on thread length any more.
2. `deliver()` in `bridge.ts` ends in a bare `else e.jumpToLatest()`, so every new
   `Buffered` variant needs its own `else if` **ABOVE** it or the command silently becomes
   "scroll to the bottom" — TypeScript cannot see it; `bridge.test.ts` pins it.
