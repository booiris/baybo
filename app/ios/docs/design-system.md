# Baybo iOS — UI Style Guide

Governs the **visual design** of `app/ios` — a SwiftUI app whose screens, header, and
composer are native, with only the chat transcript rendered in a WKWebView. The system is
implemented twice: `app/ios/App/Support/Theme.swift` for the native chrome and
`app/ios/web/src/styles.css` for the transcript bundle. This file is the prose that explains
the intent so changes stay coherent. For app behavior/architecture, the root `/CLAUDE.md`
and the sibling docs under `app/ios/docs/` still apply.

## Identity

**Monochrome soft line minimalism**, light-only, ink-on-paper. Thin hairlines, large
rounded / pill corners, FLAT surfaces (no shadows), generous whitespace, lighter
weights — calm, airy, friendly.

It is tuned to harmonize with the **app icon** (canonical vector:
`assets/baybo.svg`; generated iOS slots:
`app/ios/App/Resources/Assets.xcassets/AppIcon.appiconset`): a bright blue, rounded robot
face with subtle circuit traces, a dark visor, and mint eyes. The shared language is its
friendly geometry and restrained detail, not its brand colours — resting UI chrome stays
monochrome. **When in doubt, look at the icon** — the UI should feel like it came from the
same hand.

## Relationship to `app/web` — diverge on purpose

`app/web` is warm **neo-brutalism** (cream/gold, hard `--shadow-brutal` offset shadows,
boxy). This app **deliberately diverges**: soft, flat, rounded — to match its own icon
(the stronger brand signal for a phone app). Shared DNA is only **monochrome +
monospace**, plus token-NAME parity (`--color-ink`, `--color-paper`, …) so the palettes
read as one system.

**Do NOT** port web's brutalism here: no `shadow-brutal`, no hard offset shadows, no
sharp corners, no bold-everything.

## Where the system lives — two implementations, one system

The token set exists **TWICE**, and the two copies must be changed **together**:

- **`app/ios/web/src/styles.css`** — the `:root` block, for the transcript webview. Its
  header comment names the system and the token-name parity with `app/web`.
- **`app/ios/App/Support/Theme.swift`** — the Swift-side mirror (`Theme.paper`,
  `Theme.ink`, `Theme.line`, …) plus the button styles, for every native surface: the
  chat header, the composer dock, the chat list, settings, pairing, the viewers.

A colour changed on one side and not the other splits the app down the webview boundary,
which is invisible in any single screenshot of either half.

(The Deck webview is a separate surface with its own palette — the shell's `--deck-*`
tokens and the deliberately overridable card-base `--ink` / `--muted` / `--line` /
`--ok` / `--bad` — governed by `docs/modules/deck.md`, not by this token pair.)

### Tooling

- **Plain CSS. No Tailwind** — `styles.css` says so in its header comment. Only the
  transcript renders in the webview; everything else is native SwiftUI, so there is no
  utility-class layer and no `@theme` block. Tokens are ordinary custom properties on
  `:root`; write CSS classes that reference `var(--token)`.
- **Standalone pnpm project** — `app/ios/web` has its own `pnpm-workspace.yaml` and is
  intentionally NOT part of the root workspace. Run `pnpm install` / `pnpm build`
  (= `tsc --noEmit && vite build`) from that directory.

### Fonts are self-hosted — never a Google Fonts CDN

The rule is the app's offline / no-needless-network posture, and it holds on both sides:

- **Native:** Space Mono is **bundled as TTFs** in `app/ios/App/Resources/Fonts`
  (`SpaceMono-Regular.ttf`, `SpaceMono-Bold.ttf`, OFL) and registered via `UIAppFonts`
  in `project.yml`. `Theme.mono` serves it through `Font.custom("Space Mono", …)`, which
  falls back to the system face if the TTFs ever go missing.
- **Web:** Space Mono (400/700, latin + latin-ext) and Inter Variable ride `@fontsource`
  packages imported in `web/src/main.tsx` and bundled by Vite — imported BEFORE
  `styles.css` so the `@font-face` families exist when the theme references them. KaTeX's
  math fonts are self-hosted the same way (`katex/dist/katex.min.css`, woff2 emitted into
  the bundle and served by the transcript scheme handler), so math renders offline.

## Design tokens

From the live `:root` block in `app/ios/web/src/styles.css`:

