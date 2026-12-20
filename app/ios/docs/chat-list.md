# Chat list, unread, and push routing

*The device-local session registry behind the chat list, the live unread and approval marks that ride on it, the app-icon badge, and where a push tap lands. Governs `SessionIndex`, `SessionActivityHandler`, `ChatRowBody`, `app/ios/App/Core/BadgeCenter.swift`, `AppDelegate.registerForPush`, the NSE, and the FFI `SessionListSink` plumbing.*

## Chat list data

`SessionIndex`
(`Application Support/baybo/servers/gateway-<server-key>/sessions.json`) is the
device-local registry backing the list on BOTH legs.

Both direct and relay merge `chat_list_sessions()` over it on
appear/foreground/pull:

- **direct** uses REST `GET /v1/chat/sessions` with the stored Bearer plus
  `x-baybo-device-id`;
- **relay** uses the Noise-protected API tunnel.

Every mutation publishes the in-memory rows immediately, then snapshots them for
`sessions.json`. JSON encoding and atomic replacement run on one utility queue,
with a short coalescing window so a burst of activity pings writes only its latest
snapshot. A same-process rebind reads the pending snapshot while disk catches up,
so moving persistence off the main actor does not reintroduce stale rows.

### Merge rules

Remote wins for existence (a row missing remotely was hidden elsewhere).

In-flight local mutations (`pendingMutations`) and the `mutationEpoch` guard
beat a stale snapshot; otherwise server values win wholesale — a local row only
fills fields the server left nil (never overrides them).

### Transcript mirrors

Per-session transcript mirrors live in
the active server namespace's `transcripts/<id>.json`, one per session this
device has rendered, and **nothing sweeps them** — see "Transcript mirror retention" in
[sync-and-outbox.md](sync-and-outbox.md).

The legacy single-session UserDefaults keys (`ChatDefaults`) are migrated once
and retired.

### Row gestures

Trailing swipe archives / deletes, leading swipe pins — the three everyday verbs
(`ChatListScreen.chatRow`). **Long-press** carries the other two, in a
`.contextMenu` rather than more swipe buttons: a menu row has space to say what
it does, and rename in particular opens an editor, which is not something a
fling should raise.

