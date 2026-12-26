# Model picker

*The chat header's model capsule, the hand-rolled `ModelMenuPanel`, the global model catalog, and the per-session model settings — governing `ChatHeaderView`, `app/ios/App/Screens/ModelMenuPanel.swift`, `ChatStore.modelPin`, and `app/ios/App/Core/ModelCatalog.swift`, plus the root-workspace seam they talk to.*

## The header capsule

The chat header holds the model capsule on the LEFT (beside the glass back circle). Its mono(15) label is the effective entry's MODEL id, **string-ellipsized** — **never cap a `Menu`/pill label with `.frame(maxWidth:)`**, it renders greedy at the cap.

### Connectivity indicator

Connectivity shows **NOTHING** in every healthy state. Only a SUSTAINED outage surfaces, as a red `wifi.slash` in a glass circle on the trailing edge.

It is keyed off `ChatStore.legDown` — a **DEBOUNCED** signal (default 4s away from `.connected`, cleared the moment a dial lands). The debounce is load-bearing: raw `connState` oscillates `connecting ↔ offline` through the retry loop on a real outage (`offline` is only the gap between failed dials, and a dead network's dial hangs in `connecting`), so an `offline`-gated indicator almost never showed.

## ModelMenuPanel

The pill toggles `ModelMenuPanel`, a HAND-ROLLED glass panel that `ChatScreen` overlays (`modelMenuOpen`) — **not** a system `Menu`, which cannot do any of:

- trailing checkmarks (selection and label icons render LEADING on iOS 26),
- removing a submenu row's `›`,
- a live subtitle.

Width knob: `ModelMenuPanel.panelWidth` (232).

**Its column is MEASURED.** The pill reports its frame (`ChatHeaderView.onPillFrame`) in
`ModelMenuPanel.anchorSpace`, the coordinate space on `ChatScreen`'s stack that holds
both the header and the panel, and the panel reads its own frame in the same space;
`leadingInset(anchor:bounds:panelWidth:)` puts the panel on the pill's leading edge,
clamped inside the layer. It used to be a hardcoded `78` (bar padding + back circle +
spacing), which is right only while nothing to the pill's left changes — a landscape
notch or a Split View half's leading inset moved the pill and not the panel.

**It scrolls only when it has to.** The panel's layer is the stretch between the status
bar and the dock's top edge (the dock's `.safeAreaInset`, keyboard included, is already
out of it). The rows' natural height is measured and `scrollHeight(rows:available:)`
decides: rows that fit draw as they always did; rows that don't go inside a `ScrollView`
capped (`.frame(maxHeight:)`) at the room left, `bottomClearance` (12) above the dock,
never shorter than one row. A short window — a foldable's outer display in landscape,
the inner display or any phone in landscape with the keyboard up — is what this is
for: an uncapped panel ran on behind the dock and the keyboard where its last rows
could not be reached. The measure-then-scroll idiom is `ApprovalCardView`'s.

### The three levels

Three levels replace in place, sub-levels headed by a back row:

1. **Entries by name** — trailing ✓ on the effective entry, no chevron. Nothing
   else: the **per-session resync** briefly sat here below a hairline and now
   lives on the chat row's long-press menu
   ([transcript.md](transcript.md#per-session-resync-the-escape-hatch)). It never
   had anything to do with the model, and the capsule is hidden while
   `ModelCatalog` has no entries — a first run that has never reached
   `GET /v1/llm/models` could not reach it at all.
2. **That entry's models** (`model` + `model_list`, ✓ on the effective model) plus, below a hairline, the **Thinking** row — subtitled with the entry's current level and carrying the panel's one trailing `›`.
3. **The levels** — whatever the entry's `available_efforts` lists, in that order. The rungs come from the SERVER, not a local list: each provider speaks its own effort vocabulary, so offering one its dialect cannot say would be a pick that never reaches the wire. An entry whose provider baybo tells nothing shows **no Thinking row at all** (level 2 hides it). `EffortLevel` only supplies the localized labels — a rung baybo learns later still renders, as its raw value.

### Fast mode

On level 2, entries advertising `supports_fast_mode` show a Fast mode switch.
The [ChatGPT subscription provider](../../../docs/modules/llm-openai-subscription.md#inference-and-model-discovery)
supports it. The switch defaults to off. Turning it on for the current entry
keeps the model and effort, including inherited values. Enabling it under a
different entry selects that entry's default model. A bolt in the header and
the model button's VoiceOver value indicate that Fast mode is on. Switching
to an unsupported entry clears it. Older gateways and older catalog mirrors
omit the capability, so the switch stays hidden.

### Accessibility contract

Panel rows set `accessibilityLabel` = title and `accessibilityValue` = subtitle, so the by-label UI smokes keep working and VoiceOver reads "Thinking, Ultra high".

## The catalog

The catalog (`GET /v1/llm/models`, FFI `llm_list_models`, narrowed to name/provider/model/**model_list**/reasoning_effort/**available_efforts**/supports_fast_mode) is **global** and cached **per app run** in `ModelCatalog.shared`, plus a server-scoped **`models.json` mirror** (the `deck.json` idiom, written on fetch + effort edits and retained across logout/rebind) for offline cold-paint.

Because of the mirror, a cold offline start still paints the pill and the panel. The pill renders only once the catalog has entries, and the pill **NEVER shows a placeholder** — always the best-known model id.

## The pin

The UniFFI `SessionModelPin` holds `llm`, `model`, `effort` and `fastMode`.
`ChatStore` publishes a single selection and keeps a confirmed copy for rollback.
Changes to any field share `applySelection` and take effect on the next turn.
An unset model follows the entry default. An unset effort follows the configured
level. The Thinking checkmark uses the session value first.

### Re-read on EVERY open

The pin is re-read on EVERY chat open off the session detail with `limit=1` (FFI `chat_session_model` → `SessionModelPin`) — **never latched once-per-store**: the store stays cached resident and no frame broadcasts a re-pin made on another client, so the open edge is the only sync point.

### Writes

Writes use `PUT /v1/chat/sessions/{id}/model` (FFI `chat_set_session_model(session_id, pin)`).
The body contains `llm`, `model`, `reasoning_effort` and `fast_mode`. Nulls
restore inheritance. A Fast-only draft still sends this selection before its
first message.

They are **SERIALIZED** through `enqueueModelPut`, because overlapping PUTs have no wire order.

They are optimistic: a failed PUT reverts to the last **GATEWAY-ACKNOWLEDGED** selection (`confirmedModelPin`) — never the previous display value, which would resurrect a pick the gateway refused. A seed read never applies over a bumped epoch or an in-flight PUT.

### Picking on a draft

A pick on a DRAFT stashes in `pendingModelPin` (epoch-stamped; a newer pick supersedes it) and is applied INSIDE `ensureRemoteSession`'s coalesced task, between session creation and every awaiter's send, so the first turn already runs on the choice.

That failure path **defers its notice** (`draftPinFailed`, surfaced after the send — including the recovery path — because the dial clears `notice` as it starts).

## Server-side seam

The root workspace owns [per-session model selection](../../../docs/modules/agent.md#per-session-model-selection)
and [the SQLite layout](../../../docs/modules/storage.md#schema-baseline-and-migrations).
The gateway persists the complete selection atomically before notifying a live actor.