```
--color-paper #ffffff   --color-surface #fafafa
--color-ink   #111111   --color-ink-soft #6b6b6b
--color-line  #e4e4e4 (light hairline)   --color-line-strong #bcbcbc
--color-err   #d40000 — the ONLY non-monochrome hue (destructive/error state only)
--font-mono   "Space Mono", ui-monospace, SFMono-Regular, monospace
--font-sans   "Inter Variable", "Inter", -apple-system, BlinkMacSystemFont, sans-serif
--radius 14px           --radius-pill 9999px
```

`--color-line` is for incidental hairlines (bubbles, chips) so the UI reads airy; ink is
reserved for text and deliberate line elements. `--color-line-strong` is the heavier
neutral rule (blockquote edges, dividers) — still neutral, still 1–2px.

**Projects draws its boxes at `--color-line-strong`; every other surface uses
`--color-line`** (2026-08-25). A board puts a five-segment control, two chips, a row of
face circles and a wall of card outlines on one screen — a far denser field of borders
than a chat list — and at the light hairline the whole tab washed out into the paper.
Raising the base for the whole app was tried first and rejected: where a hairline
separates two lines of text and nothing else (the chat list, Settings) the heavier weight
reads as ruled paper. The card page carries the rule by redefining `--color-line` for its
own document; the composer is the one exception, because the card dock shares it with the
chat.

The same `:root` block also carries the transcript's **layout knobs**, each with one
source of truth:

- `--attachment-max-h: 16rem` — the tallest an inline image renders. One source of truth:
  the `<img>` clamps to it, and a reserved box (`.attachment-bubble.sized`) has to solve
  the SAME cap or the box and the image it holds disagree — which is the shift the
  reservation exists to remove.
- `--chat-row-gap: 1.5rem` — the gap between message rows.
- `--msg-time-inset: 0.5rem` — how far a user message's timestamp is pulled in from the
  bubble's right edge. **Its own knob, NOT the bubble's padding**: tying the two together
  means re-aiming the clock silently re-pads every bubble.
- `--md-block-gap: 0.75rem` — markdown block rhythm.
- `--code-max-width: 130%` — how wide a code block may grow before it soft-wraps (see
  `.md pre code`). A **MULTIPLE OF THE READING BAND**, so the cap is really a bound on how
  far the block can be scrolled sideways: 130% = at most 0.3 bands of travel, about 58
  mono chars on a phone (the band holds ~47). **Deliberately not `ch`**: that unit resolves
  against the "0" glyph of the font in force when the style is computed, and the bundled
  mono webfont is still loading then, so WebKit substitutes the 0.5em fallback and the cap
  lands ~20% narrower than written (measured: 80ch → 62 chars).