- **Rename** (`AppStore.promptRename` → `RenameDialog`) — see
  [Renaming a conversation](#renaming-a-conversation) below.
- **Resync**, the per-session transcript rebuild
  ([transcript.md](transcript.md#per-session-resync-the-escape-hatch)). It lives
  on a row because it needs no conversation opened first and belongs beside the
  other session-level operations; the header capsule's model panel carried it
  first and no longer does.

The long-press is one shared modifier, `sessionContextMenu`, and **every screen
that lists a conversation applies it** — this list, `CronGroupScreen`'s fires and
`ArchivedScreen` — because where a row is listed says nothing about whether it
can be named or its transcript can drift. A new session-listing screen wires it
in too.

### Scroll hot path

The app opts into the full ProMotion range with
`CADisableMinimumFrameDurationOnPhone=true` in `project.yml` (and its generated
`App/Info.plist`). Without it, Core Animation cannot present the SwiftUI list
above the system-default frame rate on supported iPhones.

`ChatListTimeLabel` owns the time column's clock / weekday / date rule and keeps
its `DateFormatter`s on the main actor. A formatter is reused by locale,
template, calendar and time zone; constructing one in every row body makes cell
creation unnecessarily expensive, while keying only by language makes a time-zone
change reuse stale formatting state.

The REST merge likewise reuses one fractional and one plain
`Date.ISO8601FormatStyle` parser.
`/v1/chat/sessions` returns the whole list, so constructing both parsers for each
row's `createdAt` and `lastActive` turns a few hundred rows into hundreds of ICU
formatter initialisations on the main actor, precisely while the list is returning
onscreen.

An identical REST snapshot is also a no-op at the publication seam: it neither
assigns `SessionIndex.rows` nor asks SwiftUI to diff the list again. When a real
row change does publish, the list derives its cron buckets once per body pass and
wraps each chat/group row in an equatable view so unchanged visible row bodies do
not render again.

## Searching conversations

Full-text search over every conversation's title and prose, served by the gateway's
`GET /v1/chat/search` — the same endpoint app/web's `SearchPanel` calls, so this
is **one protocol implemented twice** and anything that differs between the two
clients is a bug on one of them. The index itself is documented in
[`docs/search.md`](../../../docs/search.md); nothing about it is iOS-specific.

**Entry point: the tab bar's trailing circle.** `HomeTab.search` carries
`TabRole.search`, and on iOS 26 the system lifts a search-role tab OUT of the
glass pill and floats it as its own detached circle at the trailing edge. On
18–25 the role degrades to an ordinary tab item, so no version branch is needed.
**Entering and leaving search switches WITHOUT animation**
(`searchAwareSelection` in `HomeTabView`, and `exitSearch()` for the ✕). The
native bar's hide/show is animated, and for the length of that animation it is on
screen at the same time as the field replacing it — the four-tab pill and its
search circle fading out under a field already opening. Disabling the transaction
removes the window: the bar is gone by the time the field appears. Scoped to the
search edges only, so every other tab switch keeps the Liquid Glass selection
morph. It also cut the focus delay noted below — the transition was most of it.

**`.toolbar(.hidden, for: .tabBar)` goes on the tab's CONTENT, never on the
`TabView`.** On the `TabView` it silently does nothing. That mistake shipped
here once and hid behind a weak test: the bar was still laid out, the keyboard
covered most of it, and ~37pt protruded BELOW the keyboard as a dark strip
(measured — keyboard ends at y=816, the bar ran to y=853). `isHittable` could
not see it, because a covered element is unhittable whether or not it is
hidden, so `SearchUITests` asserts the bar does not EXIST while searching.

**The field takes the tab bar's place.** The search tab's content carries
`.toolbar(.hidden, for: .tabBar)` and
`SearchScreen` docks its own field there via `.safeAreaInset(edge: .bottom)`,
with a ✕ circle trailing it. The field animates from the search circle's own
footprint out to full width, so the detached circle reads as stretching into a
field. **Entry only** — the exit leaves immediately; holding the tab swap for a
reverse animation was tried and dropped, since the native bar returns on its own
schedule regardless and the wait bought nothing but a slower exit. A `safeAreaInset` rather
than an overlay so the results list insets itself and its last card never parks
under the field.

**The field carries no magnifier glyph, and that is not an oversight.** It
coexists with the native tab bar for the length of the bar's own hide/show
animation — entering AND leaving — and the bar's search circle sits at exactly
that end of the screen, so a glyph in the field put two magnifiers one above the
other. The bar's timing is not the app's to control (it returns on its own
schedule, not on the tab swap — verified by holding the swap for the animation's
full duration and watching the bar come back anyway), so the fix is to stop
drawing the duplicate rather than to sequence them. The placeholder reads
"Search"; the glyph was decoration. The field's CONTENTS also fade with the
stretch, so the shrinking pill empties out instead of carrying text into a 48pt
circle.

✕ calls `exitSearch()`, which returns to `tabBeforeSearch` — the tab search was
opened FROM, recorded in `homeTab`'s `willSet`. Returning to a hardcoded `.chats`
would be a different bug wearing the same clothes, and `SearchUITests` enters
from Deck specifically to catch it.

The tab's content is `SearchScreen`, mounted WITHOUT the shared `section`
wordmark header — the docked field is the only chrome it needs.

**Opening a hit keeps the tab.** `openSearchResult` passes `keepTab: true`, the
one exception to `openSession`'s `homeTab = .chats` rule. It works because
the push lands on the OUTER `NavigationStack` — the one that WRAPS the whole
`TabView` — so the conversation covers the shell and the tab selection is simply
preserved underneath it. Popping returns to the Search tab with its query and
results intact. Without `keepTab` the back gesture would land on the chat list
with the results gone, which is the whole reason the flag exists.

**Tapping a result drops focus first.** The field is otherwise still first
responder when the conversation covers it, and UIKit restores first responder on
the pop — so coming back re-presented the keyboard over the results, visibly as a
grey snapshot followed by the live keyboard. `SearchUITests` asserts
`app.keyboards.count == 0` after the round trip.

`SearchScreen` focuses its field on ENTERING the tab, not on every `onAppear`: a
`TabView` keeps its pages alive, so `onAppear` also fires when the reader comes
back from a conversation, and raising the keyboard over results they just
navigated back to is not what they asked for.

**The keyboard lands well after the field opens, and that is not jank.** Measured
on 26.5 across repeated entries: SwiftUI does not APPLY the focus until ~700ms
after the tab change (steady, ±20ms), and the keyboard follows within ~40ms of
that — so the slow part is the focus handoff, not the keyboard. Disabling the
stretch entirely and deferring the focus request to the next runloop each changed
nothing, which places the cost in the `TabView` page transition rather than in
anything this screen does. The stretch is deliberately left immediate: syncing it
to `keyboardWillShow` would make the two move together at the price of ~700ms of
dead bottom bar right after the tap. Note the measurement is simulator-only — a
device may well be faster.

The idle state draws **nothing**: the field's placeholder is the only instruction
it needs. `.empty` / `.failed` still render, because those are answers to a query
rather than instructions.

**Scope is the gateway's default and is not configurable from the client:**
hidden sessions stay lost, archived ones stay archived, and cron *workspaces* —
fire sessions that are not conversations of their own — are excluded
server-side. That last one is not cosmetic. Such a session is dropped by
`/v1/chat/sessions` and 404s on the REST attach path, but the read path and the
device channel's `Subscribe` both scope by CHANNEL only, so before
`SearchScope::include_cron_workspaces` existed a hit there let the phone open,
read and even post into a conversation no client can list.

**`SearchModel` owns the querying**, apart from the view, so the four rules
that are easy to get wrong are testable without a UI host:

- every nonblank trimmed query is searched, including a single character;
- a **300ms debounce** (longer than app/web's 200ms — that panel talks to
  localhost, this one may cross a relay tunnel budgeted at 15s to first byte);
- a **monotonic sequence** guard, because cancelling the task cannot un-send a
  request already awaiting its answer and the relay leg can reorder two of them;
- **no request while an input method has an open composition**
  (`FocusedTextInput.isComposing`) — a Chinese keyboard puts the uncommitted
  pinyin in the binding, so a naive debounce spends a tunnel round trip on
  `shuju` and flashes "no matches" against a query nobody typed. **The check runs
  after the debounce, not when the binding changes**: tapping a candidate updates
  the binding to 数据 while UIKit has still not cleared `markedTextRange`, so
  checking at the change threw away the one change carrying the committed text
  and nothing retried — two letters plus a candidate searched nothing, while
  three letters or an English keyboard worked. By the time the debounce is up the
  flag is clear.

Results stay on screen while the next query is in flight; only the first query
blanks the view.

**Excerpts are highlighted by `SearchSnippet`**, a port of app/web's
`searchSnippet.ts` held to it byte-for-byte by shared vectors
(`app/web/src/pages/chat/searchSnippetVectors.json`, checked here by
`SearchSnippetVectorTests` and there by its own vitest suite; regenerate with
`pnpm --filter baybo-web gen:snippet-vectors`). Both ports work in **grapheme
cluster** space, which is what keeps a window edge from splitting an emoji ZWJ
sequence or stranding a combining mark. A card's title prefers THIS device's row
(`SessionHeadline`, the same rule the list's bold line uses) so one conversation
is not called two different things two screens apart.

**Title matches lead the list.** The gateway puts groups whose TITLE matched
first (`ChatSearchGroup.title_match`, decoded with `#[serde(default)]` so an
older gateway reads as "no title matches"). Such a card highlights its title
with `SearchSnippet.highlightAll` — the whole name, matched terms bold, never
the excerpts' windowed `snippet`, whose 12-cluster lead would crop the name from
the left and prefix it with `…` — and, to keep the highlight honest, names itself
with the gateway's `session_title` rather than this device's row — that string
is what the query matched, and the two only differ while the row's title is
catching up. `hits` / `total_hits` count messages only, so a **title-only**
group arrives with no excerpts and a count of 0, and the card shows neither the
excerpts nor a bare "0".

### Jumping to a hit

Each excerpt is its own button: with anchored jumping every hit is a distinct
destination, so a card-wide tap target would show the reader the line they
wanted and land them on a different one.

The ordinal travels in `AppStore.pendingJump[sessionId]`, consumed once by
`ChatScreen.onAppear` — **not** on the route (`ChatRoute` is `Hashable` and
compared for equality in several places, so a payload would make one
conversation two routes) and **not** by calling the bridge at the tap site (the
queued JS would be lost if the `TranscriptHost` were rebuilt in between).

**A title-matched card's title row opens like app/web's.** It is a button
(`search.title.<sessionId>`) that lands on the group's first (newest) hit when the group
has one, and for a **title-only** group calls
`openSearchResult(sessionId:ordinal: nil)` — no jump. That call REMOVES any
`pendingJump` entry for the session instead of writing one: a title has no
message to park on, and jumping to ordinal 0 would yank the reader to the start
of a long conversation. Clearing rather than skipping the write means a jump
left unconsumed for that session cannot fire in its place.

`TranscriptBridge.jumpToOrdinal` addresses the row **by ordinal, never by row
id**. A user row is keyed by its `platform_msg_id` with the ordinal carried
beside it, so building `m<ordinal>` resolves agent rows and silently misses
every user-authored hit — most of what a search finds. The web side resolves
through `rowCoverageOrdinal`, which knows both shapes.

The rest of the mechanism lives in
[`transcript.md`](transcript.md#jumping-to-a-search-hit): the row usually is not
loaded, and the window has no forward frontier, so reaching it means paging
backward under a budget.

**`superseded_by` is not a jump target.** It names the ordinal where a
compaction's re-inserted rows begin — rows the display read excludes — while the
superseded ORIGINAL still renders, so `ordinal` is always the address. See
`docs/search.md`; the gateway's own doc comment used to say the opposite.

## Renaming a conversation

`PUT /v1/chat/sessions/{id}/title` (`chat_set_title` over the active leg). Titles
are otherwise machine-written — the auto-titler generates one from the opening
message (the first question, plus its images when the lite model would see them
as pictures — a camera-roll HEIC counts, since it uploads as JPEG; see
`docs/modules/agent.md` → *Conversation title*) — and a rename settles the
conversation against it: the titler writes only where there is no title
(`set_title_if_absent`), so a hand-written name is never overwritten.

**The rules live in `RenameTitle`**, the Swift mirror of the web's
`renameTitle.ts` and, through both, of the gateway's `validate_session_title`:
interior whitespace collapsed, ends trimmed, capped at 80 **Unicode scalars**
(Rust's `chars()`, not Swift graphemes). The client normalizes rather than merely
validating, because the string it sends is the one it renders optimistically —
the endpoint stores the normalized form and broadcasts *that*, so anything else
would visibly rewrite itself a moment later.

An **empty** field cannot be committed and an **unchanged** one commits nothing.
There is deliberately no clear/reset-to-auto: an absent `SessionPatch.title`
already means "unchanged" on the wire, so a cleared title has no representation.
"Unchanged" is measured against the SEED the editor opened with (snapshotted in
`AppStore.PendingRename`) — for an untitled row that seed is the last user
message, and committing it would rename the conversation to its own preview.

**The staged intent** (`SessionIndex.pendingTitles` + `titleBaselines`) is its
own map, not a fourth `PendingMutation` case: that map holds ONE desired state
per session, so a rename staged there would discard a pending archive/pin. It
shields the optimistic title from both other writers — a REST snapshot composed
before the rename, and a live `SessionUpdated` title patch, which mid-rename can
only be an older auto-title the user's PUT is about to replace. `AppStore.pumpRename`
serializes one request per session (`pumpSessionMutation`'s contract) so two
renames cannot land out of order; a failure rolls back to the last
server-acknowledged title, including back to *no* title.

The editor is `RenameDialog`, hosted at the app root beside the confirms. It is
the one dialog here that raises a keyboard, so it owns its own avoidance and the
surfaces it floats over (`HomeTabView`, `ArchivedScreen`, `CronGroupScreen`) opt
out with `.ignoresSafeArea(.keyboard)` — otherwise the whole shell, glass tab bar
first, slides up behind the scrim while the user types.

## Live list unread

The gateway broadcasts a throttled `Frame::SessionActivity` (per-session ping,
no content) to EVERY connection on the `owner` channel — subscribed or not —
when a user send echoes or a session's turn completes (`SessionPulse`, installed
on the shared `owner` chat channel that both the web dashboard and this app
register as; TUI is excluded).

The FFI transport special-cases that frame in `dispatch_inbound_frame`, routing
it to a connection-global `SessionListSink` (set once via
`set_session_list_sink`) instead of the per-session `FrameSink` — so a session
the device never opened still updates the list.

`SessionActivityHandler` → `SessionIndex.noteActivity` bumps `SessionRow.unread`
and recency (persisted; ignored for the foreground session and unknown ids) as a
between-pulls accelerator — the badge is server-computed (`unreadCount` on the
list summary) and reconciled on every list merge. Once a visible chat's sync
loads its messages, `ChatStore` immediately advances the server-side read cursor
to the page's `next_cursor`; the webview's `mark_read` keeps advancing it for
live replies. The store deduplicates the two paths, and `chat_mark_read` clears
the badge across devices.

`ChatScreen` enter/leave marks the foreground session and clears its badge, and
entering also moves the server cursor straight to the session's tail
(`ChatStore.markReadOnOpen` → `chatMarkManyRead`, resolved by the gateway) instead
of waiting a sync round trip for the transcript's first cursor.

**A list pull must not paint back a count the user has already read.** The list
stays mounted under the open chat, so its pulls (app back to active, a stale-list
nudge, the pop from the previous chat) keep landing while the user reads, and the
read PUT is fire-and-forget. `merge` therefore takes the server's `unreadCount`
for every row except two: the foreground session (always 0), and a row whose read
PUT may not have reached the server before that snapshot was taken (its local
value stands). The second is why `merge` takes a `ListFetch` from
`beginListFetch()` rather than a bare epoch: every read PUT runs through
`SessionIndex.markingRead`, which clears the badge, holds it while the PUT is in
flight (`noteActivity` does not bump it either), and stamps the settle on a
`readClock` the fetch recorded at start — so a pull requested before the PUT
landed is distrusted for that row even when it arrives after. A bare
`chatMarkRead` outside `markingRead` reopens the race. Before this, the badge
cleared only one list round trip after the user had left the chat.

Relay warms the leg via `relay_preconnect`; direct via `direct_preconnect` (both
best-effort on launch/foreground) so the pings arrive while parked on the list.

## Stepping to the next unread

**Tapping the Chats tab when Chats is ALREADY selected scrolls the list to the next
row carrying unread**, one row per tap, walking down the rendered order and wrapping
back to the top. It does **not** open the conversation and does **not** mark anything
read: the badges are exactly where they were when the walk started. It is the
"one more, downward" gesture, not an inbox-zero machine.

`HomeTabView` reports only the GESTURE — a `@State` epoch bumped in the tab
selection binding (see [navigation.md](navigation.md#re-tapping-the-selected-chats-tab))
and handed to `ChatListScreen` as a plain `let`. The list owns what it means.

### The walk

`ChatListBuckets.nextUnread(after:in:)` is the whole rule, pure and unit-tested
(`Tests/NextUnreadStepTests.swift`): the first row with `unread > 0` strictly AFTER
the cursor in the array the list renders, wrapping to the top.

- **It wraps rather than stopping.** The gesture never consumes unread, so the walk
  cannot end by exhaustion — a terminal tap would leave an invisible gesture
  permanently dead.
- **It is addressed by `ChatListItem.id`, never by index.** Rows arrive, re-sort
  (any `SessionActivity` bumps recency) and leave between taps, so a position is not
  a handle. A cursor whose row has left the list restarts the walk from the top,
  which falls out of the rule rather than needing an invalidation listener.
- **A cron GROUP is one stop,** carrying `CronGroup.unread` — the sum over the fires
  drawn inside it, so an escaped pinned fire is counted at its own row and nowhere
  else. The walk cannot step *into* a group; those fires are rows of
  `CronGroupScreen`.
- **The pinned block is the prefix of that order,** so a pinned unread row is visited
  before any unpinned one. That is what pinning means.
- **`items(from:)` had to become a TOTAL order** for any of this to hold.
  `Array.sorted(by:)` is not documented stable and the group half is appended while
  iterating a `Dictionary`, so two rows sharing `(pinned, lastActive)` had no defined
  relative order between two calls — and a walk that visits each row exactly once
  cannot rest on that. The `id` tiebreak is what makes "one row per tap" mean
  anything.

The cursor is `@State` on `ChatListScreen` and nothing else: `AppStore.init`
early-returns under XCTest (so anything living there is unreachable from the unit
tier), a field there would survive a rebind into someone else's list, and
`SessionIndex.save()` carries a badge publish on every write — a reading position is
not worth a disk write plus a badge publish per tap. It clears on `.background`
(**not** `.inactive`: pulling the notification shade down must not wipe a walk in
progress). It deliberately does NOT clear on a tab switch or on popping back from a
conversation — continuing below the row you just read is the whole point, and a
lifecycle-event reset on this screen is a known bug source.

### The landing, and the trap under it

`ScrollViewProxy.scrollTo(target, anchor: .top)`, and `.top` is the only anchor that
works: measured on 26.5, `.center` and a hand-computed `UnitPoint` both degrade to
"scroll the minimum that reveals the row", which leaves an already-visible target
sitting exactly where it was.

**That forced the header clearance to move from `.contentMargins(.top, …, for:
.scrollContent)` to `.safeAreaPadding(.top, …)`** — same constant, same resting
layout (measured: first row top 120pt either way), but a content margin is content
PADDING and `scrollTo` aligns to the scroll view's INSET. Under the margin a step
landed its row at 62pt — beneath the 46pt bar and the top safe area, headline behind
the wordmark. As an inset the same number lands a stepped row exactly where row one
rests. `UnreadStepUITests.testTheSteppedRowLandsClearOfTheHeader` pins it against the
wordmark's own frame, because a row under the veil still reports `exists` and
`isHittable`.

The scroll is animated (`stepScroll`, 0.22s) because the gesture is directional and a
cut says nothing about which way it went. This is not the list's "every reshuffle
snaps" rule, which is about cells changing slot. If it janks on a long list on a real
device, deleting the `withAnimation` is the one-line reversal.

**A step is refused mid-drag** (`!dragging`) and leaves the cursor alone so the next
tap resumes. A programmatic scroll would otherwise fight the finger and hand the
hand-rolled pull its on-release check carrying a peak the user never released. With
the guard the step cannot reach `triggerRefresh` at all — `dragging` is set only from
`.tracking` / `.interacting`. Verified by instrumenting `triggerRefresh` on a
simulator: a 400pt drag fires it, three re-taps fire nothing. **That claim is not
testable at the UI tier** — `RefreshRing`'s `.accessibilityHidden(!isRefreshing)` does
not take the element out of the accessibility tree, so its existence says nothing
about whether a refresh is running.

### The arrival mark

An ink ring blooms around the landed row for ~960ms — the native port of the
transcript's `.jump-ring`, so the app's two "you have arrived here" marks read as one
beat. It is an EDGE rather than a ground because every monochrome wash this palette
can reach sits within ~9/255 of `pinnedRowTint` and would vanish on exactly the rows
a walk is most likely to visit; see [design-system.md](design-system.md#borders).

It replays off the tap's EPOCH, not off the row id: landing again on the same row —
the wrap onto the only unread row — is `Equatable`-identical, so without the epoch
the ring would not remount and the tap would look dropped. Same reason the
transcript's ring keys on a nonce.

**Nothing unread means nothing happens** — no toast, no scroll-to-top, no negative
haptic. It is the house pattern for a refused gesture, and it cannot surprise anyone:
with zero unread the Chats tab carries no badge, and `BadgeCenter.total` applies the
same archived filter `ChatListBuckets.items(from:)` does, so "the badge is empty" and
"the walk has no stop" cannot disagree.

## Scheduled job checks

In the cron job list, swipe right on an editable recurring job and tap the
terminal action. `CronJobsScreen` accepts a command, a directory relative to
`work/`, a timeout and vault names separated by spaces or commas. Test runs
the command on the gateway host with those secrets. It can have side effects
even if you cancel the edit. Clear the command and save to remove the check.
Built-in jobs have no edit action. A [skipped slot](../../../docs/modules/cron.md#bash-preflight-for-recurring-jobs)
creates no chat row.

## Chat-list approval mark

A conversation with a pending question or tool approval wears an
ink `hand.raised` glyph in the row's trailing meta column, leading the unread
capsule (`ChatRowBody.approvalMark`); a cron GROUP row ORs it over its fires.

The bit is `SessionRow.approvalPending`, fed by two paths that mirror unread's:

- server-computed `approvalPending` on the REST list summary (cold-start truth);
- a connection-global `SessionUpdated{awaiting_human}` patch tee'd to
  `SessionListSink` (`on_approval_pending` → `SessionIndex.noteApprovalPending`)
  as the between-pulls accelerator.

### Why a broadcast PATCH, not `Frame::ApprovalRequested`

It rides a broadcast PATCH rather than `Frame::ApprovalRequested` because that
frame only reaches connections **subscribed to that session**, and the client
that needs it is the one parked on the list, subscribed to nothing.

### Why the QUEUE publishes the edges

The gateway's human-ask queue publishes pending-state edges for both kinds of
prompt. The last close clears the mark, including when another client answers
or the gateway abandons the prompt.

### Never restored from disk

`approvalPending` is **never decoded from disk**: a parked gate lives in gateway
memory, so a mark restored on an offline cold start could only describe a prompt
that no longer exists.

`-baybo-demo-approval` with `-baybo-open-home` flips three rows live 2s in
(screenshot before/after).

## App-icon badge

`BadgeCenter` (`app/ios/App/Core/BadgeCenter.swift`) is the one writer on the app
side, driven from `SessionIndex.save()` (the funnel every list mutation already
passes through) and counting exactly what the main list counts — archived rows
excluded, coalesced on equality.

The gateway is the other writer, sealing a `badge` into the encrypted preview so
the NSE can set `content.badge` while the app is dead; it counts through the same
`fold_unread` as the chat list's per-row badges, so the icon and the rows cannot
drift into two implementations.

**Projects is deliberately absent from the icon.** Nothing about a board is
pushed — no APNs payload carries a board's attention count — so an icon badge
including it would be right only while the app was foreground and silently
stale the rest of the time, which is worse than not claiming it. The Projects
TAB badge does carry it, and moves only while the app is open, which is the
honest state of that feature. See [navigation.md](navigation.md).

Only `SessionIndex.shared` owns the icon (`ownsAppBadge`) — the suites run in
parallel against temp directories and would otherwise race over the host app's
real badge.

### Full authorization, not provisional

**`AppDelegate.registerForPush` asks for FULL authorization**
(`[.alert, .sound, .badge]`), not provisional: provisional is granted silently
but delivers *quietly* — no sound, no lock-screen alert, and no badge — which is
fine for "your agent replied" and useless for "a tool call denies itself in five
minutes unless you answer".

iOS honours `options` only on the FIRST determination, so an install that already
took provisional on an earlier build does not widen its grant;
`logAuthorizationState` records what was actually granted so that case is
observable instead of presenting as a feature that silently never works.

## Push tap routing

The gateway embeds `session_id` INSIDE the encrypted preview plaintext (never the
outer APNs payload — C stays blind, matching the hashed collapse-id invariant).

The NSE decodes it (optional field; the pinned AEAD fixture predates it and must
keep decoding) and stashes it in the delivered `userInfo` under
`PushPayloadKeys.sessionId` (one file compiled into both targets).

A tap reaches `AppStore.routeFromNotification` from two places. The tap that
LAUNCHED the app is read at scene connect — `SceneDelegate` in `AppDelegate.swift`,
off `connectionOptions.notificationResponse` — which is before the store exists,
so it waits in a static stash that `restoreOnLaunch` consumes in the same turn it
sets `route = .home`: the first frame is already the conversation. Every tap,
that one included, also arrives through `UNUserNotificationCenterDelegate.didReceive`;
that callback is async and lands after the first frames, which is why it cannot
be the launch path (it drew the chat list and then pushed the conversation over
it). The second delivery of a launch tap rewrites the same path and changes
nothing. `routeToSession` writes the path synchronously and without animation —
a tap comes from outside the app, so there is no screen of ours to slide from.
Foreground pushes present nothing.
