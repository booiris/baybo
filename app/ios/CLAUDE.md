# Baybo iOS

A **SwiftUI app** whose screens, header, and composer are native — so the iOS
keyboard never touches web content — with **only the chat transcript** rendered
in a WKWebView, and the transport/crypto core kept in **Rust behind UniFFI**.

For app behavior the root [`/CLAUDE.md`](../../CLAUDE.md) applies. The visual
system is [`docs/design-system.md`](docs/design-system.md). Everything else is
indexed under [Docs](#docs) below.

## Layout

```
Cargo.toml            — own cargo workspace (root workspace excludes app/ios)
ffi/                  — UniFFI core: transport legs, pairing, keychain, blobs.
                        Exports BayboClient + parsePairQr.
bindgen/              — uniffi-bindgen CLI (separate member so the `cli`
                        feature never unifies into the lib build)
project.yml           — xcodegen spec (the committed source of truth)
App/                  — SwiftUI sources + resources
NotificationExtension/ — NSE Swift sources
web/                  — the transcript-only Vite/React bundle
docs/                 — the subsystem docs indexed below
scripts/              — build-core.sh, build-app.sh, install.mjs, verify-nse.sh
Generated/ Externals/ — build products (gitignored): BayboCore.swift + .xcframework
```

## Build & test

```bash
scripts/build-app.sh             # web → rust xcframework → xcodegen → sim build
scripts/build-app.sh --device --release
node scripts/install.mjs         # archive + export + devicectl install (USB)

cargo nextest run --workspace                            # ffi host tests
cargo clippy --workspace --all-targets --all-features -- -D warnings
(cd web && pnpm lint && pnpm test && pnpm build)         # transcript bundle
```

Two traps that cost time every single loop, and are the reason
[`docs/build.md`](docs/build.md) exists: `build-app.sh` defaults to **sim-only**
and will overwrite a signed device `BayboCore.xcframework` (use `--skip-rust`
for Swift/web iteration), and the Swift tiers need `xcodegen generate` plus a
`build-for-testing` / `test-without-building` pair rather than a plain
`xcodebuild test`. Read [`docs/build.md`](docs/build.md) and
[`docs/testing.md`](docs/testing.md) before running either half by hand.

**`app/ios` is its own cargo workspace and its own pnpm project.** The root
`cargo test --workspace` and the root `frontend` CI job have never covered any
of it. Its CI is its own three jobs — `ios-web` and `ios-core` (ubuntu) and
`ios-sim` (macos-26) — all three ON, each behind the `changes` filter matching
the change it answers for. The repo is public, so all three runners are free;
the filters buy wall-clock and macOS queue slots, not minutes. What they do
**not** reach is a device, and the UI smokes are non-gating — a fourth job,
`ios-ui-smokes`, chained after `ios-sim` on its build; see
[`docs/testing.md`](docs/testing.md).

## Continuity contract (do not change — existing installs depend on it)

**Who this protects.** The only supported upgrade path is `app/ios` → `app/ios`,
and this contract exists for exactly that population: **already-shipped `app/ios`
installs**, which read their own keychain blobs back after an update. Upgrades
from any earlier, retired companion app are out of scope — don't add a compat
shim for one, and don't cite one as a reason for anything. Breaking any bullet
below silently loses a real user's device identity, pairing, and push key — no
error they can act on, no way back but a re-pair.

Every clause is about the **shipped** identity, which only the `Distribution`
configuration builds — `scripts/release.mjs` is alone in building it, and it
re-asserts the whole identity against the exported ipa. `Debug` and `Release`
carry a `.dev` sibling instead (`BAYBO_BUNDLE_ID` in `project.yml`), so a local
`node scripts/install.mjs` lands **beside** the App Store app rather than
replacing it; see [Local vs shipped identity](#local-vs-shipped-identity) below.

- Bundle ids `com.baybo.app` / `com.baybo.app.NotificationExtension`; team
  `KLK5BP5YS6`.
- `keychain-access-groups`: `$(AppIdentifierPrefix)com.baybo.app` stays the
  FIRST (only) entry — the five app-private keychain items live in the default
  group, which is the first entitlement entry — and the list stays ONE entry,
  because a groupless query searches every ENTITLED group, not just the default
  one. A second entry would let whatever holds it read and delete the other
  app's items.
- Keychain items set **no `kSecAttrService`** (a query with any service string
  finds nothing). Accounts: `baybo.push-key.<bid>` (shared group,
  AfterFirstUnlock), `baybo.paired-gateway`, `baybo.device-identity`,
  `baybo.device-sign-key` (never deleted), `baybo.direct-credentials`,
  `baybo.active-binding` (all ThisDeviceOnly). What is frozen in
  `ffi/src/keychain.rs` is every input to item IDENTITY — account names, the
  absent `kSecAttrService`, the access group, the accessibility class. Change one
  and an existing install stops finding its own items. What is frozen is the
  VALUE, not where it is read from: the group moved from a compile-time constant
  to the app's own `BayboKeychainAccessGroup` Info key, and the shipped app
  resolves the same string it always did (see
  [Local vs shipped identity](#local-vs-shipped-identity)). (Error handling is not
  identity and is fair game: a read distinguishes `errSecItemNotFound` from a
  failure precisely so a transient one can't be mistaken for absence — see
  `classify_read`.)
- The `PairedRecord` / `DirectCredentials` JSON field names ARE the on-keychain
  byte format, shared with every already-shipped install. Renaming one is not a
  refactor — it silently loses the gateway binding of every device that
  upgrades. The golden-JSON tests in `ffi/` are what stands in the way.
  `server_key` is required; a record without it is signed out and must log in
  again rather than entering a non-canonical cache namespace.
- Durable app caches live under
  `Application Support/baybo/servers/gateway-<Noise-static-public-key>/`.
  Logout unloads that namespace but never deletes it; binding the same gateway
  restores it.
- NSE `Info.plist` key `BayboKeychainAccessGroup`; push payload/decrypt
  contract unchanged (see
  [`docs/modules/mobile/relay-push-security.md`](../../docs/modules/mobile/relay-push-security.md)
  § Notify flow and
  [`docs/modules/mobile/companion.md`](../../docs/modules/mobile/companion.md)
  § Push preview).
- APNs environment comes from the shared `BAYBO_APNS_ENVIRONMENT` build setting:
  it expands into both the signed `aps-environment` entitlement and the app's
  `BayboApnsEnvironment` Info key, which Swift passes through
  `ClientConfig.apnsEnv`. Never infer it from Swift `DEBUG` or Rust
  `cfg!(debug_assertions)` — optimization and signing environment are independent.

### Local vs shipped identity

`BAYBO_BUNDLE_ID` in `project.yml` is the one switch: `com.baybo.app` under
`Distribution`, `com.baybo.app.dev` everywhere else, with `BAYBO_DISPLAY_NAME`
following it so the two are told apart on the home screen. It reaches the app's
bundle id, the NSE's, the `keychain-access-groups` entitlement on both, and the
`BayboKeychainAccessGroup` Info key on both — one variable, and every identity
downstream of it moves together.

**The keychain group is resolved at RUNTIME, off that Info key, and it has to
be.** One xcframework serves every configuration, so a group compiled into the
core (`option_env!`, which is what this used to be) can only ever name one app.
That leaves no good option for a build with a different bundle id: entitle it to
the shipped group and it can store its push key — but every app-private item
goes through a query with NO access group, and a groupless query searches every
group the app is entitled to, so it would also read the shipped install's device
identity, pairing and sign key, and delete them on its next unpair. Entitle it
only to its own group and `store_push_key` fails, which aborts pairing outright
(`persist push key` is a `?`). Reading the group off the app's own Info key —
which is how the NSE has always found it — removes the choice: each build sits
in exactly one group of its own, and the shipped app resolves the identical
value it always has. `ffi/build.rs`'s baked-in value survives as the fallback
for embedders with no USABLE key — host tests, and any unsigned build, where
`$(AppIdentifierPrefix)` never expanded and the key is a bare leading dot.
(`verify-nse.sh` is not one of those: it patches the key in both plists so the
runtime path is what it tests.)
`keychain::access_group_rule` is that decision as a pure function, pinned by
host tests including the unsigned-build case where `$(AppIdentifierPrefix)`
never expanded.

Everything else is deliberately NOT per-configuration: the app group
`group.com.baybo.app`, the keychain account names, and the push payload
contract are identical in both.

Two things a local build needs that a shipped one does not:

- **`-allowProvisioningUpdates`** on every device-signing `xcodebuild`
  (`scripts/install.mjs`, and `build-app.sh`'s `--device` path). The local
  bundle id is an App ID that does not exist until someone builds it, and its
  Push Notifications + App Groups capabilities have to be registered; without
  the flag xcodebuild may not reach the portal, falls back to the team wildcard
  profile, and dies with *"doesn't include the App Groups capability"* before it
  compiles anything. The first such build needs a signed-in Apple ID and may
  prompt for 2FA, so run it from a GUI session. Simulator builds sign locally
  and never consult a profile.
- **Nothing carried over.** The local app is a fresh install: its own container,
  its own keychain group, not signed in, not paired. Push to it needs the
  relay's APNs `topic` pointed at the `.dev` id, and a relay serves one topic,
  so push works on one of the two at a time.

A phone that has been carrying local builds under `com.baybo.app` is holding the
App Store app's slot: delete that one and install from the App Store to get the
real app back.

`scripts/release.mjs` re-asserts the whole shipped identity — bundle ids,
display name, the Info key's group, and that the SIGNED entitlement carries
exactly one keychain group — against the archive and the exported ipa, so none
of this can travel the wrong way.

## Docs

Read the doc for the area you are about to change, BEFORE you change it. Each
one is scar tissue: most of its sentences exist because the obvious alternative
was tried and failed, and several name a bug that shipped once already.

- [`docs/build.md`](docs/build.md) — build order, device slices, xcframework
  signing, and the sim-loop clobber trap.
- [`docs/testing.md`](docs/testing.md) — the four test tiers, the
  `BayboUITestCase` launch contract, CI's two jobs and their path filter, every
  `-baybo-*` demo flag for headless UI verification, and the device checklist.
- [`docs/design-system.md`](docs/design-system.md) — the visual system:
  monochrome soft line minimalism, the tokens (mirrored in `web/src/styles.css`
  and `App/Support/Theme.swift`), and the deliberate divergence from
  `app/web`'s brutalism.
- [`docs/navigation.md`](docs/navigation.md) — the tabbed home shell, the outer
  `NavigationStack`, the interactive-pop gesture and its velocity clamp, and
  Liquid Glass on an 18.0 deployment target.
- [`docs/chat-list.md`](docs/chat-list.md) — `SessionIndex`, live unread, the
  pending question and approval mark, the app-icon badge, and push-tap routing.
- [`docs/connection.md`](docs/connection.md) — the chat-leg connection
  supervisor (one loop owns dial/death/subscription state), the `LegDialer`
  seam, the send gate, the ack judgment, and the Swift `connState`
  continuations. Shaped by the 2026-08-16 cold-start send black hole; read it
  before touching `ffi/src/transport/` or the ChatStore dial paths.
- [`docs/transcript.md`](docs/transcript.md) — the one reused WKWebView, store
  lifecycle and offscreen frame buffering, the native ⇄ web bridge, the keyboard
  inset, markdown/LaTeX rendering, and the message index.
- [`docs/attachments.md`](docs/attachments.md) — file cards, the image viewer,
  the native audio engine, and video tiles.
- [`docs/sync-and-outbox.md`](docs/sync-and-outbox.md) — sync-protocol v2 on the
  client, transcript mirror retention (**do not re-add a sweeper**), and the
  persisted send outbox. Read
  [`docs/sync-protocol.md`](../../docs/sync-protocol.md) first.
- [`docs/model-picker.md`](docs/model-picker.md) — the header capsule, the
  hand-rolled menu panel, and the per-session `(entry, model, effort)` pin.
- [`docs/approvals.md`](docs/approvals.md) — inline questions, the native
  tool-approval card and pending prompt recovery.
- [`docs/projects.md`](docs/projects.md) — the Projects tab: the cards root,
  the one-stage-at-a-time board, the Waiting-on-you strip, the Move sheet's
  consequence rows, the card page (a third webview), its mirrors and warm
  renderer pool, and its run transcripts.
- [`docs/deck.md`](docs/deck.md) — the iOS half of Deck;
  [`docs/modules/deck.md`](../../docs/modules/deck.md) is the design's source of
  truth.
- [`docs/subagents.md`](docs/subagents.md) — the header's `Subagents` entry, the
  three GET-only gateway routes behind it, the lineage-scoped readability
  predicate, and the read-only child transcript (second webview, no mirror).

## Known gaps / follow-ups

- ~~Native chrome uses SF Mono~~ — Space Mono is bundled
  (`App/Resources/Fonts`, OFL) and registered via `UIAppFonts`; `Theme.mono`
  serves it with a system-face fallback.
- Voice input has no composer affordance — the mic placeholder button was
  removed with the Liquid Glass restyle. Wiring real capture later means
  re-adding the button, not just filling in a handler.
- The Projects tab has no device pass yet — every tier is simulator-only. The
  comment field's `@` mention strip is the piece that most wants hardware: it
  reads the caret off the focused UIKit document and holds itself back while an
  IME composition is open, so a Chinese keyboard is what would find its edges.
- iPhone Duo (foldable, iOS 27.1): native adaptation started — one reading width
  (`Theme.readingWidth`, see [`docs/design-system.md`](docs/design-system.md#the-reading-band)),
  measured panel anchors and heights, window-sized approval detail, form-sheet sizing,
  a scanner that tells a busy camera from a denied one, and header controls that move
  into a screen's side column (the side rail, see
  [`docs/navigation.md`](docs/navigation.md#the-side-rail--appsupportsiderailswift)).
  The inner display turns the Chats tab into a split view — the list beside the
  docked conversation, as on the web (see
  [`docs/navigation.md`](docs/navigation.md#the-split-view--appscreenschatsplitviewswift)).
  The outer and inner displays, Split View (either half) and fold/unfold scroll
  anchoring have been checked on the iPhone Duo simulator (iOS 27.1); unfolding still
  drifts the transcript 24–76pt (see [`docs/transcript.md`](docs/transcript.md)).
  No device pass yet, and the hinge API is unused.