- `--thread-top-inset: calc(env(safe-area-inset-top) + 58px)` and
  `--thread-bottom-inset: 0px` — see [Layout, safe areas, and the full-bleed webview](#layout-safe-areas-and-the-full-bleed-webview).
- `--reading-width: 720px` — the ONE reading width, mirrored natively as
  `Theme.readingWidth` (below). See [The reading band](#the-reading-band).

### Swift-side mirror (`Theme.swift`)

`Theme` holds the same palette as `Color` values — `paper` white, `surface` 0.98 grey,
`ink` `#111111`, `inkSoft` `#6B6B6B`, `line` `#E4E4E4`, `lineStrong` `#BCBCBC` (Projects
only — see above), `err` `#D40000` — plus:

- `Theme.radius = 14` — the CSS `--radius`, for in-plane inset boxes.
- `Theme.radiusModal = 20` — **floating layers only** (the confirm dialog). In-plane inset
  boxes keep `radius`; a floating card scales its corners with elevation, continuous
  curvature, or it reads sharp next to iOS 26 chrome.
- `Theme.mono(_:weight:)` — Space Mono, the chrome face.
- `Theme.sys(_:weight:)` — the system face (SF Pro), for surfaces that **deliberately** step
  out of the Space Mono chrome. Currently that is the chat list, which reads as a native,
  content-dense list rather than monospaced chrome.
- `Theme.readingWidth = 720` — the CSS `--reading-width`; see
  [The reading band](#the-reading-band). `Theme.formWidth = 320` is the narrow form column
  (direct login, pairing confirm — the web `.direct-form`'s `20rem`).

## Rules

### Light-only

`:root { color-scheme: light }` in `styles.css` — pinned so iOS scrollbars/controls never
render a dark variant the design doesn't define. **No `@media (prefers-color-scheme: dark)`**,
on either side.

### Colour is for STATE, never chrome

Resting UI is strictly ink-on-paper. Red (`--color-err` / `Theme.err`) is the ONLY hue —
destructive/error only. Everything else is monochrome ink. No decorative hues.

This is why, for example, the message-index landing ring is an ink ring rather than a
coloured one, and why the failed-send glyph is the one red thing in the thread.

**One exception, and it is a STATE one** (2026-08-26): the project card page tints its
status and priority chips, and the sub-issue dots that say the same thing
(`web/src/issue/issue.css`, the `--state-*` / `--prio-*` table). A card's status and its
priority are what a board is scanned for — read in a glance rather than in a sentence —
and in ink-soft a card in Review was indistinguishable from one in Backlog until you read
the word. The rules that keep it from becoming decoration:

- **Muted, and tinted rather than filled.** Each hue clears 4.5:1 on paper at 10.5px, and
  a chip wears the hue as its text, a 45%-blended border and a 7% wash — never a solid
  fill. Every one of these chips is a BUTTON that raises a picker, and a solid coloured
  pill reads as a thing to press for consequence rather than a thing saying what is true.
- **Keyed by the value, not by the element.** `[data-status]` / `[data-priority]`, so the
  chips and the sub-issue dots read one table and the page cannot say `done` in two
  colours.
- **It stops where it stops meaning something.** Priority is coloured at Urgent and High
  only — medium, low and none are the resting cases — and a queued or held run is not
  tinted, because a run waiting for a slot is not a run in motion. `backlog` is absent
  from the table for the same reason and keeps the neutral ink-soft: nothing scheduled is
  not a state to point at. The wash and the tinted border are keyed to the same six
  values, not to the attribute's presence, so a neutral chip is neutral all the way down.

Other native color exceptions are listed under [Recorded deviations](#recorded-deviations).

**Syntax highlighting is the second recorded exception** (2026-08-29), confined to fenced
code under `.md-code-block`. Its Panda Syntax Light token colours encode grammar rather than
product state. The palette lives only in `web/src/styles.css` because both chat and Projects
render code in webviews and no native surface renders source code. Do not reuse the syntax
tokens for chrome, badges, or board state.

### Borders

**1px hairlines.** Light `--color-line` for incidental containers (inputs, bubbles,
chips) — `--color-line-strong` for those same containers inside Projects; ink for
deliberate line elements (the wordmark rule, focus). `--color-line-strong` also carries a
neutral rule that needs more weight than a hairline (quote edges, dividers). **Never
heavier than 1px** for the incidental case.

**A 1.5px ink ring is the ARRIVAL mark.** `ChatListScreen`'s `ArrivalRing` (and the
transcript's `.jump-ring`) — deliberate line elements, not incidental hairlines, which
is why they sit above the 1px ceiling. It has to be an edge: a monochrome WASH is
unavailable for a row-level transient state, because every one this palette can reach
(`ink` at 0.035–0.05, `surface` #FAFAFA) is within ~9/255 of `pinnedRowTint` #F1F1F1
and would vanish on a pinned row, while anything darker reads as a SELECTED cell —
which is what the split view's docked row is given (`ChatSplit.selectedRowTint`, #E6E6E6;
see [navigation.md](navigation.md#the-split-view--appscreenschatsplitviewswift)).
Hue is not an option either: red is the destructive token, and a filled ink capsule in
a chat row already means a COUNT.

### Corners

Always rounded — `--radius` / `Theme.radius` for cards/inputs, `--radius-pill` (SwiftUI:
`Capsule()`) for buttons & chips. **Never sharp.** Floating layers take `Theme.radiusModal`.

### Shadows

**None.** Surfaces are flat.

### Buttons

Primary = soft-filled ink **pill** (paper text, no shadow); `.danger` = red **outline**
pill; press feedback = `opacity .7 + transform: scale(.98)` (a gentle dim, not a push).
Fire a light haptic on primary-CTA press (`Haptics.tap()` — the style guide's physical
beat).

The native styles in `Theme.swift` are the concrete spec:

- **`InkPillButtonStyle`** — the primary CTA: soft-filled ink pill, paper text, REGULAR
  weight, uppercase with 0.18em tracking (plus the matching lead-in padding that keeps
  wide tracking optically centered — the CSS `text-indent` trick); press feedback is the
  gentle dim + scale.
- **`OutlinePillButtonStyle`** — the secondary CTA: ink outline pill with NO case transform
  and NO tracking (both reset on purpose — quiet next to the primary). `.danger` is this
  style with `color: Theme.err`. **A stroke-only pill needs an explicit
  `.contentShape(Capsule())`**: without a shape the transparent interior doesn't hit-test,
  leaving only the text column tappable.
- **`FilledPillButtonStyle`** — the base filled ink pill, regular weight, no case
  transform. What multi-button rows render as (pair confirm's Cancel | Pair).
- **`LinkButtonStyle`** — a quiet borderless text button (the direct form's "← Back"),
  `inkSoft`, pressed at 0.6. Its `minHeight: 44` + `.contentShape(Rectangle())` is the
  point: hit-test the padding, not the glyphs.

The compact in-card variant (the approval card's Approve/Deny) follows the same recipe —
mono(14), 44pt min height, capsule fill or stroke, the same dim + scale — and carries the
same stroke-only-pills-don't-hit-test contentShape.

### Typography

**Space Mono for ALL chrome; Inter for chat message bodies only.** In the transcript that
means `.bubble`, `.msg.assistant`, reasoning/prose work steps and the copy toast take
`--font-sans`; everything else (the work-block header, the loading line, chips) stays
`--font-mono`. Natively it means `Theme.mono` everywhere except the chat list, which is on
`Theme.sys` by design (above).

Make wordmark/CTA uppercase via CSS `text-transform` (SwiftUI: `.textCase(.uppercase)`) —
**not literal caps, because screen readers read true case** — with wide `letter-spacing`
(SwiftUI: `.kerning`); add matching `text-indent` (SwiftUI: an equal leading padding) so
wide tracking stays optically centered.

Panel rows carry `accessibilityLabel` = title and `accessibilityValue` = subtitle so
by-label UI smokes keep working and VoiceOver reads the pair (see
[model-picker.md](model-picker.md)).

### Layout, safe areas, and the full-bleed webview

Native SwiftUI owns all chrome and all safe-area handling for it. The transcript webview
is **full-bleed** (`viewport-fit=cover` in `web/index.html`) and pads itself instead:

- `--thread-top-inset: calc(env(safe-area-inset-top) + 58px)` — so the thread's oldest
  visible row starts below the native header (status bar + the 42pt glass bar), not under
  its icons. The status-bar part is device-correct via `env()`; the 58px covers the native
  bar height + breathing.
- `--thread-bottom-inset` — the height of the webview's bottom edge covered by native
  chrome (composer + the keyboard it rides). The webview NEVER resizes with the keyboard;
  native streams this value per layout tick over the bridge and the thread pads/pins
  itself, so content slides in lockstep. It **includes the home-indicator area** (measured
  to the screen edge), so no extra `env()`.

`.chat-log` is a plain growing block (`min-height: 100dvh`, no `overflow`) with
`justify-content: flex-start` — the document is the single scroller, and threads shorter
than the screen fill from the TOP down. See [transcript.md](transcript.md) for why.

### The reading band

The app is resized LIVE on a foldable — the iPhone Duo's outer display (~466pt wide,
compact) and inner one (~951pt, regular width and height), plus a half-width Split View
window on the inner one with **asymmetric** leading/trailing insets. On a wide window
content would otherwise stretch edge to edge, so there is one reading width, 720pt, and
everything that is a column of reading holds to it:

- **Web:** the transcript band is `min(100%, var(--reading-width))`, centred, with the
  existing gutters INSIDE the band.
- **Native:** the chat dock's rows (notice line, approval card, staged strip, composer
  pill) and the project card's dock, the chat list / archived / cron-group rows, the
  search results and its opened bottom field, and the Settings column. The band includes
  each surface's own gutter, matching the web.

What stays full-bleed: chrome and grounds — headers and their veils, the composer veil,
the tab bar, backgrounds. The rules that keep this from breaking on a fold:

- **Modifiers, never a size-class view branch.** `View.readingColumn()` (a capped,
  centred frame) for a plain column, `View.readingColumnMargins()` (horizontal
  `contentMargins` measured off the scroller's own width) for a `List` / `ScrollView`, so
  the scroller — its bounce, indicator and swipe actions — stays full width. An
  `if sizeClass { A } else { B }` would rebuild `@State` / `@FocusState` mid-fold.
- **Never assume leading inset == trailing inset.** The scroller's margin is measured
  inside the safe area and the system adds each side's inset on top; a panel anchored to
  a control reads that control's MEASURED frame (the `+`, the model pill), never a sum of
  paddings.
- **On a phone it never engages.** In portrait every phone is narrower than the band.
  In landscape a phone is WIDER (a Pro Max leaves ~832pt) but compact in height, and
  the band is for a tall wide window: `Theme.readingCap(verticalSizeClass:)` lifts the
  cap for a compact height class, and `styles.css` / `deck.css` mirror it with a
  `max-height: 500px` query (iPhones are ≤440pt tall in landscape, the Duo's inner
  display 669pt). The webviews never resize with the keyboard, so typing can't cross
  it. Checked by pixel-diffing master against the branch on iPhone 17 Pro and Pro Max
  in both orientations.

`readingColumnMargins()` reaches every scroll view below it in the environment, so it
only goes on a scroller whose rows host none of their own.

A `List` beside a side column draws its separators short of the row content: rows take
the LARGER of inset and margin per side, but the separator's trailing end takes their
SUM. `View.separatorSpansContent()` pins the separator's trailing end to the row's own
trailing edge; every banded list with separators carries it. On a phone it moves the
trailing end in by the 8pt the system used to run past the content, so both ends sit
24pt from the screen edge.

### Native-app feel

Text selection, the iOS long-press callout, and the grey tap-highlight flash are disabled
globally on `:root` in `styles.css` (`user-select: none` + `-webkit-touch-callout: none` +
`-webkit-tap-highlight-color: transparent`; all three inherit, so `:root` covers the tree),
so the app doesn't feel like a web page. Images also get `-webkit-user-drag: none` so they
can't be drag-ghosted out of the app, and keep the callout off even inside now-selectable
message rows.

Selection/editing is re-enabled ONLY where content is genuinely readable text — the
transcript opts it back in on `.bubble`, `.msg` and `.work-steps` so message content is
copyable, and native `input` / `textarea` equivalents keep their own editing. **If a
control needs selectable text (e.g. tap-to-copy), opt it back in locally with
`user-select: text` rather than lifting the global rule.** The reverse also holds: a
surface that owns its own long-press turns the native callout back OFF locally
(`.bubble.user` does exactly that, so iOS's selection UI doesn't fire at the same ~500ms
and fight the custom copy — see [transcript.md](transcript.md)).

`-webkit-text-size-adjust: 100%` is set for the same "not a web page" reason: WebKit's text
autosizing boosts the font of any WRAPPING block laid out wider than the viewport, and the
code block — allowed to overrun the reading band up to `--code-max-width` — is exactly that
(it rendered ~1.5x, dwarfing the prose beside it). Nothing catches this from inside the
page: an absolutely-positioned measuring probe is its own autosize cluster and reads back
unboosted, and `getComputedStyle` reports the unadjusted size — only a screenshot shows it.
The transcript sets every size deliberately and is never pinch-zoomed, so opt out of the
whole mechanism rather than fight it per-block.

## Recorded deviations

The custom **Liquid Glass** surfaces — the chat composer dock, the project card's dock
(the same `ComposerPill`, since 2026-08-25), the jump-to-latest button, and the Chats
header's compose circle — are a deliberate, recorded departure from the flat
monochrome system (glass is neither flat nor strictly ink-on-paper). They are documented in
[navigation.md](navigation.md), which also holds the constraints they carry (white tint
only, borderless composer pill, bare glass on the discs) and the `glassSurface` shim every
custom glass surface must go through.

With pending interjections the chat composer expands into one borderless white
surface with a soft shadow. The numbered rows and the field share this surface.
The paper plane uses system blue for immediate delivery. Inline removal
confirmation uses the destructive red and preserves the action area's width
so the message keeps its line breaks. The empty queue restores the regular glass pill.

The connection diagnostic console uses indigo, blue, purple and teal stage
labels to distinguish lifecycle, network checks, relay negotiation and direct
transport activity. This scoped diagnostic color exception leaves timestamps
muted and message text in the standard ink color.
