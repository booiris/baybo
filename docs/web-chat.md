# Web chat (`app/web/src/pages/ChatPage.tsx` + `app/web/src/pages/chat/`)

A feature reference for the Baybo **web chat UI** — the `/chat` route of the embedded React
dashboard. It documents *what the chat does*, organised by subsystem. For the dashboard's
build/embed pipeline, OpenAPI→TypeScript codegen, and asset handling see
[`webui.md`](webui.md); for the neo-brutalist visual language and the three-zone chat layout
see [`../app/web/CLAUDE.md`](../app/web/CLAUDE.md); for the gateway REST + chat-WebSocket surface the
UI talks to see [`modules/gateway.md`](modules/gateway.md).

The chat lives almost entirely in one large component, `app/web/src/pages/ChatPage.tsx`, with
focused helpers under `app/web/src/pages/chat/` (sidebar, folders, the interjection-queue store +
panel, the input-history ring, attachment rendering) and `app/web/src/components/` (the cron
inbox, the icon rail). Several keyboard affordances (the input-history ring, slash-command
completion) are deliberate ports of the terminal client (`crates/tui/`); those parities are
called out where they apply.

> Inline `~:NNN` line references are approximate navigation hints anchored to the named
> symbol — grep the symbol, not the number.

## Contents

- [Conversation list & sidebar](#conversation-list-sidebar)
- [Conversation folders](#conversation-folders)
- [Composer: send, stop, attachments, model](#composer-send-stop-attachments-model)
- [Slash commands & input history](#slash-commands-input-history)
- [Interjection queue](#interjection-queue)
- [Thread rendering & turn lifecycle](#thread-rendering-turn-lifecycle)
- [Connection, frames & data flow](#connection-frames-data-flow)
- [Cron inbox & navigation shell](#cron-inbox-navigation-shell)

## Conversation list & sidebar

The chat sidebar (`app/web/src/pages/chat/SessionSidebar.tsx`) is "zone 2" of the three-zone `/chat` layout (zone 1 = the global icon rail, zone 3 = thread + composer). It is a fixed-width (`w-[260px]`) `bg-canvas` column rendered from `ChatPage` (`app/web/src/pages/ChatPage.tsx`, around line 2192) with the full `SessionSummary[]` list, the active session id, the set of sessions with a pending approval, and a bundle of mutation callbacks. The list itself is a recency-ordered set of compact single-line rows organised into a two-level folder tree, with a lifted `Pinned` block on top and a trailing `Uncategorized` bucket. Folder mechanics (drag-and-drop filing, the tree, context menus) are documented separately; this section covers the per-conversation row behavior and the list's live-update model.

### New-chat button

A full-width amber `New chat` button (`RiAddLine`) sits in the sidebar header. Clicking it calls `onNewChat` → `handleNewChat` (`ChatPage.tsx` ~2147), which `POST /v1/chat/sessions`, prepends a synthetic row to `sessions` (newest-first), and navigates to `/chat/<new id>`. The prepend is guarded by a `prev.some(s => s.session_id === data.session_id)` check because the server's `Created` broadcast (a `Frame::SessionUpdated` full patch) also reaches this tab and `applySessionPatch` would otherwise add the row a second time — whichever path runs first wins, the second is a no-op. The button is `disabled` while `creating` is true (a request is in flight) and dims via `disabled:opacity-50`. A sibling action, `New chat here` from a folder's context menu, routes through `onNewChatInFolder` and immediately `PUT`s the new session's folder before navigating.

### List ordering: most-recent user message first, with pinned lifted out

Incoming server order is newest-first, and the one live update that reorders the list is a **user-authored message**: the conversation the user just spoke in moves to the front, whether they typed it in this tab, in another tab, or on the phone. Everything else merges in place. `applySessionPatch` and `applySessionActivity` both merge fields onto the existing row by index and explicitly leave position untouched — a title patch, a pin, or an assistant reply must not reshuffle the list under the user. The move itself is one three-line helper, `bumpSessionToFront`, called from exactly two places: `applySessionUserMessage` (this tab's sends and the inbound user echoes) and the `source === 'user'` arm of the `session_activity` handler — the latter being the *only* signal for a session this tab isn't subscribed to, since the user echo reaches subscribers alone. A genuinely new session (a patch for an unknown `session_id` carrying `created_at` + `last_active`) is **prepended**. `/stop` counts as a user message here, as it already does for the preview text — it is typed by the user, echoed as a user bubble, and reaches every client's pulse — with one consequence worth knowing: the router answers a stop *before* it touches `last_active` (`crates/agent/src/actor/router/user_input.rs`), so a stop is the one raise the server does not record, and the row settles back into `last_active` order at the next refetch.

The bump agrees with the server instead of fighting it, which is why it needs no client-side clock: `GET /v1/chat/sessions` sorts `last_active DESC` (`crates/storage/src/sqlite/session.rs`) and the gateway touches `last_active` on user input (`crates/agent/src/actor/router/user_input.rs`), so the next refetch reproduces the same order. `bumpSessionToFront` therefore moves position only and writes no field — no `last_active` on a live row is ever client-invented: `applySessionActivity` projects the server-stamped `at` off the pulse that comes back for the same message, and `applySessionPatch` merges whatever a full Created/unhide patch carries — both of them the server's own value. (The one locally stamped timestamp is the one a chat created in this tab is born with, until that Created patch lands on it.) Within `SessionSidebar`, the rows are then bucketed (`useMemo`, ~511): every `pinned` session is lifted entirely out of the folder tree into the top `Pinned` block; non-pinned sessions are grouped by `folder_id`; a session whose `folder_id` points at a folder that isn't *reachable* in the rendered tree (dangling parent, cycle, or depth ≥ 2 grandchild) falls back to `Uncategorized` rather than vanishing. Bucketing preserves the incoming order within each block, so "front of the list" means front of the row's own block: a pinned chat tops the `Pinned` block, a foldered chat tops its folder's chats, and a cron fire tops its group. A cron *group* has no array position at all — it sorts by its newest member's `last_active` — so a user reply into a fire floats the whole group only once the server's activity pulse lands. The `Pinned` block only renders when at least one session is pinned.

### Active-row highlight

The active row (`session.session_id === activeSessionId`) renders with the coral `bg-selected` background, a solid `border-black` + `shadow-brutal-sm`, and a **bold** title; inactive rows are borderless with a `hover:bg-gray-100` and regular-weight title (`SessionSidebar.tsx` ~133). Each row is a react-router `<Link>` to `/chat/<id>`, so clicking navigates. The whole row is also `useDraggable` (a chat is a plain draggable, deliberately *not* sortable, so dragging it never reflows the list — it only lifts out to drop onto a folder).

### Unread badge

`SessionSummary.unread` is **server-computed**: the session-list endpoint returns `unread_count` (unread assistant replies past the session's server-side read cursor, capped at 99 — `UNREAD_COUNT_CAP` in `crates/gateway/src/api/admin/chat.rs`), and the list load / refetch seeds the row from it (`unread: s.unread_count ?? 0`, `ChatPage.tsx` ~852/~956). Inbound `Frame::SessionActivity` pings are a live *accelerator* over that value: `applySessionActivity` bumps a background session's `unread + 1`; an activity for the currently-foregrounded session does not bump (the user can see it). The badge is a brand-gold pill showing the count (capped at `99+`) and renders only when `unreadCount > 0 && !active` (`SessionSidebar.tsx` ~118/179). The count is **cleared by advancing the server read cursor**: `markRead` (`ChatPage.tsx` ~867) `PUT`s `/v1/chat/sessions/{session_id}/read` with the session's sync cursor and optimistically zeroes the row. It fires on navigation into the session (~1395), after each sync for it (~802), and on a live ordinal-stamped reply while it is foreground (~1134) — so the badge stays 0 across a list refetch and a reload. `Frame::SessionActivity` is fired by the gateway's dispatch observer regardless of WS subscription state, so background sessions accumulate unread badges even when their transcript isn't being streamed; the `currentSessionIdRef` decides foreground-ness in the frame router (~782). Activity for a session the tab doesn't know about triggers a session-list refetch (`refetchSessionsAndFolders`): it is a conversation this tab has never seen — typically a recurring cron fire opening its own, or a chat started in another tab — and the pull is what teaches the sidebar its title and unread count.

### Relative timestamp that swaps to a delete button on hover

Each row's right slot shows a mono relative-age string from the local `relativeAge` helper (`SessionSidebar.tsx` ~67): `just now`, `<n>s/m/h/d ago`, then a `Mon D` locale date past a week. It is fed by `session.last_active`, which `applySessionActivity` keeps current by projecting the activity ping's `at` onto the row (taking the later of old/new) — so the age stays fresh without a list refetch. The timestamp is `group-hover:hidden`; **no space is reserved for the row actions**, so on row hover the timestamp is replaced in place by a pair of icon buttons: a pin/unpin toggle and a hide (delete) button. (The hide button uses `RiDeleteBin6Line`, the trash glyph, but its action is *hide*, not delete — see below.) Both action buttons call `e.preventDefault()/stopPropagation()` and `onPointerDown` stops propagation so clicking them neither follows the `<Link>` nor starts a drag.

### Rename

Right-clicking a conversation row opens the chat context menu, whose first entry (**Rename**, `RiEditLine`) swaps that row for an inline input seeded with its current label — the same interaction folders already had via `FolderHeader`. `Enter` commits, `Escape` and blur-with-no-change cancel. While a row is being renamed it renders as a plain `div` rather than the usual draggable `<Link>`: an input nested inside the anchor would navigate on click, inside the draggable would swallow pointer moves, and inside dnd-kit's `KeyboardSensor` would lose Space and the arrow keys. Commit calls `handleRenameSession` (`ChatPage.tsx`), which optimistically sets the row's title and `PUT`s `/v1/chat/sessions/{session_id}/title`, reverting the row if the server refuses. The server trims and collapses interior whitespace, rejects blank titles and anything past `baybo_model::MAX_SESSION_TITLE_LEN` (80 characters) with a 400, and broadcasts the **stored** title as a `SessionPatch` so other tabs and the iOS app converge without a refetch. The input mirrors that cap via `maxLength`, and the seeded draft is truncated to it — a cron fire's server-minted title is not bounded by it, so an untruncated seed would be a draft the server rejects unchanged. There is no "clear it and let the model re-title" affordance: an absent `SessionPatch.title` already means "unchanged" on the wire, so a cleared title has no representation (adding one would mean a tri-state like `folder_id`'s `FolderChange`, plus matching merge changes in `applySessionPatch` and iOS's `SessionIndex`).

Rename is offered on cron-fire rows too — a fire's own row renders `session.title`, so the new name shows once its group is expanded. It does **not** change the collapsed group header, which is the cron job's live title; renaming a recurring conversation means editing the job (`PATCH /v1/cron/{id}`).

The row title renders `session.title` — a short summary of the user's **opening message** (its first question, plus the images sent with it when the lite model would see them as pictures, so "what's this?" under a screenshot still names what the screenshot shows), generated server-side unless the user has renamed the conversation — falling back to `session.last_user_text` (the session's most-recent user-authored message, truncated) and then the italic placeholder `New conversation` when neither exists yet. The **title** is generated once, server-side, by the agent's title pass when a session's first user turn commits — and only while the conversation still has none, so a rename is never overwritten by a title pass that was already in flight (see [`docs/modules/agent.md`](modules/agent.md) → *Conversation title*); it arrives via a `Frame::SessionUpdated` patch carrying `title` (merged by `applySessionPatch`, which also drives the chat header's `activeTitle`) and is seeded on history load from `ChatSessionSummary.title` / `ChatSessionDetail.title`. The `last_user_text` **preview** (the fallback) is updated locally without a list refetch on this tab's own send and on inbound user echoes via `applySessionUserMessage`, which collapses whitespace and truncates to `PREVIEW_MAX_CHARS` (120) to mirror the server's `truncate_preview` — and, in the same call, moves the row to the front. Preview and position are folded into one helper on purpose: they are two halves of "a user message landed here", and a caller that picked up one and forgot the other would be the obvious bug. The move is deliberately not gated on the preview having changed, or re-sending the same string would leave the row where it was.

### Hide vs. delete, and the HideSessionModal confirmation

"Removing" a conversation from the list is a **hide**, not a destructive delete — consistent with the project invariant that session rows/transcripts are core data and must never be dropped by the runtime. The hide button's tooltip says so explicitly: "Hide from list (server-side row is kept)". Clicking it calls `onHide` → `handleHideSession` (`ChatPage.tsx` ~1897), which sets `hidePrompt` to the id and opens `HideSessionModal` (`ChatPage.tsx` ~2535) — an in-app confirmation replacing the browser's native `confirm`. The modal is titled `Remove conversation`, asks "Remove this conversation from your list?", and offers Cancel / Remove. Backdrop click and the `Escape` key both cancel (while idle); cancel is suppressed while `hideSubmitting`. Confirm (`confirmHideSession` ~2058) issues `DELETE /v1/chat/sessions/{session_id}` — which on the server side only flips the `hidden` flag — then removes the row locally and releases its WS view. If the active session was the one hidden, it navigates to a fallback session (first remaining, else the anchor) or to `/chat`. A server-side failure (e.g. 404) is surfaced inside the still-open dialog (`HTTP <status>` or the error body) and the row stays visible — the hide is server-authoritative. The local DELETE and a sibling tab's hide converge on the same `applySessionPatch` path: a `SessionUpdated` patch with `hidden: true` filters the row out and (in the frame router, ~763) releases the view and redirects if it was foregrounded.

### Archived conversations never render

Archiving is an **iOS affordance the web client only honours**: there is no archive button, no Archived view, and no unarchive path in the dashboard — a conversation archived from the phone simply has no row here, and comes back the moment the phone unarchives it. `GET /v1/chat/sessions` deliberately keeps returning archived rows (`crates/gateway/src/api/admin/chat.rs` — "the list never filters on it, so clients with an archived view can render it"), so the filtering is entirely client-side.

It happens **at draw time, not at ingest**: `sessions` holds the server's full truth and `withoutArchived` (`app/web/src/pages/chat/sessionBuckets.ts`) is applied on the way into `SessionSidebar`, into the bootstrap's anchor pick, and into the post-hide fallback navigation. Two things force that shape:

- `PUT /v1/chat/sessions/:id/archive` broadcasts a **sparse** `SessionPatch { archived }` and nothing else. Had the archive dropped the row from `sessions`, the later unarchive patch would arrive for an id the tab no longer knows, hit `applySessionPatch`'s "unknown session with no `created_at`" branch, and be discarded — the conversation would stay missing until a reload.
- `Frame::SessionActivity` for an unknown id triggers `refetchSessionsAndFolders`. An archived conversation still emits activity (the flag is never cleared by new turns), so a filtered-at-ingest list would pull the whole list on every ping, drop the row again, and pull again on the next one.

Filtering before `bucketSessions` also settles the derived blocks for free: an archived row is out of the Pinned block, out of its folder, and out of its cron group — and a job whose every listed fire is archived emits no group header at all, rather than an empty one. Sort order and the group's unread sum likewise only ever see the visible members.

Two deliberate non-consequences. A `/chat/<id>` URL for an archived conversation **still opens** and keeps its title and transcript — the link is the only way back in from the browser, so it is not taken away; only the *fallback* picks (cold-start anchor, post-hide navigation) skip archived, so the tab can never land on a thread with no row. And chat **search** needs no work: `GET /v1/chat/search` excludes archived conversations server-side unless `include_archived` is passed, which the panel never does.

Archive is not hide. Hidden rows never reach the client at all (the list endpoint filters them) and hiding is offered here behind a confirmation modal; archived rows arrive and are dropped locally, and the dashboard cannot produce or undo one.

### Pin / unpin

The hover pin button (and the context-menu `Pin`/`Unpin` action) calls `onTogglePin` → `handleTogglePin` (`ChatPage.tsx` ~1906), which is **optimistic**: it flips the local row's `pinned` immediately so the sidebar re-buckets (the row jumps to/from the `Pinned` block) and then `PUT /v1/chat/sessions/{session_id}/pin`. On request failure it reverts the optimistic flip. The server's `SessionPatch` broadcast (`pinned` field on a `Frame::SessionUpdated`) converges every tab. Pinned rows also carry a **persistent fill-pin glyph** (`RiPushpin2Fill`) before the title so the state reads at a glance even without hovering; that glyph is `group-hover:hidden` so it yields to the interactive toggle on hover. Pin state is independent of folder assignment — a pinned row stays in the `Pinned` block regardless of its `folder_id`, and assigning a folder to a pinned row (`handleAssignFolder`) does *not* auto-unpin; the assignment simply takes effect when it's later unpinned.

### Search / filter

The sidebar header carries a **`Search conversations` box** under the New-chat button (`SessionSidebar.tsx`), and it **replaces the tree rather than filtering it**: once the query is non-empty, `SearchPanel` renders in place of the folder/cron/pin structure, because results are a flat, cross-session, relevance-ordered list over which folders, pin and drag are meaningless. Clearing the box (the inline ✕, or `Escape` in the field) restores the tree. It is `type="text"`, not `"search"` — webkit paints its own unstyleable clear button inside a search input, next to ours, and doesn't route `Escape` through our handler.

The query goes to `GET /v1/chat/search` with nothing but `q` (`SearchPanel.tsx`), which means the server's defaults apply: **hidden and archived conversations are excluded**, and adding an `include_*` flag here would resurface exactly what the user filed away.

The search covers **titles as well as messages** (`docs/search.md`). Results are **newest first**: conversations by their newest matching message (a title match, flagged `title_match`, dates from the conversation's last activity), and excerpts inside a card newest first.

Each result card is one conversation — title, message-hit count, and a few **excerpts** cut around the match by `searchSnippet.ts` and highlighted client-side by substring. A title match marks the terms across the **whole** title (`highlightAll`): the excerpts' windowed `snippet` would crop the name from the left behind a `…`. **Every excerpt is its own click target** (the card is no longer one big button; the title row keeps the whole-card gesture and lands on the card's first, newest hit), because a result is a *place in a conversation* and three hits in one conversation are three different places.

A card can match on its **title alone**: no excerpts, no count (`total_hits` is message hits only, so it is 0). Its title row opens `/chat/<id>` with **no `m`/`q`** (`groupOpenOrdinal` → `null`, `searchOpenHref`). That is a plain open on the newest page, not a jump to ordinal 0. The title matches no row, so landing on the conversation's first message would scroll the reader away from where they would normally start, for no reason.

Opening an excerpt (or the title row of a card that has one) navigates to `/chat/<id>?m=<ordinal>&q=<terms>` and the thread **lands on that row** (`searchJump.ts` + the walk in `ChatPage`). Three things make that work, and each is load-bearing:

- **The row usually isn't loaded.** A conversation opens on its newest page, and the hit can be hundreds of rows above it, so the jump *walks* the page floor down — `before_ordinal` pages at the API's `limit=200` ceiling — until the floor passes the target. Bounded at `MAX_JUMP_PAGES`; measured against the live database, the longest conversation is 772 rendered rows, so reaching its **first** message costs 4 pages and the typical hit costs **zero**. The walk also has to wait out the underfill fallback, which takes the single-flight page gate first on a cold open.
- **The ordinal is not always a row.** The model's mid-turn prose is persisted at its own ordinal but *rendered inside* the turn's collapsed work card, so the landing rule is "the last row at or before the target", not `getElementById`. A hit compaction superseded jumps to `superseded_by` instead — the matched row is not in the rendered thread at all, and the excerpt's `compacted` badge is what says so.
- **A jump is scroll-back.** `pinnedToBottomRef` gates every auto-scroll-to-bottom path (the tail effect, the content ResizeObserver, the prepend's own anchor restore), so the walk drops it first; otherwise each prepended page would yank the viewport back to the newest row.

The landed row gets a 1.6s tint — a full-band strip on the row wrapper, so it reads the same whether a bubble, a notice or a work card landed — and the `q` terms are painted inside it via the **CSS Custom Highlight API**. Not `<mark>`: the bubble body is React-rendered markdown, and a wrapper hand-inserted into that subtree is undone by the next render. Where the API is missing the scroll and the tint still happen. The window is **front-loaded deliberately**: ~12 characters of lead-in against ~108 of tail, because the excerpt renders `line-clamp-2` in the 260px sidebar (~34 full-width CJK characters, ~58 ASCII) and every character in front of the match is a character that pushes the highlight past the clamp. A symmetric 60-character pad rendered **10 of 13 hits for one live query with the searched term off-screen** — real matches on cards that read as if they contain nothing that was searched for. Overflowing the clamp on the tail side is free; overflowing it on the lead side costs the whole feature.

### Other row affordances

Two more badges can appear in a row's right slot, left of the timestamp:

- **Queued-message badge** — a stacked-glyph (`RiStackLine`) pill showing the count of parked interjection-queue messages for that session, read from the shared `useQueueCounts()` store (independent of WS subscription). Unlike the unread badge, it is shown for **all** rows including the active one. Capped at `99+`.
- **Waiting-for-you dot** — a small `bg-warn` (white on the active row) dot, titled `"Waiting for you"`, rendered when the session id is in `pendingIds` (`pendingAskIds`, derived in `ChatPage` from the union of subscribed views' `pendingAsks` and each row's `awaiting_human`, mirrored from `SessionPatch` and seeded by the REST list so the mark reaches sessions this tab never opened and survives a reload).

### Live updates: frames and invariants

The list reacts to three WS frame kinds (routed in `ChatPage`'s WS effect, ~761):

- `Frame::SessionUpdated { session_id, patch }` → `applySessionPatch`. `patch.hidden === true` removes the row; an unknown `session_id` with `created_at` + `last_active` constructs and prepends a new row (a sparse `last_active`-only patch for an unknown id is dropped — `Created` arrives separately); otherwise present fields (`created_at`, `last_active`, `archived`, `pinned`, `awaiting_human`, `title`, three-state `folder_id` as absent/`uncategorized`/`{set:{id}}`) merge in place, and the function returns `prev` unchanged when nothing actually differs (referential-stability guard against needless re-renders — `archived` and `awaiting_human` are part of that comparison, or a sibling client's update would be swallowed). The merge rebuilds the row field by field rather than spreading, so anything no patch carries — the cron grouping fields and the group's pin — is copied across explicitly; a field missing from that list is destroyed by the next unrelated title or pin patch.
- `Frame::SessionActivity { session_id, source, at }` → `applySessionActivity` (drives `last_active` freshness + the unread bump, as above), then `bumpSessionToFront` when `source === 'user'`.
- User-echo paths → `applySessionUserMessage` (drives the preview title, and moves the row to the front).

Invariants worth calling out, since they're easy to misread: (1) the only live update that repositions a row is a **user-authored message** (creation prepends; everything else merges in place), so the order is stable under concurrent replies but does follow the user's own traffic; (2) the unread counter is **server state** (`unread_count`, off the session's server-side read cursor) that live activity pings only accelerate, and is always 0 on the foregrounded row; (3) the timestamp/age is recomputed from `last_active` on each render, not persisted; (4) the trash icon is hide-semantics, never a real delete; (5) `sessions` is the server's list verbatim — archived rows live in it and are dropped only where the list is drawn (see above), so nothing that reads the raw array may assume every entry has a row on screen.

## Conversation folders

The chat sidebar (`app/web/src/pages/chat/SessionSidebar.tsx`) organizes conversations into a user-created, two-level folder tree, rendered above a trailing **Uncategorized** bucket and below a lifted **Pinned** block. Folders are server state; per-folder collapse is the only client-local bit. The store lives in `app/web/src/pages/chat/folderStore.tsx`, context menus in `app/web/src/pages/chat/FolderContextMenu.tsx`, and all REST handlers in `app/web/src/pages/ChatPage.tsx` (`handleAssignFolder`, `handleCreateFolder`, `handleRenameFolder`, `handleMoveFolder`, `handleReorderFolders`, `handleDeleteFolder`, `handleNewChatInFolder`).

### Two-level folder tree

A `Folder` (`app/web/src/pages/chat/types.ts`) is `{ id, parent_id?, name, position, created_at }`; `parent_id` absent means top-level. Depth is capped at two levels — `MAX_DEPTH = 2` in `SessionSidebar.tsx`. The sidebar renders `topLevelFolders` (children of the `null` parent key) and, under each, its direct subfolders, recursively via `renderFolderSubtree(folder, depth)`. The recursion stops descending past depth 1: `subFolders = depth + 1 < MAX_DEPTH ? childFolders.get(folder.id) : []`, so a depth-2 grandchild folder is never walked.

`childFolders` is a `Map<parent_id|null, Folder[]>` with each sibling group **sorted by `position` ascending** — this `position` ordering is what folder reordering and nesting mutate server-side. Within a folder, subfolders render first, then the folder's direct chats (`directChats`).

Chats are bucketed by **reachability, not mere existence** (`reachableFolderIds`): only top-level folders plus folders whose parent is itself top-level are reachable. A chat whose `folder_id` points at a dangling parent, a cycle, or a depth-≥2 grandchild — folders that exist in the list but render nowhere — falls back to Uncategorized instead of vanishing. A chat with a `folder_id` that no longer exists at all does the same.

Each `FolderHeader` shows a collapse caret, a folder glyph (`RiFolder3Line` closed / `RiFolderOpenLine` open), and the name (or an inline rename input).

### Uncategorized bucket

The trailing **Uncategorized** block (`UncategorizedDropZone`) holds every non-pinned chat not filed under a reachable folder. It is always rendered, even when empty, where it shows the hint "Drop a chat here to remove its folder." It doubles as a drop target (dnd id `drop:uncategorized`): dropping a chat clears its folder, and dropping a folder promotes that folder to top-level.

### Create / rename / delete (delete dissolves, never deletes chats)

- **Create** — the "Folders" section label carries a `RiFolderAddLine` button that opens an inline `NewFolderRow` at top level (`creatingIn = null`); a folder's context-menu "New subfolder" opens one under that parent (`creatingIn = <parentId>`, only offered for top-level folders, gated by `canAddSubfolder = folder.parent_id == null` to keep depth ≤ 2). Enter commits a trimmed non-empty name, Escape cancels, blur commits-or-cancels. Commit calls `onCreateFolder(name, parentId?)` → `POST /v1/chat/folders` with `{ name, parent_id }`.
- **Rename** — context-menu "Rename" (or starting a rename) swaps the header label for an inline input seeded with the current name. `commitRename` fires `onRenameFolder` → `PATCH /v1/chat/folders/{folder_id}` only when the trimmed name is non-empty **and** actually changed. Note: the PATCH is fired from the handler body, not inside a `setState` updater, specifically because React StrictMode double-invokes updaters in dev and would send the request twice.
- **Delete** — the folder context menu's "Delete folder" requires an inline **"Delete?" Yes/No** confirm (state local to `FolderContextMenu`, not a native `confirm`). Confirm calls `onDeleteFolder` → `DELETE /v1/chat/folders/{folder_id}`. **Deleting a folder dissolves it — it never deletes the chats inside it.** Client-side this happens by convergence: the server broadcasts a `Frame::FoldersChanged` snapshot (folder gone) plus `SessionPatch.folder_id = 'uncategorized'` for each affected chat, and `applySessionPatch` (`ChatPage.tsx`) clears those rows' `folder_id` so they reappear under Uncategorized.

All folder CRUD handlers are **fire-and-converge**: they do not optimistically mutate the store-owned folder list; they wait for the server's `Frame::FoldersChanged` snapshot. On error they only `console.warn`.

### Drag and drop (chats and folders)

Drag-drop uses `@dnd-kit/core` + `@dnd-kit/sortable`. Folders and chats share one `DndContext` with `pointerWithin` collision detection; dnd ids are namespaced (`chat:<id>` / `folder:<id>`) and parsed back on drag end via `parseDragId`. A `DragOverlay` renders a floating preview (`ChatDragPreview` for chats, an inline folder chip for folders); the dragged source dims in place (`opacity 0.4`). The pointer sensor has a 4px activation distance so a click-to-open doesn't register as a drag.

Crucially, **chats are plain `useDraggable`, not sortable** — they are deliberately kept out of `SortableContext` (`allSortableIds` contains only folder ids). Chat list order is recency-driven (most-recent user message first within each bucket) and is **not** hand-arrangeable; dragging a chat only lifts it out to re-file it, and never reflows the list. Folders use `useSortable` (which registers the same id as both the sortable and the drop target via one `setNodeRef`/`isOver`, avoiding a double-registration race).

`onDragEnd` resolves by source kind:

- **Chat → Uncategorized drop zone** → `onAssignFolder(chatId, null)`.
- **Chat → folder header** → `onAssignFolder(chatId, folderId)`.
- **Chat → another chat** → ignored (order is recency-driven, never hand-arranged).
- **Folder → Uncategorized drop zone** → promote to top-level (`onMoveFolder(id, null)`), no-op if already top-level.
- **Folder → folder, same parent** → reorder within the sibling group via `arrayMove` → `onReorderFolders(parentId, orderedIds)`.
- **Folder → folder, different parent** → nest under the target (`onMoveFolder(id, targetId)`), with client-side guards that reject the move (server is the final arbiter) if it would exceed depth 2 (target is itself nested), if the dragged folder already has children, or if dropping onto itself.

`onAssignFolder` → `PUT /v1/chat/sessions/{session_id}/folder`, `onMoveFolder` → `POST /v1/chat/folders/{folder_id}/move`, `onReorderFolders` → `POST /v1/chat/folders/reorder`. Folder moves/reorders are fire-and-converge; a chat's folder assignment is **optimistic** (the row's `folder_id` flips locally immediately, reverting on PUT failure).

### Context menus

Right-clicking a folder header opens `FolderContextMenu` (Rename / New chat here / New subfolder [top-level only] / Delete folder); right-clicking a chat row opens `ChatContextMenu` (Move to folder ▸ submenu / Pin·Unpin / Hide). Both are rendered via a `document.body` `createPortal` so they escape the sidebar's `overflow-auto` clip and position at the raw cursor point (clamped to the viewport), and both dismiss on outside-click or Escape. The chat menu's "Move to folder" submenu lists every folder plus an explicit **Uncategorized** entry (`onMoveToFolder(null)`) and flips to the left if it would clip the right edge. "New chat here" calls `onNewChatInFolder` → `handleNewChatInFolder`, which creates a session (`POST /v1/chat/sessions`), optimistically inserts the row with that `folder_id`, files it (`PUT …/folder`), and navigates to it.

### Pinned vs. folder interaction

Pinned chats are **lifted entirely out of the folder tree** into the Pinned block at the top — a chat is filed under at most one display location, and pin wins. A row's `folder_id` is retained while pinned (assigning a folder to a pinned row does **not** auto-unpin; the assignment just takes visible effect once the row is unpinned). Bucketing reflects this: `s.pinned` short-circuits into `pinnedRows` before any folder check. Auto-expand of the active chat's folder path is suppressed for a pinned active chat (`activeFolderId = activeSession?.pinned ? undefined : activeSession?.folder_id`).

### Persistence and convergence model

The folder list is **server state**, mirrored on a flat `sessions.folder_id` column per chat (analogous to the `pinned`/`hidden` flat columns), with the folder rows themselves in their own table. The web folder list is seeded on bootstrap from `GET /v1/chat/folders` and **replaced wholesale** on every `Frame::FoldersChanged` WS snapshot — folders are few, so there is no patch-merge; both paths call `folderStore.replaceFolders` (`ChatPage.tsx`). `WireFolder` mirrors the Rust `FolderView` (`app/web/src/api/chatWs.ts`).

Per-chat folder assignment converges over `Frame::SessionUpdated` patches. `SessionPatch.folder_id` is the three-state `FolderChange`: **absent** = no change, `'uncategorized'` = clear, `{ set: { id } }` = file under that folder. `applySessionPatch` resolves it to the row's `folder_id` (`undefined` for the first two). This is the same channel folder-delete uses to dissolve chats to Uncategorized.

The **only client-local** folder state is per-folder collapse: `folderStore.tsx` persists the collapsed-id set under the single `localStorage` key `baybo.folders.collapsed` (stored as a JSON array; the key is removed when the set is empty). It is synced across tabs via the `storage` event. `collapsed` lives in React state for reactivity; an internal `collapsedRef` is updated synchronously before `setState` so two collapse mutations in one tick compose instead of clobbering through a stale ref. The store exposes an imperative `FolderApi` (`replaceFolders`, `toggleCollapse`, `setCollapsed`, `ensureExpanded`) consumed via `useFolderStore()` (non-reactive, captured once by the WS closure) and a reactive `useFolders()` (`{ folders, collapsed }`) for the sidebar. `ensureExpanded(path)` reveals the active chat's folder path on load (no-op when none on the path are collapsed). The `<FolderProvider>` wraps the app in `app/web/src/main.tsx`.

Gotchas / invariants: a stale or unreachable `folder_id` never hides a chat (it falls to Uncategorized). Chats are never user-sortable. Folder CRUD is fire-and-converge (no optimistic folder-list mutation); only chat folder *assignment* and the "new chat here" row insert are optimistic. Depth-2 nesting and self/child nesting are guarded client-side but the server is the final arbiter.

## Composer: send, stop, attachments, model

The floating composer pill at the bottom of the chat thread (`app/web/src/pages/ChatPage.tsx`, the `<form onSubmit={handleSend}>` block ~line 2322) carries the textarea, an attach button, an optional per-session model picker, and a send/stop button. It sits at `max-w-4xl` centered on the reading band; a page-colour gradient behind it fades scrolling bubbles out as they slide under the pill. Slash-command autocomplete and input-ring history are covered in a separate section.

### Send / stop button matrix

The footer renders exactly one of two buttons, chosen by `busy && !hasContent` (~line 2479):

- **Stop button** (red circle, `RiStopFill`) — shown only when `busy && !hasContent`: a turn is in flight *and* the composer has no draft/ready attachment. `onClick={handleStop}` issues `/stop`. Disabled while disconnected.
- **Send button** (amber circle, `type="submit"`) is available when a session is connected, all uploads have finished and the draft has content. Its tooltip reads "Queue message (Enter)" for a queued send. The composer placeholder identifies when a question is holding the queue.

`busy` is `currentView.awaitingReply || (currentView.turn?.active ?? false)` (~line 334) — true optimistically between send and the first response, and authoritatively per the server `TurnState`. `hasContent` is `composer.trim().length > 0 || attachments.some((a) => a.status === 'ready')`, where both `composer` and `attachments` are the **active conversation's** draft — so the Send/Stop matrix answers for the conversation on screen, and a draft parked in another one cannot suppress this one's stop button.

Key invariant: because the stop button only appears when `!hasContent`, typing a draft *while a turn runs* swaps the red stop button back to the amber send button — so a mid-turn submit parks/queues the draft instead of cancelling the turn (cancel is then only reachable by typing `/stop` or clearing the draft). The two branches use distinct React `key`s (`composer-stop` / `composer-send`) and `handleStop` calls `e.preventDefault()`: clicking stop flips `busy` false synchronously mid-click, which would otherwise re-type the same DOM node into the submit button and let the browser run its default submit on it — sending the draft. The distinct keys plus the `preventDefault` both block that. The stop button is `type="button"`; only the send button is `type="submit"`.

### What a submit decides (send vs. queue)

`handleSend` is the single submit handler for both Enter and the send button. It does **not** early-out on `busy`. After bailing if any attachment is still uploading, it builds the `WireAttachment[]` from `ready` attachments and calls `decideComposerAction`:

- `!hasContent` → `noop`.
- `/stop` typed → `stop` (bypasses busy/paused and pending questions — this is what abandons a live ask), routed to `sendText('/stop')`.
- A pending question, a busy turn or a paused queue → `park`. Text, commands and ready attachments enter the same session queue. Submit and Cancel ask on the card resolve the question.
- Otherwise → `direct` via `sendText(composer, wire)`.

`/stop` detection is `isStopCommand`: trimmed text starting with `/` whose first token (split on whitespace or `@`) lowercases to `stop`.

**The dispatch has to succeed before the draft is ended.** `sendText` now returns a boolean and bails on no session, no socket, or a connection that is not up; `handleSend` returns early on `false`, before `inputHistory.commit` and before the discard. That gate is the only one on the keyboard path — `Enter` submits through `form.requestSubmit()`, which ignores the send button's `disabled` — so without it a press at `/chat`, or one during a reconnect, cleared the composer and sent nothing. Parking is local and always succeeds. Once the dispatch is through, the submitted line is recorded in the input ring (`inputHistory.commit` — send, park, or a typed `/stop` all count), the **active conversation's** draft is discarded through `draftApi.discard(draftKey)` (text, staged files, and their `previewUrl` object URLs, which the store revokes), and the slash-hint popup is closed. Other conversations' drafts are untouched: `draftKey` is the render's, the same conversation `sendText` posted to, never re-read from a live ref — a send racing a switch would otherwise wipe the *destination* conversation's untouched draft.

`sendText` (~line 1394) routes non-stop sends through `sendToSession`, which appends an optimistic `pending: true` user row, sets `awaitingReply: true`, bumps the per-session turn token, and emits a WS message frame keyed by a fresh `clientMsgId` (same UUID dedups the frame and reconciles the optimistic row against the inbound echo). `/stop` is special-cased entirely client-side: it collapses the live work block to "Cancelled", keeps any partial reply as its own bubble, marks the session stopped (`stoppedSessionsRef`), pauses the interjection queue if items are parked, and sends the `/stop` frame — the server's later `TurnState`/notice frames reconcile idempotently. Both paths require `status.state === 'connected'`; a disconnected `sendToSession` returns false and leaves the item queued.

### The draft belongs to the conversation

What the composer is holding — the typed text **and** the staged file strip — is
per conversation, one record per session id in
`app/web/src/pages/chat/draftStore.tsx`. Switch conversations and you get back
exactly what you left in this one; the conversation you came from keeps its own.
Before this, a single tab-global `composer` string and a single `attachments`
array served every conversation, so a half-written message followed you into the
next chat and a staged screenshot could be posted into a thread it was never
meant for.

**Exactly two things end a draft: sending it, and the conversation being hidden.**
Everything else is a checkpoint and the draft comes back — switching
conversations, an LRU eviction of the transcript behind it (§ Bounded
per-session view cache), archiving, and a trip to an admin route. That last one
is why `DraftProvider` is mounted in `main.tsx` above `<HashRouter>`, next to
`QueueProvider`, rather than living in `ChatPage` state: `/chat` and `/logs` are
sibling routes, so the always-mounted icon rail unmounts `ChatPage` on every
glance at the log, and component state would drop every draft in every
conversation. Hiding discards through `draftApi.discard`, called at both hide
sites (the local `DELETE` and the cross-tab `session_updated{hidden:true}`) and
deliberately **not** inside `releaseSessionView` — the LRU calls that too, and
evicting a transcript is not a decision to throw away unsent text.

Text and files are **one record**, not two maps. A submit posts both into the
conversation they were typed in, so a strip that could drift away from its text
would post one conversation's screenshot under another's words.

`patchDraft` is the whole map algebra and is unit-tested apart from React
(`app/web/src/pages/chat/draftStore.test.ts`). Three rules it enforces:

- **A draft that empties out is deleted**, so the map holds exactly the
  conversations with unsent content and needs no cap. "Empty" is *not* trimmed —
  the map is what the textarea renders, so treating whitespace as empty would
  delete the bucket mid-keystroke and swallow the spaces as they were typed.
  `hasContent` does the trimming instead.
- **A late upload cannot resurrect a draft.** A settle landing on a key that is
  gone (its draft sent, or its conversation hidden, while the blob was
  uploading) returns the same map, rather than minting a bucket no screen can
  reach.
- **Every other conversation stays reference-identical**, which is the reported
  bug expressed as data.

**The conversation-less `/chat` surface gets its own bucket** (`NO_SESSION_DRAFT_KEY`,
the empty string — a matched `/chat/:sessionId` segment can never be empty). That
route is real and its composer is fully typeable, and the window is not a
flicker: the rail's own Chat link lands there, so does hiding the last
conversation, and the bootstrap is one-shot so nothing redirects back. On
arriving in a conversation that has nothing typed of its own, that draft is
**adopted** into it — the bootstrap redirect lands under the user's fingers. If
the arriving conversation does have a draft, the adoption is refused and the
no-session draft stays put, to be found again at `/chat`. Nothing is destroyed
by adoption.

**Staged files.** `uploadAttachment` takes the conversation as a *parameter*, not
something read back when the upload lands: a switch during a big upload must
still settle the chip it created, or that conversation is left with a pick stuck
on `uploading`, which its send gate never clears — a permanently dead composer.

The key is a *hint*, though, not the pick's identity — `holderOf` resolves the
conversation that actually holds a `localId` (a uuid, so it cannot collide).
Adoption is why: it re-keys a whole record, in-flight uploads included, so a pick
staged at `/chat` and adopted into a conversation mid-upload would otherwise
settle against a key nothing holds and hang on `uploading` forever — exactly the
dead composer the parameter exists to prevent. A `localId` that is nowhere is
genuinely gone (sent, or its conversation hidden) and is never resurrected.
Preview object URLs are revoked by the store, in the two places a pick stops
being reachable (`drop` and `discard`), outside the state updater so a
double-invoked updater cannot kill a live `<img>`.

**Persisted to `localStorage`** under `baybo.draft.<sessionId>`, one row per
conversation, beside `baybo.queue.<sessionId>` and `baybo.outbox.<sessionId>` —
so a reload, a crash, or taking the PWA's update offer gives the draft back.
`loadDrafts()` runs in the `useState` initialiser, before the first render, so a
restored conversation paints its draft instead of flashing an empty box.

What crosses a reload is the text plus the picks that **already reached the blob
store**. A `ready` pick is a `blobId` and the bytes are the gateway's, so the
chip rebuilds and the send still works — this is the same bargain the
interjection queue strikes for parked messages. A pick still `uploading` or in
`error` is alive only as a local `File` and an object URL, both of which die with
the document; those are dropped on load rather than restored as chips that can
never finish, which would wedge the send gate on a permanently-`uploading`
attachment. iOS keeps even those, by hard-linking the picks' bytes into the draft
directory ([app/ios/docs/attachments.md](../app/ios/docs/attachments.md) §
Leaving is not discarding); the browser has no equivalent.

A restored pick has no `previewUrl` — an object URL belongs to the document that
minted it — so the composer re-fetches the blob (bearer-gated, which is why an
`<img src>` cannot) and hands a fresh URL back through `draftApi.restorePreview`,
putting the strip back as it was rather than degrading a screenshot into a
filename. Only the conversation on screen is rehydrated, so opening the tab does
not pull down blobs for drafts nobody is looking at; a failed fetch leaves the
chip under its filename and still sends.

Writes are **debounced** (`DRAFT_PERSIST_DEBOUNCE_MS`, 400ms), because this is
per-keystroke state where the queue's per-mutation precedent is not — a pasted
wall of text would otherwise be re-serialised on every character. Every exit the
tab can see coming flushes instead of waiting: `pagehide`, `visibilitychange` to
hidden (on mobile the last callback before a discard), and unmount. An emptied or
discarded draft **removes** its row rather than storing a husk.

**Terminal events write through, they do not wait on the timer.** `discard` and
`adopt` persist immediately, because the queue writes `baybo.queue.<id>`
*synchronously* — so between Enter and the timer there was a window where the
queue row and the draft row both held the same message, and an ungraceful exit
inside it (a renderer OOM, a `kill -9`) restored a draft the user had already
sent, to be sent a second time. The write-through lives inside `apply`, after its
`next === draftsRef.current` early-out: `discardDraft` returns the same map when
the key is absent, and removing a row on that would delete what a sibling tab
wrote for a conversation this one never typed in.

**The `/chat` bucket is the one draft that does not persist.** It exists to carry
what you typed into the conversation you are about to land in — a hand-off inside
one visit. A stored copy outlives the visit, and the next load's bootstrap
redirect would hand a sentence typed days ago to whichever unrelated conversation
resolved first and happened to be empty.

The `storage` event is deliberately **not** listened to. A queue is shared intent
and converges across tabs; a draft is what *this* tab's textarea is showing, and
adopting a sibling tab's keystrokes would rewrite the box under someone's hands.
Two tabs drafting the same conversation each keep their own, and the last one to
write is what a later reload finds. One corrupt row costs only its own
conversation — the JSON parse is per row, not around the sweep.

One consequence worth knowing: a conversation switch driven by a **frame** (a
sibling tab hiding the conversation you are in) now changes the textarea's
`value` under a live IME composition, which a switch never did before. The
user-driven path is safe — clicking a sidebar row blurs the box and ends the
composition first.

### Enter to send, Shift+Enter newline, textarea auto-grow

`handleComposerKey` (~line 1741): a bare **Enter** (no Shift) calls `e.preventDefault()` and, if the trimmed draft is non-empty or any attachment is `ready`, calls `form.requestSubmit()` — firing `handleSend`, which decides send vs. park. **Shift+Enter** falls through to the textarea default and inserts a newline. Tab/Arrow keys feed slash-completion and input-history (separate section); Tab never moves focus out of the composer.

The textarea is `rows={1}` and auto-grows in a `useLayoutEffect` keyed on `composer` (~line 1222): it resets `height` to `auto`, then sets it to `min(scrollHeight, 200)` px — single-line when idle, growing to a 200px cap for multi-paragraph drafts, then internal scroll. The placeholder reads `Message Baybo…  (Shift+Enter for newline)` when connected, else `Waiting for connection…`.

The textarea's third event is `onPaste` → `handleComposerPaste`, which turns a pasted image or file into a staged attachment; it lives with the rest of the attachment plumbing below (§ Attachments).

### Attachments: upload, previews, removal

The attach button (`RiAttachmentLine`, ~line 2460) clicks a hidden `<input type="file" multiple>` (`fileInputRef`). It is disabled on `!canAttach` — no admin token, or the WS is not connected — the same predicate the paste handler below gates on, extracted so the two cannot drift.

`handleFilePick` (~line 1692) iterates the picked `File`s, calls `uploadAttachment` per file, then resets `e.target.value = ''` so re-picking the same file still fires `change`.

**Paste is a second ingest into the same pipeline.** `handleComposerPaste` (`onPaste` on the textarea) hands `e.clipboardData` to the pure `clipboardAttachments` and uploads whatever comes back — a copied screenshot, an image copied off a web page, a file copied in Finder. Three rules, all of them in the pure function so they are unit-tested (`app/web/src/pages/composerPaste.test.ts`) without a real `DataTransfer`:

- **Real text always wins.** A rich-text range copied out of Safari, Excel or Numbers carries a bitmap of the selection *alongside* the text, so keying on "the clipboard has a file" alone would swallow the paste the user meant and attach a picture of it instead. A non-empty `text/plain` means the paste falls through untouched.
- **`preventDefault()` only when a file was actually taken.** Calling it unconditionally breaks ordinary text paste into the composer.
- **A nameless blob gets a synthetic name** (`pastedFilename` → `pasted-image.png`, `pasted-image-2.png`, …, extension from the mime subtype). `filename` is what the chip shows and what rides `WireAttachment` to the agent, and the gateway heals a *blank* one to absent, which renders a titleless card.

Nothing else changes: `uploadAttachment` already derives the mime, the `previewUrl` thumbnail and the send gate.

The two clients' caps differ legitimately — iOS bounds its strip at `ChatStore.maxStagedAttachments` (10, with a notice), web bounds nothing client-side, and the per-message cap (`MAX_MESSAGE_BATCH_ATTACHMENTS`) is the gateway's. The affordance differs on purpose too. iOS gets an explicit **Paste** row in the composer's `+` panel, which works for every clipboard shape, plus a responder-chain hook so long-press → Paste on the field works for an **image-only** clipboard — a SwiftUI `TextField` ignores an image paste outright, and once the board also carries text the field wins the paste and no ancestor can outrank it. See [app/ios/docs/attachments.md](../app/ios/docs/attachments.md) § Paste is a third source. Web has no such split: the browser hands the whole clipboard to one handler, which is why the text-wins rule above is a decision the web code gets to make and iOS's field makes for it. What the two owe each other is the produced `WireAttachment`, not the gesture.

`uploadAttachment(key, file)` immediately stages a `PendingAttachment` (`status: 'uploading'`) into `key`'s draft with a fresh `localId` (`crypto.randomUUID()`). For `image/*` mimes it sets `previewUrl = URL.createObjectURL(file)` for an instant local thumbnail (no upload round-trip). It then `POST`s the raw file body to `${baseUrl}/v1/blobs` with headers `Authorization: Bearer <adminToken>` and `content-type: <mime>` (the admin listener resolves the bearer to `AuthedClient::Web`, bypassing pairing). On success it settles the chip to `{ status: 'ready', blobId }`; on any failure to `{ status: 'error' }` — both against the `key` it was handed, never the conversation that happens to be on screen when the upload lands. Mime defaults to `application/octet-stream` when the file reports none.

`PendingAttachment` (`chat/draftStore.tsx`) fields: `localId`, `filename`, `mime`, `size`, `previewUrl?` (images only), plus a `status`/`blobId` **union** — `{ status: 'uploading' | 'error' }` or `{ status: 'ready'; blobId: string }`, so a ready pick without a blob has no spelling and `handleSend` needs no cast. `attachmentKind(mime)` (~line 251) maps the mime to the wire `kind`: `image/*` → `image`, `audio/*` → `audio`, else `file`. On send, `handleSend` keeps only `ready` attachments and builds `WireAttachment { kind, blob_id, mime_type, size, filename }` (shape in `app/web/src/api/chatWs.ts` ~line 20).

Composer chip rendering (~line 2379): attachments with a `previewUrl` render as a 14×14 (`h-14 w-14`) `object-cover` image thumbnail (dimmed at 40% on `error`, with a spinner overlay while `uploading`); all others render as a named chip whose leading icon is a spinner (`uploading`), an X (`error`, error-tinted), or `RiAttachmentLine` (`ready`). Each carries a small remove button. `removeAttachment` delegates to `draftApi.drop(draftKey, localId)`, which filters the pick out of *this* conversation's draft and revokes its `previewUrl`.

Note: in-thread attachment thumbnails are a *separate* concern from composer previews. Sent/received image attachments render via `AttachmentImage` (`app/web/src/pages/chat/AttachmentImage.tsx`), which fetches `GET /v1/blobs/<blobId>` with the admin bearer (an `<img>` tag can't send the auth header), turns the blob into an object URL, and shows a spinner while loading / a named placeholder chip on fetch failure. It re-fetches when `adminToken` lands and revokes the object URL on unmount. The thumbnail itself is a **button** — see the image viewer below.

Non-image attachments render as named download chips. Pressing one calls the shared authenticated `downloadBlob` path (`app/web/src/api/blobs.ts`), which fetches `GET /v1/blobs/<blobId>` with the admin bearer, creates a short-lived object URL, and triggers a browser download under the attachment filename. A direct `<a href="/v1/blobs/…">` cannot be used because it would omit the bearer and download a 401 response instead of the file.

### Per-session model picker

When a session is open and `models.length > 1`, the footer renders `ModelPicker` (~line 2471, component ~line 4635) just left of the send button. The model list and the global default name come from `GET /v1/llm/models`, fetched once on mount into `models` / `defaultModelName` (~line 601). The picker is hidden entirely when one or zero switchable models exist.

The button label shows the active pin: `current` (the session's `last_llm`) if set, else `Default · <defaultName>` (or just `Default`). The dropdown (opens upward, `bottom-full`) lists a `Default · <defaultName>` row (falling back to `Default (default-llm)` when no default name is known) plus one row per model showing `name` over `provider · model`, with a brand check on the selected row. It dismisses on outside `mousedown` or Escape.

`handleSelectModel` (~line 2097) `PUT`s `/v1/chat/sessions/{session_id}/model` with body `{ llm: name }` (`name === null` clears the pin back to `default-llm`). The PUT is authoritative: the response's `last_llm` echo drives the local update (`views[sessionId].model = data.last_llm ?? null`), and a live actor, if any, is re-pinned server-side to take effect on the session's **next** turn. A successful switch is silent; only a failure appends an error notice to the transcript. `ModelPicker.pick` short-circuits re-selecting the current pin (no round-trip) and shows a spinner on the trigger while the `onSelect` promise is in flight.

The pinned model survives reloads because it is a flat session column: `currentView.model` is seeded from the history-load response's `last_llm` (~line 1029) and the picker reads `current={currentView.model}`. `ModelOption` (~line 154) is `{ name, provider, model, isDefault }`.

## Slash commands & input history

The chat composer (`app/web/src/pages/ChatPage.tsx`) carries two keyboard affordances ported from the TUI (`crates/tui/src/app.rs`): a `/`-prefixed slash-command autocomplete popup and a shell-style Up/Down input-history ring. Both are wired into the single `<textarea>` composer via `handleComposerKey` (`onKeyDown`) and `handleComposerChange` (`onChange`). The **draft** that textarea shows is per conversation (see § The draft belongs to the conversation); the **ring** is deliberately not. It stays tab-global under one `baybo.inputHistory` key because it mirrors the single TUI ring: Up recalls the last thing you submitted in this browser whichever conversation you are in. What changed with per-conversation drafts is that the ring's *cursor* is reset on a session switch (`ChatPage.tsx`, the `[sessionId]` effect) — left mid-walk in one conversation, a Down in the next would otherwise write the first one's next entry into a draft that now sticks. And `recallPrev(composer.length === 0)` reads *this* conversation's draft, so a draft typed here blocks Up even if the one you came from was empty.

### Slash-command autocomplete popup

Typing a `/` as the first character of the draft opens a popup floating directly above the input box listing the matching slash commands; each row shows `/name` in bold plus its description. User-facing behavior:

- **Prefix filter.** The popup shows every command whose name starts (case-insensitively) with the token typed after the `/`, up to the first whitespace. An empty token (just `/`) lists all commands. Computed in `filteredSlash` (~`app/web/src/pages/ChatPage.tsx:1715`): `composer.slice(1).split(/\s/)[0]` lower-cased, then `slashCommands.filter(s => query.length === 0 || s.command.toLowerCase().startsWith(query))`. Mirrors the TUI's `completion_candidates`.
- **Highlight + Up/Down wrap nav.** One row is highlighted (`selectedSlash` state). While the popup is open, `ArrowUp`/`ArrowDown` move the highlight and **wrap** at the ends (`i <= 0 ? len-1 : i-1` and `(i+1) % len`), with `preventDefault` so the arrows do not move the caret and do not fall through to the history ring (the popup nav is checked before the ring). Hovering a row with the mouse also sets the highlight (`onMouseEnter`).
- **Tab / click to accept.** `Tab` (unshifted) accepts the highlighted candidate via `completeSlash(Math.min(selectedSlash, filteredSlash.length - 1))`; clicking a row accepts that row. Acceptance runs `applySlashCompletion` (~`:282`), which replaces the leading `/command` token (everything up to the first whitespace) with `/name ` (trailing space included) **preserving any trailing args** after the command, and lands the caret at offset `name.length + 2` — just after the inserted `/name ` (the `+2` covers the leading `/` and the trailing space). The popup then closes and `selectedSlash` resets to 0. Port of the TUI's `completion_accept`.
- **Enter still SENDS, never accepts.** Unshifted `Enter` always submits the form (`form.requestSubmit()`), even with the popup open and a candidate highlighted — it does not accept the completion. So a fully-typed `/stop` or `/clear` sends on Enter without a detour through Tab. (`Shift+Enter` inserts a newline.)
- **Tab never moves focus.** `Tab` is `preventDefault`-ed unconditionally in the composer, so it never tab-jumps focus to the footer buttons (attach/model/send); with no popup open it is simply swallowed.
- **Caret-aware (closes on args).** The popup is open only while the caret is still on the `/command` token; the moment the caret moves past the first whitespace into the arguments it closes (pure `caretOnSlashToken`, ~`:296`). So while editing args, `Tab` stops re-completing and `↑`/`↓` revert to the history ring — the web port of the TUI's `cursor > prefix_end` guard. The check re-runs on every edit and caret move (`onChange` + `onSelect`), so moving the caret back onto the token reopens it.

Implementation notes:
- Candidate list source: `slashCommands` state, fetched once on mount from the session-bootstrap manifest (`setSlashCommands(manifest?.items ?? [])`, ~`:620`), each item `{ command, description }`.
- `showSlashHints` (recomputed by `refreshSlashHints` on both `onChange` and `onSelect` as `slashCommands.length > 0 && caretOnSlashToken(value, caret)`) gates `filteredSlash`; the popup JSX renders only when `filteredSlash.length > 0` (~`:2351`). Editing always resets `selectedSlash` to 0 (a refiltered list invalidates the old index). `setShowSlashHints` is a no-op when the boolean is unchanged, so the `onSelect` caret tracking only re-renders on an actual open/close transition.
- Popup buttons use `onMouseDown={e => e.preventDefault()}` to keep focus in the textarea so the post-completion caret placement lands the user back in the box ready to type args.
- `completeSlash` short-circuits if the replacement equals the current text, to avoid stranding `pendingCaret` on a bailed-out render (see caret note below).
- The popup is anchored to the composer pill (`absolute bottom-full`), not the form, so the interjection queue panel sitting above the pill cannot push it up.

### Input-history ring (Up/Down recall)

With an empty (or already-recalled) composer, pressing Up walks back through previously submitted messages and Down walks forward toward the empty draft — a shell-style ring. Logic lives in pure helpers in `app/web/src/pages/chat/inputHistory.ts` (a faithful port of the TUI's `remember` / `history_prev` / `history_next`), wrapped by the `useInputHistory()` hook; pinned by `app/web/src/pages/chat/inputHistory.test.ts`.

User-facing behavior:
- **Up recalls older, Down recalls newer.** From an empty composer, Up jumps to the newest submitted entry, then each further Up steps to older entries and **clamps** at the oldest (`Math.max(0, cursor - 1)`). Down steps back toward newer entries; stepping past the newest entry drops back to the **empty draft** (`text: ''`, `cursor: null`).
- **Enter-only-from-empty.** History is entered only from an empty composer (or while already navigating). From a **non-empty fresh draft**, Up is a no-op (`cursor === null && !composerEmpty` returns `text: null`) so an in-progress draft is never clobbered. Once navigating (cursor set), further Up keeps walking regardless of the recalled text's emptiness (`composerEmpty` is irrelevant mid-navigation).
- **Caret-to-end on recall.** A recall replaces the whole composer and parks the caret at the end of the recalled text (`pendingCaret.current = text.length`).
- **Caret-move / edit exits history mode.** Any composer edit (`handleComposerChange`) calls `inputHistory.reset()`, and any non-recall caret move — `ArrowLeft`/`ArrowRight`/`Home`/`End`, or a modified arrow — also resets the cursor, matching the TUI's reset-on-every-non-history-action so a later Down cannot jump to a stale entry. A mouse click in the textarea (`onMouseDown`) resets too.
- **Multi-line drafts keep native cursor movement.** Bare Up only walks history when the caret is on the first visual line (no `\n` before the caret); bare Down only when the caret is on the last line (no `\n` after it). Otherwise the arrow falls through to the browser's native cursor movement. A no-op recall (empty ring, or non-empty fresh draft) also falls through to the default.
- **IME guard.** While an IME composition is active (`e.nativeEvent.isComposing`), the handler returns early — ahead of Enter, Tab, slash-nav, and the ring — so Up/Down navigate the IME candidate list and the Enter that commits a CJK candidate does not submit the half-composed draft.
- **Commit on submit.** Every submit records the line — direct send, queue park, or a typed `/stop` all count (`inputHistory.commit(composer)` in `handleSend`, ~`:1498`). `commit` trims, drops empties, and resets navigation.

Implementation notes:
- **One global localStorage ring.** Key `baybo.inputHistory` (`HISTORY_KEY`), a JSON string array, loaded once lazily and persisted on change. Up recalls the last thing submitted in this browser regardless of which conversation is open — a single ring like the TUI's, surviving reload the way the TUI ring survives a restart.
- **Cap 500, consecutive-dedup.** `HISTORY_CAP = 500`; `appendHistory` trims the line, **rejects empty/whitespace-only**, drops a **consecutive** duplicate of the newest entry (a non-adjacent repeat is kept), and slices to the most recent 500. It returns the same array reference when nothing changed, so the caller skips the persist write. Persistence is best-effort (a full/blocked store silently degrades to session-only).
- **No re-renders from navigation.** `useInputHistory` keeps both `entries` and the navigation `cursor` in refs, so walking history and recording sends never re-render `ChatPage` — only the caller's `setComposer` does. `historyPrev`/`historyNext` return a `HistoryNav { cursor, text }` where `text === null` means leave the composer untouched and any string (including `''`) is the new value.
- **Caret placement.** Programmatic composer replaces (history recall and slash completion alike) set `pendingCaret.current`; a `useLayoutEffect` keyed on `composer` then focuses the textarea and `setSelectionRange`s to that offset (clamped to the current value length). The recall helper skips the `setComposer` when the recalled text already equals the composer (e.g. re-pressing Up at the oldest entry) so a bailed-out render cannot strand `pendingCaret`.

## Interjection queue

A per-session queue of operator messages parked above the composer while a turn is in flight (or while the session is paused after a `/stop` / error). Parked messages fire one-per-turn-completion (auto-fire), on demand (per-row send), or in bulk (the banner). The feature is entirely client-side except for the batch wire frame; queues persist to `localStorage` so a reload keeps them. Sources: `app/web/src/pages/chat/queueStore.tsx` (state + persistence), `app/web/src/pages/chat/QueuePanel.tsx` (panel UI), `app/web/src/pages/ChatPage.tsx` (composer routing, auto-fire pipeline, deferred-thread rendering), `app/web/src/pages/chat/SessionSidebar.tsx` (badge).

### Park vs direct-send vs defer-to-thread

A composer submit routes through `decideComposerAction({ hasContent, isStop, hasPendingQuestion, busy, paused })` (`ChatPage.tsx`), which returns one of `'noop' | 'stop' | 'direct' | 'park'`:

- **`direct`** — only when `!busy && !paused && !hasPendingQuestion`. The message starts a turn immediately via `sendText`. The rule is intentionally independent of how many items are already queued: an idle, unpaused send always goes direct, so a non-empty queue can never stall the composer (the started turn's completion auto-drains the queue).
- **`park`** — while a question is pending, a turn is in flight (`busy`), or the pipeline is paused after a `/stop`/error (`pauseReason !== null`). The message is appended to the session's parked `items` (`queue.enqueue`) and shown in the panel; it is *not* sent yet.
- **`stop`** — a typed `/stop` (per `isStopCommand`) always bypasses, even busy/paused.
- **`noop`** — empty draft with no ready attachment.

`busy` is `awaitingReply || turn.active`. The send button's tooltip flips to `"Queue message (Enter)"` for messages whenever `hasPendingQuestion || busy || pauseReason !== null`, otherwise `"Send (Enter)"` (`ChatPage.tsx` ~2502). Enter submits whether idle or busy — `handleSend` decides; there is no busy early-out. Attachments still uploading block the submit entirely so an in-flight file is never silently dropped.

**Defer-to-thread** is a third disposition reached only via the per-row send button (`fireQueuedItem`), not the composer. If the agent is streaming its *final reply* (`streamingAnswerRef` has the session — set on `answer_delta`, cleared at turn start/end, on any non-answer progress frame, and on `/stop`), there are no tool boundaries left to interject at, so firing the item now would race the turn's end (double-fire) or split the streaming answer into two bubbles. Instead the item is moved to the session's `deferred` list (`queue.deferItem`): it leaves the panel and renders as a dimmed `pending` user bubble pinned *below* the agent's output (`ChatPage.tsx` ~2278, `queue.deferred.map`), never woven into the transcript array. It dispatches when the turn completes (see auto-fire) or, if the turn ends without a normal reply, is moved back to the parked queue.

### Auto-fire on turn completion (turn-dedup)

`drainQueueOnFrame` (`ChatPage.tsx`), kept current in `queueFrameRef` and invoked from the WS `onFrame` closure after every frame, drains the queue on a **live normal completion**: an assistant `message` frame (`role !== 'user'`) for a session whose turn this page-load armed.

Turn-dedup uses two ref-backed maps, `turnTokenRef` and `firedForTurnRef`, both keyed by session id:

- The token is bumped only on a **live** turn start — a user send into the session (`sendToSession` / `sendBatchToSession`) or a live `turn_state{active:true}` frame — and `firedForTurnRef` is cleared on each bump.
- A session with **no token entry** has had no live turn this page-load, so sync redeliveries applied on reload never spuriously drain the queue.
- On a qualifying `message` frame the drain fires **at most once per token** (`firedForTurnRef.get(sid) !== token` gate, then `.set(sid, token)`), then sends the top parked item and removes it (`store.removeItem`). Parked items thus fire **one-per-completion**.

Guards: a `/stop`'d session (`stoppedSessionsRef`) salvages its partial reply as an assistant `message` — that is **not** a normal completion and must never drain (early `return`). A paused queue (`pauseReason !== null`) never auto-fires. If the WS rejected the send (`sendToSession` returned false, disconnected) the fired mark is rolled back so a later frame can retry.

Deferred items take precedence over parked items in the same drain: when `deferred.length > 0`, *all* deferred messages dispatch together (see batch send) and the parked items keep waiting; the parked `items[0]` only fires when `deferred` is empty. Both share the single token gate, so a completion fires exactly one of the two paths.

### Manual per-item fire

Each queued row has a send-icon button (`QueuedRow` in `QueuePanel.tsx` → `onFire` → `fireQueuedItem`). It jumps the queue: mid-tool-work it lands as an interjection (a new turn-extending user send via `sendToSession(..., { foreground: true })` with the open work block relabelled `Worked Xs` but kept expanded — see `settleActiveWork`); idle it starts a turn; mid-final-reply it defers to the thread instead (above). The item is removed from the panel only after the WS accepts it. `fireQueuedItem` preserves any `pauseReason` (unlike the banner's resume, which clears it).

### Reorder (drag), edit, delete

The panel (`QueuePanel.tsx`) renders parked `items` as a FIFO list — newest at the bottom, top item ("next") fires first — inside a `@dnd-kit` `DndContext`/`SortableContext` (vertical-axis + parent-element restricted; `PointerSensor` 4px activation, `KeyboardSensor`). Drag the 6-dot handle to reorder; `handleDragEnd` calls `reorder(arrayMove(...).map(i => i.id))`, which `queueStore.reorder` applies by reindexing `items` against the given id order (ids not found are dropped). Drag is disabled on a row while it is being edited.

Each row also has:
- **Edit** (pencil) — opens an inline `textarea` (Enter saves, Shift+Enter newline, Esc cancels). `editItem` updates only the text; a save is refused if it would leave the row fully empty (blank text *and* no attachments), so a row never collapses to nothing.
- **Delete** (trash) — `removeItem` drops the row from `items`.

Row action buttons `stopPropagation` on pointer-down so a click can't start a drag. A "scroll for more" hint appears while the (max-height `56`) list overflows and isn't scrolled to the bottom.

### Pause banner after /stop or error, and resume

When a turn the queue was waiting on is cancelled or fails, the pipeline pauses and a pinned banner (`CancelledBanner` in `QueuePanel.tsx`) appears above the list. `pauseReason` is set to:

- **`'cancelled'`** — on a typed/clicked `/stop` (`sendText` sets it synchronously *before any frame* when `items` is non-empty, after `restoreDeferred` so deferred items are folded back first), and on a broadcast `/stop` cancellation notice (`isStopCancellationNotice`, the `STOP_CANCELLED_NOTICE_MARKER` substring) in `drainQueueOnFrame`.
- **`'error'`** — on a terminal (`!transient`) `notice` with `level === 'error'`.

The banner copy is `"Turn cancelled — send the remaining queued messages?"` / `"Turn failed — …?"` with a coral/`warn` vs `err` tone. Its **Send remaining** button calls `resumeQueue`: it clears the pause and fires the top item now (`sendToSession(..., { foreground: true })`, then `popTop`), after which the one-per-completion pipeline resumes for the rest. `clearPause` then `popTop` compose in one React tick because the store updates its ref synchronously (`apply` writes `queuesRef.current` before `setQueues`).

Invariant: a `pauseReason` is meaningless once `items` is empty (nothing to resume, and a stale pause would silently force-park the next message and gate off auto-fire). `normalize` collapses `pauseReason → null` on every mutation whenever `items.length === 0`, so no drain path can leave a session stuck-paused with zero items.

### Sidebar queue badge

`SessionSidebar.tsx` shows a per-session count badge (stack icon + number, `99+` cap) on **every** row including the active one (`queueCount > 0`). The count comes from `useQueueCounts()` (`queueStore.tsx`), a reactive `Map<sessionId, count>` where `count = items.length + deferred.length` — so both parked and still-pending deferred messages contribute. It reads the shared queue store directly, independent of any WS subscription.

### Multi-session queues

Queues are keyed by session id and live in one shared store (`QueueProvider`), so messages can be parked/fired into **any** tracked session, not only the one on screen. `sendToSession` / `sendBatchToSession` and the whole auto-fire pipeline are session-agnostic; `drainQueueOnFrame` keys every decision off `frame.session_id`. A background session's turn completing drains *its* queue. `useSessionQueue(sessionId)` is the reactive per-session view (panel, composer decision, badge); `useQueueStore()` is the imperative handle captured in `queueStoreRef` for the captured-once WS `onFrame` closure (live ref reads, never re-renders on queue change).

### Atomic batch send ("send all waiting at once")

When a turn completes with **2 or more** deferred messages, they go out as **one batch frame** rather than racing the per-message intake, so the server coalesces them into a single merged turn (one reply) while keeping each as its own transcript row. In `drainQueueOnFrame`, `canBatch = sendable.length >= 2 && sendable.every(i => !isSlashText(i.text))` — a slash command is a hard server-side coalescing barrier, so any deferred slash item (or a lone item) falls back to individual `sendToSession` calls. The batch path calls `sendBatchToSession` → `chatWs.sendMessages(sessionId, [...])`, which emits a single `kind: 'messages'` WS frame carrying every message (each with its own `platform_msg_id` for optimistic-row reconciliation + dedup). On the backend this maps to `RouterInbound::Batch → UserInputBatch → handle_merged_user_turn` (one coalesced turn). Content-less junk in `deferred` (only possible from an out-of-band `localStorage` write — the composer/edit paths refuse blank items) is filtered out first so it can't wedge the queue or skew the batch threshold. The batch optimistically appends N pending user rows + one turn-arm, mirroring `sendToSession`'s bookkeeping; a disconnected send rolls back the fired mark and leaves items deferred for retry.

If `turn_state{active:false}` arrives and the `message` branch did **not** dispatch the deferred items this turn (a blank/tool-only/errored/cancelled turn emits no assistant `message`), the still-pending deferred items are moved back to the parked queue (`restoreDeferred`) — visible/editable and drained on the next completion — rather than stranded as read-only thread bubbles. Restoring (not sending) here also ensures a turn ended via `/stop`/error can't auto-fire a deferred item ahead of the pause-setting notice.

### localStorage persistence (two-context store, blob refs)

Each session's queue persists under the key `baybo.queue.<sessionId>` (`QUEUE_KEY_PREFIX = 'baybo.queue.'`) as a JSON `SessionQueue` `{ items, deferred, pauseReason }`. `writeQueue` removes the key entirely when the queue is fully empty (`items` + `deferred` empty and `pauseReason === null`). On load, `loadAllQueues` scans every `baybo.queue.*` key; `readQueue` validates via `isValidQueue` (rejecting malformed blobs to an empty queue) and tolerates a **missing `deferred`** field (coerced to `[]`) so a queue persisted before that field existed still loads. A `storage` event listener ingests writes from **other tabs** of the same origin (the event never fires in the writer tab) to keep sidebars/panels in sync cross-tab.

Attachments persist as **blob refs** (`WireAttachment` = `{ kind, blob_id, mime_type, size, filename }`) — the blob itself stays server-side; previews re-fetch by `blob_id` with the admin bearer (`AttachmentImage` in the panel, since `<img>` can't carry the auth header). So a reload keeps a parked or still-deferred message including its attachments.

**Two-context store** (`queueStore.tsx`): `QueueApiContext` holds the imperative, referentially-stable mutator handle (`enqueue`/`removeItem`/`editItem`/`reorder`/`popTop`/`takeItem`/`deferItem`/`removeDeferred`/`restoreDeferred`/`setPause`/`clearPause` + `queue(sid)` live ref read) and **never** re-renders its consumers on queue change — it's read by the WS `onFrame` closure. `QueueStateContext` holds the reactive `QueueMap` that the panel, composer decision, and sidebar badge subscribe to. `apply()` updates `queuesRef.current` **synchronously** before `setQueues`, so two mutations in the same tick (resume = `clearPause` then `popTop`; auto-fire peek then `popTop`) compose off the first instead of clobbering through a stale render-time ref.

## Thread rendering & turn lifecycle

The transcript is a flat array of `TranscriptRow`s (`app/web/src/pages/ChatPage.tsx`, type at lines 68-128) held per-session in `SessionView.transcript`. The list renders inside a centered `max-w-4xl` reading band (`flex flex-col gap-3 ... mx-auto`, ~line 2247); each row is a `MessageBubble` (line 4043). A `TranscriptRow` is one of: a user/assistant **message bubble**, a `kind === 'work'` **work block**, or a `notice` row — `MessageBubble` dispatches on `row.kind === 'work'` → `WorkBlock`, then `row.notice` → notice card, else a message bubble. Rows are keyed by the server's stable row id where one exists (`m<ordinal>` / `w<ordinal>` / `n<seq>` — the sync/backfill DTO's `id`, doubling as the redelivery dedup key) and by synthetic `stream-…`/`pending-…`/`notice-…` keys for live rows that don't have one yet; a redelivered row reconciles against what's already on screen instead of duplicating it. All source below is `app/web/src/pages/ChatPage.tsx` unless noted.

The row loop itself is `ThreadView` — an exported component, not inline JSX,
because it has a **second reader**: the board's run panel
(`app/web/src/pages/projects/RunTranscriptPanel.tsx`) shows a card's run as the
conversation it was. Its props are therefore a contract, not page-private
state. Four decisions live in that loop — where a compaction divider lands,
that a `/stop` echo is never painted, that adjacent acknowledgements collapse
to one `Stopped` indicator, and where the cancelled-turn mark goes — and a
second reader that re-derived any of them would be the second place deciding
what a transcript looks like. Everything live stays the caller's: `head` takes
the scroll-up affordance and `children` the composer-side chrome (deferred
bubbles, the working indicator, an approval card), so a read-only reader
passes neither. It has to live in `ChatPage.tsx` rather than its own module —
it renders `MessageBubble` / `CompactionDivider` / `StoppedIndicator` /
`CancelledTurnIndicator`, which would make a separate file a circular import.

### Message bubbles: layout, alignment, attachments

`MessageBubble` (line 4043) splits on `row.role === 'user'`. The outer wrapper is `items-end` for user, `items-start` for assistant; the inner column is `w-fit` capped at `max-w-2xl` (user) / `max-w-4xl` (assistant) so bubbles shrink to content. **User bubbles** carry a 2px border, horizontal padding, and a 60%-opacity brand-gold fill (`border-2 border-black px-3 bg-brand/60 shadow-brutal-sm`); **assistant replies are borderless prose** on the canvas with no horizontal padding, so the text sits flush at the band's left edge. User text renders as `font-mono whitespace-pre-wrap` plain text (markdown is deliberately *not* applied to user input so paths/hashes/HTML show verbatim); assistant text renders through `MarkdownBody` (`ReactMarkdown` + `remark-gfm` + `remark-math`/`rehype-katex`, brutalist component overrides in `MARKDOWN_COMPONENTS` ~line 3902, `.chat-prose` class). Markdown is gated on `!isUser && !row.notice && body.length > 0`. See *LaTeX math* below.

Each bubble's timestamp sits at the bottom corner on the side its message is aligned to — an assistant reply's bottom-left (`self-start`), a user message's bottom-right (`self-end`); a notice row keeps `self-start` with the rest of the agent-side content. It is formatted by `formatTimestampShort` (line 3868: `HH:MM` same-day, else `MM-DD HH:MM`) with a full locale tooltip from `formatTimestampTooltip`. `createdAt` is the persisted `session_messages.created_at` for history rows; for live WS frames (the wire shape omits it) it is the receive time, stamped at first delta rather than at the final `Message` so the shown time matches when the bubble appeared.

**Inline attachments** render via `AttachmentList` (line 4008) inside the bubble, above the body: `kind === 'image'` → `AttachmentImage` thumbnail (the blob is fetched with the admin bearer and shown via an object URL, since `<img>` can't carry the auth header — see `app/web/src/pages/chat/AttachmentImage.tsx`), other kinds → a named `RiFileLine` chip. This needs live attachment details (`row.attachments`, present on optimistic sends + WS frames); REST history rows carry only `hasAttachments`, so `body` falls back to a literal `[attachment]` placeholder string when details are empty (line 4089).

**Image viewer**: the thumbnail is capped by **height** (`max-h-48`, 192px) and not by width, so a tall portrait lands ~130px wide inside the 896px band — small enough that it is not the place the image gets looked at. Clicking it opens `ImageLightbox` (`app/web/src/pages/chat/ImageLightbox.tsx`), a `createPortal` full-screen overlay at `z-[60]`:

- **Scale is a multiplier over the FIT size**, so `1` means "fully visible" at any viewport and is the floor — zooming below fit would only reproduce the thumbnail. Ceiling is 8×. The toolbar pill reports the zoom against **natural** pixels (fit width ÷ `naturalWidth`), so `100%` is genuinely 1:1.
- **Wheel** zooms about the cursor, **drag** pans, **two pointers** pinch, **double-click** toggles fit ↔ 1:1 (falling back to 2× when the image is already larger than natural at fit). Keys: `+` / `-` / `0`, `Esc` closes. Toolbar: zoom out · percentage (click = reset) · zoom in · download · close.
- **Chrome never covers the picture.** The overlay is `flex flex-col`: a `shrink-0` bar (filename + `W×H` pill on the left, controls on the right) over a `flex-1 min-h-0` **stage** holding the image. Reserving the bar's height is only half of it — zoom is a **transform**, which enlarges the image visually without touching its layout box, so the stage also carries `overflow-hidden` or a zoomed image paints straight over the bar. Every measurement (fit, zoom anchor, pan clamp) is against the *stage*, not the viewport.
- **Panning is clamped to the image's own edges** — at scale *s* it overhangs the stage by half the excess per axis, and that is exactly how far the translation may go, so the image can never be flung off-screen. The stage's vertical padding is **symmetric** (`py-8 sm:py-14`) for that clamp's sake, not just for looks: the `<img>` centers in the *content* box while the clamp measures the *padding* box (`clientHeight`), so an uneven top/bottom lets the image drift further one way than the other.
- **Only discrete jumps ease.** `View.animate` gates the 120ms transition: buttons, keys and double-click set it, while wheel / pinch / drag clear it. Easing a continuous input both lags the pointer and keeps a fresh compositor animation in flight per event.
- **No `will-change: transform` on the image.** It pins a composited layer that Chrome rasterizes at the *zoomed* size; at the 8× ceiling that layer got large enough to stall the renderer outright. Transform transitions are composited without the hint.
- Two more traps the implementation exists around: React registers `onWheel` **passively**, so the wheel listener is attached natively with `{ passive: false }` or the page scrolls underneath; and a pan that *ends* over the backdrop must not dismiss, so a click only closes when total pointer travel stayed under 4px (the tally restarts on every `pointerdown`, including the backdrop's own).
- It takes the object URL the thumbnail **already** fetched — re-fetching by blob id would re-download and flash a spinner over an image the user is looking at. `AttachmentImage` closes the viewer whenever that URL is about to be revoked (a refetch when the admin token lands, a different blob).

This mirrors the iOS transcript's tap-to-open native viewer (`.attachment-open` → pinch/zoom); before it, web had no way to see an attachment at any size but the thumbnail.

**Copy-to-clipboard**: an assistant reply's timestamp row carries a hover-revealed `CopyButton` (line 4464) to the right of the time, rendered only for `!isUser && !row.streaming && body` (no copy on user bubbles or still-streaming text). It calls `navigator.clipboard.writeText(body)` and swaps `RiClipboardLine`→`RiCheckLine` for 1200 ms. The button is `opacity-0 group-hover:opacity-100`.

### Scroll posture: bottom-pin, backfill, and the "New messages" pill

Two pieces of state drive the thread's scroll behaviour. `pinnedToBottomRef` is set on every scroll event by `handleTranscriptScroll`: true while the user is within 64px of the tail, false while they read scroll-back. `hasNewBelow` raises the floating **New messages** pill (an `RiArrowDownLine` button above the composer) whose `jumpToLatest` smooth-scrolls to `transcriptEndRef` and re-pins. A `useLayoutEffect` (runs before paint, so it reads a fresh `scrollHeight`) reconciles them: pinned ⇒ snap `scrollTop` to the bottom *instantly* (`smooth` would animate through every message on a cold open and jitter under streaming deltas — `jumpToLatest` is the one discrete gesture that keeps `smooth`); not pinned ⇒ raise the pill.

That effect is keyed on the transcript array, which is not the only thing that changes the scroller's height. A `ResizeObserver` on the thread's content box holds the newest edge through growth that lands **after** the commit: an `AttachmentImage` swapping its 96px placeholder for the real bitmap (it fetches the blob itself, so the box has no reserved size), the webfont swap, KaTeX. On a cold open all three resolve after the first paint, which left the reader parked above the newest message with no pill either — `transcriptTailSignature` had not moved, so nothing raised it. A warm reload hid the whole thing, since those bytes are already cached and land before the pin. It re-pins only while `pinnedToBottomRef` is true: growth under a reader in scroll-back must not yank them down, and the browser already holds their position for it. (iOS holds its edge with the same observer on `.chat-log`, added for the same two causes.)

The pill's trigger is the transcript's **tail**, not the transcript array's identity. `transcriptTailSignature` (pure, unit-tested in `pages/transcriptTail.test.ts`) hashes the last row's key, its text length, its step count, plus the things drawn below it (`awaitingReply`, joined `pendingAskIds`, parked-deferred count); the effect only raises the pill when that signature moves. Array identity is *not* the signal because scroll-up pagination rebuilds the array wholesale — `loadOlder` prepends a page and `foldAdjacentWork` returns a fresh array — with a byte-identical tail, so keying on the array made a backfill announce itself as "new messages" the instant the user scrolled up. A streaming answer still moves the tail (the last row's text grows), as does a new step landing in a live work block.

Both scroll consumers share one geometry: the transcript scroller uses `scrollbar-gutter: stable both-edges` (`.chat-scroll-centered`) so its reading band stays centered on the same axis as the composer's, and the composer's fade gradient overhangs that band by 8px (`-inset-x-2`) — a right-aligned user bubble's `shadow-brutal-sm` and its pending/failed badge (`-right-1.5`) hang past the band edge, and a flush gradient let them streak out beside the pill instead of fading with the bubble.

### LaTeX math

Assistant prose renders math, matching the iOS transcript: `remark-math` tokenizes `$…$` / `$$…$$` into math nodes and `rehype-katex` renders them to KaTeX markup, with `katex/dist/katex.min.css` imported in `main.tsx` **before** `index.css` so the `.chat-prose .katex*` overrides win the cascade. KaTeX's fonts are self-hosted and embedded in the binary (see [`webui.md`](webui.md) → *Fonts*), so math renders offline. Both `MarkdownBody` call sites — the answer bubble and a work block's folded `prose` step — get it, since both sit under `.chat-prose`. `trust` stays off, so `\href` / `\includegraphics` are disabled, and a malformed expression renders its own source in place rather than throwing: one bad `$…$` can never blank a message.

Raw `remark-math` is not safe to point at assistant text, which is why every message first passes through `normalizeMath` (`app/web/src/pages/chat/mathDelimiters.ts`, ported verbatim from `app/ios/web/src/mathDelimiters.ts` — the two are separate pnpm projects, so the module is copied, and the header comment says to diff the pair before changing either). Over the non-code parts of the source (fenced blocks and inline spans are masked out first by a linear scan) it:

- **Guards dollars.** `remark-math` has no "a closing `$` is not before a digit" rule, so it pairs `$5 and $3` into inline math and turns a price sentence into garbage. A `$…$` span survives only when a *valid closer* exists; every other `$` is escaped. That keeps `$3.14$`, `$2 + 2 = 4$` and `$5 = x$` as math while making `$12.50` literal — the distinction is whether the closer exists, which no per-character heuristic can decide, so letter-led spans are matched first and digit-led ones only pair with their first following `$`.
- **Rewrites the AMS form.** Models also emit `\(…\)` / `\[…\]`; CommonMark eats the backslashes before any remark plugin runs, so those are rewritten to dollars in the raw source.
- **Promotes display blocks.** `remark-math` centers `$$…$$` only when the delimiters sit on their own lines, so a whole-line column-0 `$$…$$` is promoted — but one inside a list item, table cell or blockquote is deliberately left inline, because promoting it would fracture the enclosing block.

Its scan bounds (a 256-char inline span cap, 2000-char `\[` / `\(` bodies, and the fast-path bail when the text holds no `$` or AMS opener) are load-bearing: markdown renders per streaming frame, and an unclosed opener would otherwise scan to end-of-input on every tick. A perf case in `mathDelimiters.test.ts` pins that. `MarkdownBody` is `memo`ized for the same reason — without it every finalized message in the thread re-parses on each pacer tick.

Streaming math flickers by construction: the pacer reveals ~2 characters at a time, so an in-flight `$E = mc^2$` passes through prefix states where the `$` is still unmatched and renders as literal text before snapping into a formula. That is the dollar guard working — an unmatched delimiter stays prose rather than half-parsing — and it resolves when the closer lands.

Layout (`.chat-prose .katex*` in `index.css`). A display equation is its own horizontal scroller, centered by `width: fit-content` + `margin-inline: auto` on the inner `.katex` rather than `text-align: center` — a centered nowrap equation wider than its box spills past *both* edges, and since `scrollLeft` cannot go negative its left half is then unreachable. Its scrollbar is hidden, unlike every other scroll area in the app: a bubble is `w-fit`, so when the equation is the widest child the bubble's width *is* the equation's rounded to a whole pixel, and the sub-pixel remainder reads as a 1px overflow — the bar would sit under nearly every equation that fits. Inline math is a nowrap atom per `.katex .base`, so `.chat-prose` clips horizontally (`clip`, which — unlike `hidden`/`auto` — creates no scroll container); in practice KaTeX still line-breaks a long inline expression at its operators, so the clip is a backstop rather than the normal path. One inherited limit: an equation wider than the bubble's `max-w-4xl` cap grows the bubble to that cap, which on a window narrow enough to make the reading band smaller than the cap overflows the band and is clipped by the thread's `overflow-x-hidden`. That is not math-specific — a long line in a fenced code block does exactly the same today.

Coverage: `mathDelimiters.test.ts` (the normalizer's cases, ported alongside the module) and `chatMarkdown.test.tsx`, which renders `MarkdownBody` in jsdom to prove the plugins are actually attached — a pure-function test cannot — and that math inside a list or table leaves the enclosing structure intact.

### Fenced code

Fenced code blocks render through `components/MarkdownCodeBlock.tsx`, shared by chat replies, work-block prose, project run transcripts, and issue timeline comments. A language tag such as `typescript`, `rust`, or `swift` selects the corresponding `highlight.js` grammar; an untagged fence is auto-detected from the registered language set, while `text` / `plaintext` fences stay deliberately uncoloured. The highlighter escapes the source before emitting token spans, and an unknown language or a highlighter failure falls back to the original code rather than taking the message through `MarkdownFallback`. Token colours and the code surface follow Atom One Light; the Baybo border and copy-button chrome remain local UI styles.

Every block keeps a visible copy control in its upper-right corner. It copies the raw source without the fence or CommonMark's trailing newline, confirms with a check for 1.2 seconds, and falls back to a temporary selected textarea when the Clipboard API is unavailable (for example an insecure LAN origin).

The issue description is an always-live Milkdown editor rather than `MarkdownBody`, so it reaches the same feature through `projects/markdownCodePlugin.ts`: a code-block node view owns the copy control, and ProseMirror inline decorations carry the same `hljs-*` token classes without replacing the editable text DOM. `chatMarkdown.test.tsx` pins rendered blocks and copying; `issueRefsProse.test.tsx` pins the editor path.

### Streaming answer bubbles

A live reply streams into a standalone `streaming: true` assistant bubble *below* any open work block. Wire deltas don't write the DOM directly — a per-session **rAF pacer** (`streamPacersRef`, `pacerTick` ~line 495) accumulates incoming text into a `target` and reveals it adaptively (`step` 2 chars for a small backlog up to `ceil(backlog/6)` when >400 behind, lines 507-511) so the reveal reads as a steady typewriter trickle without lagging the server. `appendStreamingDelta` (line 3178) / `writeStreamingAnswer` (line 3156) maintain the trailing streaming row. Markdown **is** applied mid-stream — `showMarkdown` gates on role and body length only, not on `row.streaming` — so a partially-revealed reply reflows through each markdown state as its text arrives. What the markdown branch drops is the blinking caret (`w-1.5 h-3 ... bg-current animate-pulse`, line 4125), which only follows the plain-text body: the per-char reveal already signals progress, and a caret pinned to the tail lands below the block when the last token is a code fence or list. The terminal `Frame::Message` finalizes the same bubble in place via `finalizeMessage` (line 3582), clearing `streaming`.

### Work / reasoning blocks (collapsible)

A tool-using turn folds its intermediate progress — reasoning, tool calls, status lines, and mid-turn prose — into one `kind === 'work'` row (`WorkBlock`), holding an ordered `steps: WorkStep[]`. **The collapse does not cover all of it.** `segmentWorkSteps` splits the step list into maximal alternating runs of **speech** (`prose` — the model's own words mid-turn) and **machinery** (reasoning / tool / status / notice), and only machinery answers to `Worked … ›`. Speech renders in every state — live, collapsed, expanded — at answer typography, in document flow, outside every card and every scroller.

Why: mid-turn text arrives as a normal streaming reply and is reclassified as intermediate only *retroactively*, when the next progress frame proves it wasn't the final answer (`ensureWork`, below). Rendering the destination like the source makes that reclassification invisible; before, the paragraph the user was mid-way through reading visibly slid into a 60vh scroller and then disappeared behind a duration label that gave no hint it was in there. Ordering follows `steps[]`, which the live leg, the `subscribe_state` bundle and the REST reconstruction all agree on, so a cold reload paints the same shape as the live view by construction. The iOS transcript implements the same rule in `app/ios/web/src/WorkBlock.tsx` (same function name, same case table in both test suites).

Layout follows from that split. A turn whose FIRST run is machinery — the overwhelmingly common shape, since most turns narrate nothing mid-way — keeps the header and that run in one card, pixel-identical to before. When the model speaks first, the header stands alone as the compact spinner card and each machinery run gets its own card below the paragraph it follows, so the block reads top-to-bottom in real chronological order. Speech sits at the band's left edge in every state, which is what keeps it from shifting sideways when the card chrome fades out at turn end. **Live**, the block is a bordered card (`shadow-brutal-sm`) headed by a spinning `RiLoader4Line` + "Working" + a 1 s-ticking `LiveElapsed` counter (suppressed below 1 s so it never reads "Working 0s"). A live turn with no step yet is just the compact spinner card; the steps panel grows in (grid-rows `0fr`↔`1fr` animation) only once the first step lands. **On completion** the block collapses to a dim, left-flush `Worked … ›` summary (`formatWorkedLabel`); the duration is humanized by magnitude via `formatDuration` — whole seconds under a minute (`Worked 42s`), `Xm Ys` under an hour (`Worked 1m 30s`, seconds dropped when zero), `Xh Ym` beyond (minutes rounded, a 60-minute carry rolls the hour) — mirroring the iOS transcript's formatter, and sub-second turns drop it to bare "Worked". The live `LiveElapsed` counter uses the same `formatDuration`. The three display flags (`boxed`, `panelOpen`, `toggleable`) come from the pure `workBlockDisplay`, which keys on whether the block has **machinery** rather than steps: a prose-only block grows no panel and shows no chevron, because there is nothing behind it — the standing "the arrow is always meaningful" contract, which `closeActiveWork` upholds at the other end by dropping a stepless block. A collapsed block is followed by a faint 1px full-width divider (`border-t border-black/20`) that disappears when re-expanded. The collapsed summary is click-to-toggle (`expanded` state); live, "settling" and machinery-less blocks are non-toggleable. A block that produced **no steps** (a direct answer) is dropped entirely on close (`closeActiveWork`), so a collapsed block always has work to show and the `›` arrow is always meaningful.

While a turn streams, the machinery panel auto-pins to its tail (`useLayoutEffect` + `pinnedRef` inside `WorkMachineryPanel`) so the newest line stays visible — but only while the user is at/near the bottom (48px slack); scrolling up disengages the pin. The pin and its latch live in the panel component, not in the block: once speech splits a turn into several runs, only the run being appended to may follow its tail, and a block-level pin bound to the first run would silently stop tracking the newest tool line.

**Tool inputs.** Expand a tool row to load its sanitized input. Chat uses `GET /v1/chat/sessions/{session_id}/tool-calls/{call_id}`. The board uses `GET /v1/projects/{project_id}/issues/{number}/runs/{attempt}/tool-calls/{call_id}`. Both require the query parameter `message_ordinal`, the assistant row that declared the call. The agent writes this row before sending `ToolStarted`. Live starts, reconnect snapshots and REST history carry its ordinal independently of the work block's first ordinal. The gateway reads one display row by primary key and matches the call ID within it. A mismatch or hidden compaction copy returns 404. A step missing either identifier stays summary-only until sync supplies it. The mounted row retains its result across collapse and resets on a session, ordinal or call change.

Step rendering. **Speech** runs go to `WorkSpeechRun` — `.work-said .chat-prose`, the answer bubble's own typography, deliberately WITHOUT `breaks` (it is answer text, so it stays on the paragraph rule, unlike the reasoning trace). Machinery runs go to `WorkStepView`, which no longer has a `prose` branch: **reasoning** → `✻` + italic dim mono (consecutive reasoning chunks merge into one paragraph via `appendReasoningStep`); **status** → `⟳` + dim mono line; **notice** (a mid-turn out-of-band notice folded into the block — see the notices section) → `△` + a line colored by its level (`error`→`text-err`, `warn`→`text-warn`, `info`→dim); **tool** → `⏺` + bold tool name + optional `(label)`, a spinning loader while `running`, and an indented `⎿` summary line colored by status (`error`→`text-err`, `denied`→`text-warn`, else dim). Tool steps are keyed by `toolCallId`: `pushToolStartedStep` (line 3322, idempotent on re-delivery) creates the running step and `applyToolCompletedStep` (line 3347) resolves it by call id, synthesizing a completed step if the start was never seen.

`ensureWork` is the fold engine: it locates (or opens) the turn's block and, if a streaming answer bubble is trailing, moves that text into the block as a `prose` step ahead of the new step — that is what makes "a progress frame interrupting the stream means the text so far was intermediate" work. Since the segmenter paints that step as a speech run at the same typography in the place the bubble occupied, the move is bookkeeping the reader never sees. It finds the turn's block by scanning back over any trailing **committed notice rows** (a notice row between the block and a late work frame — e.g. a tool completing after a `/stop` cancel — would otherwise break tail adjacency and fork a second card, `[work][notice][work]`); the scan stops at any non-notice row, so a later turn still gets its own block, and a frozen block folded back into only gains steps — it is never re-opened or re-timed. `applyTurnState`'s active-turn reconciliation does the same over the trailing answer/notice run, so a re-delivered turn start re-pins the same turn's block instead of opening a duplicate below it. Blocks are `role: 'system'` so they never collide with assistant-streaming reconciliation. On reload the gateway sends a `work` transcript item that `transcriptItemToRow` (line 3990) rebuilds into a finished (collapsed) block via the same `WorkBlock`.

Two of `ensureWork`'s inputs are tri-state on purpose, and both were forks waiting to happen. It reuses the tail block when it is live (`workActive`), when the server says the turn already ended (`turnActive === false`), **or when the block itself says it was cut off by its page window** (`workComplete === false`). That third clause covers the window where the turn state is simply not known yet — `turnActive === null` — which on a cold open is not a rare race but the normal ordering: the baseline REPLACE lands before the `subscribe_state` bundle, so the page's in-flight block sits on screen `workActive: false` with no turn to re-open it, and a progress frame arriving first would fork a second card that nothing later folds (no REPLACE path calls `foldAdjacentWork`). The same flag settles the other direction in `applySyncMerge`: when a mid-turn difference returns the gateway's partial reconstruction of the turn being watched, a cut-off block means that turn is still running, so it `reconcileWork`s into the live block rather than replacing it — overwriting closed a block whose turn had not ended, and the next progress frame then found a frozen tail and forked. Only a block the server calls whole supersedes.

**Step identity, and why prose is keyed by the call that follows it.** `mergeWorkSteps` fuses two step lists — a live block against its own reconstruction, or the two halves of a page-torn turn — and dedups by `workStepKeys`. Tool steps key by `call_id`. Prose used to key by its text alone, which silently dropped the second copy whenever a model said the same short thing twice in one turn ("Let me check the tests."). That was invisible while narration was hidden inside the collapse; the moment `segmentWorkSteps` renders it, it is a **deleted paragraph**. So a prose step keys by the tool call it PRECEDES: a row's `Text` and its `ToolUse` blocks are one persisted row (the agent loop appends them together), so no page boundary can separate them and the live leg, the reconstruction and both halves of `joinWorkHalves` always agree on the anchor. The one asymmetry is a paragraph whose tool call hasn't landed yet (the tail of an in-flight block) — it is UNANCHORED on that side and anchored on the other, so the merge additionally matches unanchored prose against same-text prose by **count**, which keeps a genuine repeat while refusing to double the in-flight tail. The case table is duplicated verbatim in `workBlock.test.ts` and `app/ios/web/src/transcript/rows.test.ts`.

### Status steps (compaction)

`Frame::Status` (handler line 2692) maps `phase` to a human line — `compacting`→"Compacting context…", `compacted`→"Context compacted", else the raw phase — and pushes it as a `status` step into the open work block (`pushStatusStep`, line 3383). It does not end the turn.

### Notices (info / warn / error)

A `notice` row renders a bordered card (`MessageBubble`, lines 4055-4080) tinted by level: `error`→`bg-err/10 border-err text-err`, `warn`→amber, `info`→blue, with a bottom-left timestamp. `Frame::Notice` handling forks on the wire's **`mid_turn` flag** — the server's declaration that this is a tool-authored aside emitted while the turn keeps running (the `SessionNotifier` path: sandbox downgrades, skill warnings). The client never infers fold-eligibility from timing or transcript shape: a terminal notice (turn failure, blank-reply fallback) races ahead of the projector's `turn_state{inactive}`, so "the block looks live" proves nothing. **A `mid_turn: true` notice folds into the turn's ACTIVE work block as a leveled `notice` step** (`foldNoticeIntoActiveWork`): committing it as its own row would sever the block — no longer the transcript tail — so the turn's next work frame would fork a second `Worked` card. A **trailing streaming answer bubble folds in as a `prose` step ahead of the notice** (the web keeps the streamed reply as a row below the block where iOS holds it out-of-band) — the bubble must fold away rather than be reached over: the notice's pacer flush deletes the pacer, and the next delta's recreated pacer would adopt a left-behind bubble as its write target and erase the pre-notice text (the next delta opens a fresh bubble instead). The turn keeps running (only `awaitingReply` clears); its own `turn_state`/`message` still closes the block. As belt-and-braces the fold also declines an active block with **no steps** (the eagerly-opened working affordance; in practice a tool aside always follows its call's `tool_started`, so the block has one). **Everything else severs** — slash-command replies, refusals, compaction confirmations, turn failures, both `/stop` ack variants (all `mid_turn`-less, several of them persisted control events that must agree with the durable row a reload brings back): the handler closes any open work block (collapsing it to `Worked …`; an empty one is dropped), sets `awaitingReply: false` and `turn: { active: false }` (closing the race so a late frame folds into the closed block rather than spinning a new one), then appends the notice card. The `/stop`-cancellation notice additionally collapses the block "Cancelled". A **durably-persisted** notice (blank-reply fallback, `/compact` confirmation) carries its `n<seq>` row id on the frame (`durable_id`); the live-minted row is keyed by it (`transcriptRowKey`) so the row the next difference sync redelivers dedups by key instead of rendering the same card twice. The **`/stop` ack** is the one persisted notice that can't carry a `durable_id` — it is anchored (and so persisted) only after the cancelled turn settles, i.e. *after* its live emit — so its live row keeps a client `notice-…` key and `applySyncMerge` instead reconciles the synced `n<seq>` twin by content (an existing `notice-…` row with the same level+text adopts the durable key). That content-match is safe precisely because the `/stop` ack is the only un-durable persisted notice (everything else dedups by key first) and a repeat `/stop` acks with different text. Folded notice steps are **live-only**: the `subscribe_state` snapshot's step REPLACE carries no notice kind, so a mid-turn reconnect drops them (same on iOS). The bundle's **trailing prose step is the answer streaming right now**, not a work step, so `applySubscribeState` splits it off and drives the live reply with it in the same update (the reply grows in place instead of blanking for a frame); with no answer in flight, a bubble left over from before the reconnect is dropped, since the bundle is a superset of what was on screen. iOS has always done this; web dropped the tail into the block, so one reconnect rendered the in-progress answer as a caret-less work step here and as a growing reply there.

Two things ride with that hoist and are easy to miss:

- **A bundle is three-valued about the reply, not two.** `bundleAnswer` returns `recovered` (its trailing prose IS the answer in flight — paint it), `superseded` (it carries answer text but has moved past it — the bubble on screen is stale) or `unknown` (**no answer text at all — say nothing, leave the bubble alone**). The third is the trap: an empty or machinery-only bundle is not evidence of staleness. `AgentEvent::Message` / `TurnState` clears the channel's in-flight buffer while `active_turn_started_at` keeps reporting the turn active through post-answer finalization, and the buffer stops recording at `MAX_INFLIGHT_ENTRIES` — treating either as "stale" deletes a reply the user is mid-read of. An empty bundle likewise must not `replaceOpenWorkSteps`, or it wipes the steps this client rendered live (iOS's `workSteps.length === 0` early-out is the same rule). The iOS transcript mirrors `bundleAnswer` by name.
- **The pacer has to be told.** The rAF pacer owns what is on screen, so a hoist that writes the bubble without rebasing the pacer is undone by the next delta: `enqueueDelta` finds no pacer, starts from `target: ''`, and `pacerTick`'s `writeStreamingAnswer` REPLACES the recovered answer with the delta's first two characters — the reply the user is reading blanks and re-types itself. the `subscribe_state` arm of `onFrame` seeds it from the SAME `bundleAnswer` verdict — `recovered` seeds with `rendered === target.length` (so the next delta extends rather than re-reveals), `superseded` cancels, and `unknown` leaves it alone, because the reply it is tracking is still on screen. Sharing the verdict is what stops the pacer painting over the reply the hoist just recovered.
- **The reply has to come off the tail first.** `applyTurnState` appends a fresh block at the TAIL when the turn has none on screen, and a turn that narrated straight into a bubble has none — so the block would land BELOW the reply and `writeStreamingAnswer` would fork a SECOND bubble under it. `applySubscribeState` lifts the trailing reply (`trailingStreamingAnswer`) before `applyTurnState` and re-attaches the SAME row object after, which also keeps its React key so the reply grows in place rather than remounting.

**The REST plane carries the same in-flight answer, and needs the same hoist.** `build_history_page` folds the live channel's in-flight buffer into the trailing work block (`reconstruct_transcript`), and an `AgentEvent::AnswerDelta` becomes a `prose` step there — so a BASELINE sync taken mid-answer returns a page whose trailing block *ends with the text the reply bubble is painting*. (`sync_difference` passes an empty in-flight list, so only the baseline/rebased response carries it.) `dropInFlightAnswerStep` strips it in `applySyncReplace`, gated on an active turn; iOS does the same in `applySyncPage`'s REPLACE branch. Skipping it renders the paragraph twice — and since the collapse no longer hides prose, the duplicate survives the turn's end and is persisted into the iOS mirror. The strip is safe because **a persisted prose step is never a block's last**: an intermediate row's `Text` and its `ToolUse` are one persisted row, so reconstruction always emits a tool step after the narration — the same invariant `workStepKeys` anchors on. `noticeLevel` (line 3619) normalizes the wire string (default `warn`). Persisted notices reload via the `kind === 'notice'` history branch at their stored `notice_level`.

### Progress observer notices (transient)

A `Frame::Notice` with `transient: true` is the out-of-band progress observer's mid-turn narration, **not** the turn's reply. It is folded into the open work block as a `status` step (line 2991), leaving the turn running. This is deliberate: treating it as terminal previously split one long turn into two separate `Worked Xs` blocks (the observer collapsed the block, then later tool activity opened a fresh one).

### Working indicator

Between `handleSend` and the agent's first output frame, `SessionView.awaitingReply` drives a standalone `WorkingIndicator` (line 4449) — a compact bordered "Working…" spinner card pinned below the transcript (line 2293). Its header matches the live work block's, so the two read as one continuous element once steps start landing. `awaitingReply` clears on the first `answer_delta`, any non-user `message`, a `notice`, `status`, `reasoning`, or `tool_*` frame, and on session switch.

### Human asks (tool approvals & `AskUser` questions)

One view model drives both kinds: `SessionView.pendingAsks: PendingAsk[]` (discriminated on `kind: 'approval' | 'question'`), with removal always keyed by `askId`. The foot of the transcript renders the **oldest** pending ask and badges `+{N} waiting` when more are queued:

- **`ApprovalCard`** (in `ChatPage.tsx`) — shows `Approval needed: <tool>`, an optional description, a bulleted list of `ResourceAccess` entries rendered by `formatAccess` (e.g. `read <path>`, `run: <command>`, `reach <host>` / `network access`, `read env: …`), and a collapsible `<details>` with the raw `paramsPreview`. Three buttons emit an `ApprovalDecision`: **Approve** (`bg-ok`), **Approve always** (`approve_always`), **Deny** (`bg-err`).
- **`QuestionCard`** (`app/web/src/pages/chat/QuestionCard.tsx`) — shows a tab strip of `header`s (answered tabs ticked), radio buttons for single-select or checkboxes for `multi_select`, a multiline `"Other…"` text area per tab, **Submit** (enabled once every tab has a selection or other-text) and **Cancel ask**. Activating Cancel ask shows two icons in its place. The checkmark confirms cancellation and sends `cancelled`. The cross, Escape or moving focus away returns to the question with draft answers intact. Choosing a radio option advances to the next tab when one is available. Checkboxes and the multiline field keep the current tab open. Window keyboard shortcuts (`←/→`/`Tab` switch tabs, `1–4` pick) are active whenever focus is not in a text input; the active tab index lives per `askId` in `SessionView.questionTabByAskId`.

Both cards disable their buttons while `!connected` (with a warn banner) and guard against synchronous double-clicks with a `submittingRef`. On (re)subscribe, `pendingAsks` is REPLACEd wholesale from `subscribe_state.pending_approvals ∪ subscribe_state.pending_questions` — full cards from one atomic server-side queue read, with each question’s `queue_index` restoring its position among approvals — and `awaitingReply` is cleared whenever a pending ask arrives so no "Working…" stacks above the card.

The **work block** derives each tool step's waiting badge **at render time** from `pendingAsks × step.toolCallId` (never mutating the step when a frame lands, so post-restart steps restored by REST after `subscribe_state` still badge cleanly): `"waiting for approval"` for an approval, `"waiting for your answer"` for a question, with the running spinner suppressed while parked. `isCancelledWorkAt(transcript, i, turn, pendingAsks)` suppresses the `CancelledTurnIndicator` when a trailing closed work block owns a pending ask's step (e.g. after a gateway restart while `turn.active === false`). When a human decides an approval, `resolveStepApproval` writes the provisional `approval` label by `toolCallId`, and `tool_completed` brings the persisted `approval` (from `ToolResultMeta::approval`) or `ask` (`AskStepSummary` derived server-side). A finished `AskUser` step collapses to `Asked N question(s) · Header: choice` (with italic *skipped*, *declined* or *cancelled*) and expands to the full questions with chosen options highlighted; live frames (`tool_completed.ask`, `WireWorkStep.ask`) and REST reconstruction (`ChatWorkStep.ask`) render from the same typed summary. Any close — answer, decline, `/stop`, card close, or a non-resumable during-execute approval's 30-minute expiry — broadcasts `ask_resolved`, which drops the card by `ask_id` and retires the render-time badge immediately.

### Turn state, cancellation, and mid-turn interjection

`Frame::TurnState` (`SessionView.turn = { active, startedAt }`, handler ~line 2738) is the server-authoritative "is a turn in flight, since when" signal, broadcast at every turn start/end and snapshotted on every Subscribe — so a tab that opened mid-turn or reconnected still shows the working state. `applyTurnState` (line 3540) reconciles the tail: `active:true` re-pins/re-opens a block whose `workStartedAt` matches the turn or opens a fresh empty one; `active:false` closes any open block (`closeActiveWork`), which is the turn-end signal that doesn't depend on a terminal `Message`/`Notice` arriving — so a turn that errors or ends with a blank reply can't leave the block spinning. A null `started_at` under `active:true` is treated as a stale artifact and ignored so a finished turn can't resurrect as a phantom "Working" box.

**`/stop` cancellation** has three reflections. (1) **Optimistic** (the tab that typed `/stop`, ~line 1428): `finalizeTrailingAnswer` (line 3464) keeps the cut-short streaming reply as its own non-streaming bubble, then `closeActiveWork(…, true)` collapses the block with `workCancelled`, so the summary reads `Cancelled · Worked Xs` (in `text-err`, `formatWorkedLabel`) instantly without a round-trip. (2) **Broadcast**: every tab's `Frame::Notice` handler detects a real cancellation via `isStopCancellationNotice` (line 3499, matching the `STOP_CANCELLED_NOTICE_MARKER` substring "Cancelled the in-progress reply"; a no-op `/stop` says "Nothing in progress to stop." and is not marked), and `markLastWorkCancelled` (line 3508) labels that turn's block so observers and reloads agree with the originator. (3) **No-notice cancels** (agent-loop abort, gateway shutdown mid-turn): `isCancelledWorkAt` (line 4419) detects a trailing closed work block while `turn` is known-inactive and renders a `CancelledTurnIndicator` (line 4430) — a warn-tinted "Cancelled" pill — right after it (line 2266). It renders only once this connection has a definitive `turn === { active:false }` (with `turn === null` it stays quiet, never mis-labeling a running turn) and only for the very last row — and not for a block whose last step is a folded `notice` step: that turn ended WITH terminal output (the notice was its reply, folded mid-turn), not silently.

**Mid-turn interjection**: when the user sends while a turn is active (`view.turn?.active`, ~line 1267), `settleActiveWork` (line 3439) relabels the open block "Worked Xs" (clearing `workActive` so it isn't a second live "Working…" next to the block the agent opens after the interjection) but keeps it **expanded** via `workSettling` so the split-off work stays visible until the turn fully ends; `closeActiveWork` clears the flag (→ collapse) at turn-end. `workBlockDisplay`'s `settling` arg makes a settling block render boxed with its panel open. An atomic "send all waiting at once" batch instead calls `closeActiveWork` (collapse) before opening the batch turn's block (~line 1345). The interjection queue panel, deferred-message bubbles, and the post-`/stop`/error pause banner are covered in the interjection-queue section (`app/web/src/pages/chat/QueuePanel.tsx`, `queueStore`).

## Connection, frames & data flow

The `/chat` page (`app/web/src/pages/ChatPage.tsx`) holds a single WebSocket to the gateway admin listener's co-hosted channel route and fans every inbound frame into a per-session view bucket. This is the transport spine: connection lifecycle, admin-token auth, the `Frame` discriminated union, optimistic-send reconciliation, the bounded view cache, the transcript baseline + sync pull, and the per-session model pin. The transport client is `app/web/src/api/chatWs.ts` (`ChatWs`); the frame router is `routeInboundFrame` in `ChatPage.tsx`.

### Connection status & reconnect

The page surfaces a three-state `ConnectionStatus` (`app/web/src/api/chatWs.ts`): `{ state: 'connecting' }`, `{ state: 'connected' }`, `{ state: 'disconnected', retryInMs, lastError? }`. The composer's send control is disabled unless `status.state === 'connected'` and an admin token exists.

`ChatWs` owns reconnect entirely; the React layer never re-opens a socket. On any non-permanent close it schedules a reconnect with exponential backoff `RECONNECT_BASE_MS * 2 ** attempt` capped at `RECONNECT_MAX_MS` (1s → 30s). A successful `register_ack { ok: true }` resets the attempt counter. The single WS is tied to the **admin token, not the session id** (the WS-lifecycle effect deps on `adminToken`): it opens once a token exists and lives until the user leaves `/chat` (component unmount calls `ws.close()`, which sets `closed` and stops all reconnects).

Liveness: after `register_ack` the client runs a combined heartbeat/watchdog timer (`HEARTBEAT_TICK_MS` = 5s). Every inbound frame (including `pong`) stamps `lastFrameAt`. If `now - lastFrameAt >= HEARTBEAT_PING_INTERVAL_MS` (20s) it sends a `ping`; if `> HEARTBEAT_LIVENESS_TIMEOUT_MS` (45s) it treats the socket as half-open and force-closes it so the normal `onclose` → backoff path fires. The 20s ping cadence is deliberately under the typical NAT idle window. `buildWsUrl` upgrades `http(s)` → `ws(s)`, points at `/v1/channel-ws`, and passes the admin token as a `?token=` query param (browser WebSocket can't set auth headers).

### Admin-token auth

The WS authenticates with the dashboard's **admin token**. Bootstrap (`ChatPage.tsx` mount effect, ~558-699) picks an anchor session — URL `sessionId` if it names an existing session, else newest existing, else a freshly created one — and stores only the session id. The admin token from `useAuth()` feeds the WS effect and authorizes attachment-blob fetches via `Authorization: Bearer <adminToken>` (`<img>` can't carry it, so images are fetched and shown via object URL).

Browser `WebSocket` cannot set `Authorization`, so `buildWsUrl` passes the admin token as `?token=` on `/v1/channel-ws`. The admin auth middleware validates it and strips the query parameter before request tracing. There is no per-session web channel token, refresh endpoint, or token re-mint path in the web UI.

### Inbound frames & per-session routing

`Frame` is a `kind`-discriminated union mirroring `crates/wire/src/lib.rs` (full list in `app/web/src/api/chatWs.ts`, pinned to the ts-rs bindings by `wireSentinel.ts`). Frames carrying a `session_id` are routed into the matching `SessionView` bucket so **background (unviewed) sessions still accumulate state** — a delta for a non-active session reaches the right bucket without racing the active view. `ChatWs.onMessage` consumes `register_ack` / `ping` / `pong` internally and forwards the rest to `onFrame`. Two layers process a forwarded frame: the WS-lifecycle `onFrame` callback in `ChatPage.tsx` does cross-cutting bookkeeping, then calls `routeInboundFrame` for the per-session transcript mutation.

Frames the web handles:

- **`message`** — the authoritative final text for a user echo or assistant reply. The final assistant reply carries its persisted `ordinal` (which feeds the per-session sync cursor, max-wins — see the sync section); the user Echo is ordinal-less by protocol decision and reconciles the optimistic pending row by `platform_msg_id` equality. An assistant `message` closes the turn's open work block (`closeActiveWork`) and ends `awaitingReply`. Agent-produced media (an `AttachFile` tool result, a screenshot) rides this frame's `attachments` and renders inline in the reply bubble — there is no separate `attachment` frame.
- **`subscribe_state`** — the one atomic state-plane bundle the server sends immediately after every Subscribe: `turn` + `work_steps` (the in-flight work block streamed so far — REPLACEs the open block), `pending_approvals` + `pending_questions` (the authoritative full-card replacement sets), and `tasks` (ignored — the page renders no checklist). The turn/work halves are discarded only when the client already holds a turn-end signal for the *same* turn, matched by `started_at` — never by comparing the sync cursor to `as_of_ordinal` (the cursor advances mid-turn).
- **`gap`** — the server dropped frames it owed this connection. `session_id` set → run sync for that session; absent → sync every subscribed session and refetch the session list + folders (that plane has no cursor, so pull is its only recovery).
- **`messages`** — client→server only (batch coalesce, see optimistic send); not received.
- **`answer_delta`** — streaming final-reply text. Routed through the rAF **pacer** via `enqueueDelta`, not straight to `setViews` (`routeInboundFrame`'s `answer_delta` case via `appendStreamingDelta` is a defensive fallback). Dropped if the session is in `stoppedSessionsRef` (delta racing in after a local `/stop`).
- **`reasoning` / `tool_started` / `tool_completed` / `status`** — turn-progress frames folded into the trailing collapsible "work" block (`appendReasoningStep`, `pushToolStartedStep`, `applyToolCompletedStep`, `pushStatusStep`). Each first settles the paced answer bubble (`flushPacerKeepStreaming`) so buffered mid-turn prose folds into the block *before* the progress step, and each clears the final-reply phase. `status.phase` maps `compacting`/`compacted` to friendly text.
- **`notice`** — a `mid_turn: true` notice (a tool-authored aside, per the server's wire flag) folds into the turn's ACTIVE work block as a leveled `notice` step (`foldNoticeIntoActiveWork` — committing a row would sever the block and fork a second card; a trailing streaming bubble folds to prose ahead of it) and the turn keeps running. Everything else is the turn's terminal or durable output (slash-command reply, refusal, `/compact` confirmation, turn failures, `/stop` acks) appended as a `system` row, closing any open work block and ending `awaitingReply`. A `transient: true` notice is the progress observer's mid-turn narration and folds into the work block as a status step (treating it as terminal previously split one turn into two work blocks). The `/stop`-cancellation notice additionally marks the block "Cancelled", keeps the in-progress reply as its own bubble (`finalizeTrailingAnswer`), and adds the session to `stoppedSessionsRef`.
- **`task_list`** — idempotent planning-checklist snapshot. The page **ignores it**: the web checklist UI is currently removed, so the frame is mirrored in `chatWs.ts` (to keep the drift sentinel pinning it) but has no handler and does not bump view recency.
- **`turn_state { active, started_at }`** — server-authoritative turn lifecycle, broadcast at every turn start/end (live-update only; the join snapshot rides `subscribe_state.turn`). Recorded on `view.turn` and reconciled into the trailing work block (`applyTurnState`); `active` ends `awaitingReply`. In `onFrame`, a fresh `active` clears `stoppedSessionsRef`/`streamingAnswerRef` and re-arms the interjection auto-fire token; a turn end on a rebase-dirty session triggers the follow-up sync.
- **`approval_requested` / `question_asked` / `ask_resolved`** — drive `view.pendingAsks` (and clear `awaitingReply` on raise). The on-subscribe authoritative sets arrive as full cards in `subscribe_state.pending_approvals` and `subscribe_state.pending_questions` (one atomic queue read server-side). `ask_resolved` walks every bucket (ask_id→session is unknown client-side), drops the matching card by `askId` (plus any `questionTabByAskId` entry), and labels the work step via `resolveStepApproval` when a human decided an approval.
- **`session_updated { patch }`** — sparse `SessionPatch` (`created_at`/`last_active`/`hidden`/`pinned`/`archived`/`folder_id`/`title`/`awaiting_human`) merged into the sidebar list via `applySessionPatch` (order never reshuffled; `hidden:true` removes the row and `releaseSessionView`s the bucket).
- **`session_activity { source, at }`** — cheap unread/freshness signal delivered to **every** connection regardless of subscription. Foreground session doesn't bump; background gets a `+1` badge. `source` is load-bearing for ordering: `user` moves the row to the front of the list, `assistant` leaves it where it is. An activity for an unknown session id triggers a session-list refetch, so a conversation this tab has never seen (e.g. a recurring cron fire opening its own) appears in the sidebar.
- **`folders_changed { folders }`** — full folder-tree snapshot; replaces the local tree wholesale via `folderStore.replaceFolders`.

`history_snapshot` / `start_bot` / `stop_bot` / `slash_manifest` / `subscribe` / `unsubscribe` / `register*` are not expected at `routeInboundFrame`'s default arm (mostly stripped before `onFrame`, or handled in `ChatWs`).

### Optimistic user rows, the persisted outbox & reconciliation

A composer send (or queue auto-fire) goes through `sendToSession`, which **immediately appends an optimistic user row** (`pending: true`) and sets `awaitingReply`, records an outbox entry, then transmits. The reconciliation/idempotency key is a single `crypto.randomUUID()` (`clientMsgId`) that is the WS frame's — and every server redelivery's — `platform_msg_id`. It serves three jobs:
- **Idempotency** against the gateway's `InboundDedup`: a re-send after a WS drop, double-click, etc. carrying the same id is rejected inside the recency window instead of producing a second turn.
- **Reconciliation**: the live user Echo (`message`, role `user`, with matching `platform_msg_id`) replaces the pending row **in place** — clears `pending`, adopts the server's (possibly sanitized) text, keeps the React key so the bubble doesn't remount. Sync/backfill rows carry the same key, so a redelivered row dedups against the optimistic one by `platform_msg_id` equality — the old text-match heuristics are gone (they were only ever justified by a wrong comment claiming the gateway zeroed the key on replay). This holds for **slash commands** too: `/stop` and `/compact` persist as `Command` control events, and that durable echo carries the send's `platform_msg_id` (a `session_control_events` column, emitted by `control_event_item`), so its synced `n<seq>` user row reconciles with the optimistic command bubble instead of a difference sync doubling it.
- **The outbox** (`pages/chat/outboxStore.ts`, localStorage `baybo.outbox.<sessionId>` — same pattern as the interjection queue's store): entries are keyed by `platform_msg_id` with a `sending → sent → (released)` / `failed` / `unknown` state machine. Confirmation is **two-stage**: the ordinal-less Echo proves *transport* (`sending → sent`, in-connection retries stop); an **ordinal-stamped row with the same key** — from sync or backfill — proves *durability* and releases the entry. No Echo within 10 s → one blind in-connection resend (safe inside the gateway's dedup window); hard cap 3 automatic transmissions, then `failed` + the red manual-retry affordance (which reuses the same key). On every reconnect edge the affected sessions (subscribed ∪ outbox) recover in parallel, and within each, sync runs first — the reconciliation gate — before entries still lacking durability confirmation resend. Every `Message` / `Messages` send crosses one `ChatWs` subscription barrier: if its session is not on the current registered socket, `Subscribe` is queued first on that same socket, and the WebSocket ordering guarantee makes the gateway observe it first. This includes outbox-only sessions recovered before `/chat` has selected its active URL session. A failed resend enqueue consumes no additional retry transmission. After a **rebased** sync the page can't prove absence (the floor is hidden), so unconfirmed entries go `unknown` and resolve via the per-key point lookup (`GET /v1/chat/sessions/:id/messages?platform_msg_id=…`): found → released, provably absent → the retry machine resumes. After any REPLACE (baseline/rebase), locally-rendered rows whose key is still in the outbox and absent from the page are re-appended (the REPLACE-overlay rule) so an echoed-but-unpersisted send never vanishes from screen.

The "send all queued at once" path (`sendBatchToSession`) appends N optimistic rows and sends one `messages` batch frame (`ChatWs.sendMessages`); the server runs them as a single coalesced turn while keeping each as its own row, so they merge deterministically rather than racing per-message intake. Each item keeps its own `clientMsgId` / outbox entry for the same reconciliation/dedup.

### Bounded per-session view cache

The tab keeps one `SessionView` per visited session in a `views` map (`SessionView` / `EMPTY_VIEW`): `transcript`, `pendingAsks`, `questionTabByAskId`, history flags (`historyLoaded`/`historyLoading`/`olderLoading`), pagination cursors (`oldestOrdinal`/`hasMore`), `awaitingReply`, the per-session `model` pin, `compactionPoints`, and the server-authoritative `turn`. Switching sessions does **not** drop the prior transcript. `VIEW_CACHE_LIMIT` = 20 caps the map: when exceeded, the LRU effect evicts the oldest non-active buckets (by frame recency in `recencyRef`), each via `releaseSessionView` (drops the WS subscription, frees the bucket, clears recency). The active session is never evicted. Only `views`-mutating frames bump recency (`approval_requested` and `question_asked` included) — sidebar-only signals (`session_updated`) don't bias retention. Revisiting an evicted session re-subscribes and re-fetches via REST.

**The composer draft is deliberately not a `SessionView` field.** It lives in its own uncapped map outside this cache (§ The draft belongs to the conversation), because REST cannot re-fetch text the server never saw: folding it in here for tidiness would make the 21st conversation you open silently delete the first one's unsent message, ordered by *transcript* recency rather than by anything the user did to the draft.

### Sync vs live frames (protocol v2)

Subscribe is **sticky**: the active-session effect calls `ws.subscribe(sessionId)` and keeps the subscription when the user switches away, so background sessions keep accumulating frames. Transcript **baseline** and forward recovery are **one loop** (docs/sync-protocol.md): on session open / reconnect / gap / safety tick the page runs `GET /v1/chat/sessions/{id}/sync?since_ordinal=<cursor>` — cursor `null` (no baseline yet) omits the param and the newest page REPLACEs the thread; a difference response APPENDs/merges with dedup by the server row `id` (`m<ordinal>` / `w<ordinal>` / `n<seq>`) plus `platform_msg_id` reconciliation. `limit` election is per call site: one UI page (50) for a baseline, the server cap (200) when merging into a rendered thread. Rows are full fidelity on every path — work blocks and notices included. Session meta (`last_llm`) still comes from a light `GET /v1/chat/sessions/{id}?limit=1`.

**Only a REPAIR throws the loaded history away.** Three situations reach a REPLACE and only one puts the rendered rows in doubt: a *repair* (`syncSince` refused a non-null cursor because a rendered row outran it — the thread may be out of order, so the dropped rows are exactly the suspect ones), a *rebase* (which says only that the difference outran the server's limit or scan bound, **not** that ordinals were rewritten), and a *cursor-less baseline* (a cold open with no watermark, which has no loaded history to keep anyway). For the latter two, `rowsAboveFloor` keeps the rows above the page's floor along with the paging window that still describes them — cut by POSITION, not filtered on `ordinal < floor`, since a notice or `/stop` echo carries no ordinal and a filter would delete every one of them out of the surviving half. Both non-repair cases are ordinary use, not pathology: one agentic turn persists hundreds of invisible tool rows, so a handful of turns past the cursor is enough to rebase, and dropping the head there costs a reader every page they scrolled up for, mid-read. `joinKeptHead` then stitches the seam — see it for why the kept head's trailing work block has to be restated `workComplete: false`. iOS has had this rule since `af7372bc`; this is the port.

The per-session cursor (`pages/chat/syncCursor.ts`) is the sync response's **coverage watermark** (`next_cursor` — the highest persisted ordinal the scan covered, which may exceed every visible row), advanced max-wins; ordinal-stamped live final replies feed the same max — except while **rebase-dirty**: after applying a `rebased: true` page only a sync `next_cursor` advances the cursor, until one non-rebased sync completes (the follow-up sync fires on turn end and on the safety tick). `oldest_ordinal`/`has_more_older` from REPLACE pages drive scroll-up pagination (`loadOlder` with `before_ordinal` against `GET /v1/chat/sessions/{id}`, prepending a slice while pinning scroll position).

**Gap + safety net**: a server `gap` frame scopes the loss — one session (sync it) or unattributable (sync every subscribed session + refetch the session list and folders). Reconnect does the same (subscribe → sync per subscribed session + list/folder refetch — the bootstrap's one-shot fetch gains a reconnect refetch). The backstop for a *lost* gap nudge is the **safety-net pull**: every 3 minutes, for the foreground visible session only, skipped when any frame for that session (ephemeral included — deltas prove liveness) arrived within the interval. There is no wipe-the-world path: recovery is always scoped, and fidelity is a property of the data, not the path that fetched it.

### Viewing pre-compaction history

When the agent compacts a long session, `apply_session_compaction` supersedes the then-active rows and writes new machinery in their place — a reseeded system prompt, a summary head, and the recent turns kept **verbatim** and re-injected into the new active set (so those turns exist twice: superseded original + active copy). The originals are **never deleted** — they stay in `session_messages`, just `superseded_by`-marked.

The chat view shows the **real conversation, not the model's active context**. Every transcript read (`sync`, backward paging) filters `compaction_inserted = 0` server-side, so the thread is each genuine turn **once**: the superseded pre-compaction originals page in on scroll-up like any older history, and the machinery rows (summary head + re-injected copies, `compaction_inserted = 1`) are hidden. There is **no archive button, no client-side dedup, and no reinjection-floor arithmetic** — the deduplication is a property of the data. Paging `before_ordinal` naturally walks back across the compaction point into the originals. (The trade-off is deliberate: the summary the model actually sees is not surfaced inline — the chat is the human conversation; the model's context lives in the trace views.)

- **Boundary metadata.** `compaction_points` (`Vec<{ ordinal, at }>`, one per distinct `superseded_by` watermark, ascending; `at` is the summary head's `created_at` = the compaction time) seeds `SessionView.compactionPoints`. Empty ⇒ never compacted. It rides **every sync response** as well as the light `GET /v1/chat/sessions/{id}?limit=1` meta fetch, and the sync is the authoritative refresh: a warm re-entry syncs without the meta GET, a `gap`/reconnect recovery never re-issues it, and a failed one is swallowed — so keying only on the GET left the set stale for the rest of the tab's life. A live `status: compacted` frame re-fetches it too (`refreshCompactionPoints`), which is only the fast path: it shows the seam at its own moment rather than at whatever later moment a sync runs.
- **The divider.** `compactionDividerKeys` (pure, unit-tested) maps the thread to the row keys that get a `CompactionDivider` before them: the first displayed row whose ordinal lands at/after a boundary. Both sides must be loaded — a boundary above every loaded row draws nothing until scroll-up pages the originals in — and interleaved notices (no `m`/`w` ordinal) can't misplace the seam. The divider is a hairline rule + "compacted `<time>`"; it's the only cue that the model no longer sees the messages above it (it sees the summary in their place).
- **Reaching the seam when the tail underfills.** A compacted session's post-compaction tail often folds to a couple of "Worked" cards — too short to scroll, so the scroll-up trigger can never fire and the seam is unreachable. `shouldAutoLoadOlder` (pure, unit-tested) drives an underfill `useLayoutEffect` that pages older slices until the thread overflows or the first message is reached; a `loadingOlderRef` gate keeps the auto-loads one-at-a-time. (iOS shows a "load older" button for the same short-thread case.)
- **Work blocks never span the seam.** A compaction can fire **mid-turn** (the agent's tool loop continuing across it), leaving the pre- and post-compaction halves of one turn adjacent once the machinery between them is hidden. `reconstruct_transcript` breaks a work block at each watermark (`compaction_watermarks`, `turn_complete = true` on the pre-half) so the two render as separate cards with the divider between — never one card that swallows the seam. Both clients' folds respect `turn_complete` **and** are passed the boundaries (`crossesCompaction`), because neither guard subsumes the other: `turn_complete` only refuses a watermark one reconstruction window straddled (that split flushes the pre-half `true`), while a watermark landing in the *gap between two pages* is split by neither window — the head is an ordinary cut-off (`false`) block, and only the boundary check refuses there. On the web that means `foldAdjacentWork` takes the boundary set at both its seams, the scroll-up prepend and `applySyncMerge` — and `applySyncMerge` takes the set the *current response* carried, not the view's, so the page that first reveals a new boundary already folds against it.
- **Same endpoint on iOS.** Because the dedup is server-side, the iOS transcript bundle gets the same clean, no-duplicate stream from the same REST reads with no per-client logic.

### Per-session model pin

The header model picker is a per-session pin (`SessionView.model` ↔ `session.state.last_llm`): `null` = follow `default-llm`, a string = a pinned `baybo.json` entry name. The option list and default come from `GET /v1/llm/models` at bootstrap. `model` is seeded from the GET-session detail's `last_llm` on history load. `handleSelectModel` (~2097) persists via `PUT /v1/chat/sessions/{id}/model` with `{ llm: name }` and, on success, sets `view.model` to the server-confirmed `last_llm`; on failure it appends an error notice and leaves the pin unchanged. Persistence is server-authoritative; the live route follows on subsequent turns.

## Cron inbox & navigation shell

### Global icon rail

`components/IconRail.tsx` renders the app's primary navigation: a narrow (48px / `w-12`) solid brand-amber, icon-only vertical bar mounted once in `App.tsx` for every authenticated route, to the left of the content `<main>`. It replaces the old text sidebar.

Layout, top to bottom:
- **Chat** (`RiChat3Line`) — the primary destination, linking `/chat`. Rendered as a distinct bordered tile separated from the rest by a hairline rule (`border-t-2 border-black/25`). Its tooltip is `Chat · Baybo v<version>` when a `version` prop is passed, else just `Chat` (`version` is threaded down from `App.tsx`).
- **Admin surfaces** — a `<nav>` mapping the `DESTINATIONS` array, in order: `Log` → `/logs` (`RiFileList3Line`), `Trace` → `/traces` (`RiGitMergeLine`), `Cron` → `/cron` (`RiAlarmLine`), `Jobs` → `/jobs` (`RiStackLine`), `Analytics` → `/analytics` (`RiBarChartBoxLine`), `LLM` → `/llm` (`RiCpuLine`).
- **Logout** (`RiLogoutBoxRLine`) — pinned to the bottom (`mt-auto`); calls `logout()` from `useAuth()`. It is a `<button>`, not a route link.

Each label surfaces only as the native `title` hover tooltip; the rail shows icons exclusively. Links use react-router `NavLink`, so the active route's tile gets the pressed/active styling (`railActive`: `bg-surface`, hard shadow, push-down on `:active`) vs. the idle hover treatment (`railIdle`).

Note: the `/cron` route reached from this rail is the cron-*job* admin page (`CronPage`), which lists, inspects and edits the scheduled jobs themselves, and serves the recycle bin.

### Cron fires are conversations, not a side panel

There is no cron notification pane. A fire's output reaches the user through the ordinary chat surfaces, so it needs no second home:

- A **recurring** fire opens its own conversation (titled `{job title} · {M/d}`), listed in the sidebar like any other — replyable, pinnable, badge-able. The fire's reply lands in it, so the conversation *is* the notification.
- A **one-shot** fire reports back into the conversation that scheduled it, as an assistant bubble headed `⏰ Scheduled task "…" ran:`. Its own (isolated) fire session is never listed and cannot be opened — nothing is there that the user has not already been shown.

Both therefore ride the normal unread machinery (server `unread_count` + `Frame::SessionActivity`). See [`modules/cron.md`](modules/cron.md) for the delivery design.
