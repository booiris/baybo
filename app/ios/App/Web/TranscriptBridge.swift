import Combine
import Foundation
import UIKit
import WebKit

/// The Swift half of the transcript bridge (the JS half lives in
/// `web/src/bridge.ts` — the contract is documented there and in
/// docs; keep the two in sync).
///
/// Native→web calls are `window.baybo.*` evaluations, buffered until the web
/// side posts `ready` (the bundle installs `window.baybo` synchronously, but
/// eval before the page commits would vanish). Web→native messages arrive on
/// the `baybo` script message handler as `{ type: ... }` objects.
@MainActor
final class TranscriptBridge: NSObject, ObservableObject, WebMediaSink, BottomInsetSink {
    static let messageHandlerName = "baybo"
    static let toolHandlerName = "toolCallDetail"

    private weak var store: (any TranscriptTarget)?			
    weak var webView: WKWebView? {
        didSet {
            if hasComposer, let webView {
                keyboardMotion = TranscriptKeyboardMotion(scroll: webView.scrollView)
            } else {
                keyboardMotion = nil
            }
        }
    }
    private var keyboardMotion: TranscriptKeyboardMotion?
    private weak var positionedComposerAnchor: UIView?
    private(set) var ready = false
    /// Calls buffered until the page posts `ready`. Readable (like `ready`) so a
    /// test can see what the bridge decided to send without standing up a
    /// WKWebView — which is the only way to observe a push that has no other
    /// effect on the Swift side.
    private(set) var pending: [String] = []
    private var turnScript: String?
    /// Which conversation the mounted page is rendering. Held here rather than
    /// read off `store` because `store` is weak: the LRU can evict and
    /// deallocate a session's store while its transcript is still the page in
    /// the webview, and `<Transcript>` is keyed on the session id — so a
    /// re-entry that re-inits the SAME id does not remount the React tree, and
    /// a resync that skipped the reload here would leave the stale rows up.
    private(set) var shownSessionId: String?
    /// Refuse mirror writes until the rebuilt page is up. The outgoing
    /// document's `pagehide` flushes its debounced `persist`, which would write
    /// back the very state the resync just deleted — and `deliverInit` would
    /// then restore it.
    private var discardPersist = false
    private var lastBottomInset = Int.min
    // Geometry can precede the incoming onAppear or outlive the outgoing one.
    private var composerTops: [ObjectIdentifier: CGFloat] = [:]
    private let composerAnchors = NSMapTable<AnyObject, UIView>.weakToWeakObjects()
    private let hasComposer: Bool
    /// Mirror of the web transcript's `showJump` state — drives the native
    /// glass jump-to-latest button above the composer.
    @Published private(set) var jumpVisible = false
    /// The header's message index, mirrored from the transcript's `outline`
    /// post — the user's own sends, each with the agent's reply as a gloss. The
    /// web side owns the derivation (it alone sees this device's optimistic and
    /// offline bubbles); this side only renders and jumps.
    @Published private(set) var outline: [OutlineEntry] = []
    @Published private(set) var outlineHasMoreOlder = false
    @Published private(set) var outlineLoadingOlder = false
    /// The outline payload failed to decode — a contract break on the far side
    /// of a seam whose marshalling fails silently. The header button is
    /// PERMANENT and stays put; this only changes what the empty sheet says,
    /// so a thread full of messages is never told "you have never sent one".
    /// (It replaces an older gate that hid the button below three entries; the
    /// button's position is worth more than the gate ever was.)
    @Published private(set) var outlineFailed = false
    /// The entry the transcript is currently parked on, so the sheet can mark
    /// where the reader already is.
    @Published private(set) var outlineHereId: String?
    /// This conversation has delegated to at least one subagent, derived from
    /// the rendered rows rather than fetched — the web side sees a
    /// `spawn_subagent` work step and says so, which costs no network and is
    /// correct offline. Latches within a session (a page of history with no
    /// spawn must not retract the header entry); `resetOutline` clears it when
    /// the webview changes conversation.
    @Published private(set) var subagentsPresent = false
    /// The chat uncovers the shared webview once its own session posts `shown`.
    @Published private(set) var contentVisible = false
    /// A `restoreReadingPosition` on this page has finished (parked, or the
    /// row could not be found). What a staged replacement waits for before it
    /// is swapped in front of the reader.
    @Published private(set) var readingPositionSettled = false
    /// An agent-authored HTML iframe is expanded over the transcript. Native
    /// hides its header/composer while true; the close control lives in the
    /// trusted parent document, never inside the untrusted iframe.
    @Published private(set) var htmlPreviewMaximized = false

    /// Live language pushes. Held by the BRIDGE rather than wired per screen
    /// because every transcript webview needs it and there are three of them —
    /// the chat, the subagent child transcript, and a project run — each with
    /// its own bridge, so a `.onChange` on one screen fixes one of them and
    /// leaves the next author to remember. The other reason is that `init` is
    /// the only other thing that carries the language, and `retarget` skips it
    /// when the store is unchanged: re-entering the SAME conversation after a
    /// toggle would re-render every native string and none of the web ones.
    private var languageWatch: AnyCancellable?

    init(store: any TranscriptTarget, hasComposer: Bool = true) {
        self.store = store
        self.hasComposer = hasComposer
        shownSessionId = store.sessionId
        super.init()
        store.attachBridge(self)
        // `dropFirst`: `@Published` replays the current value on subscribe, and
        // `deliverInit` already carries it — only CHANGES are news here.
        languageWatch = Lang.shared.$code.dropFirst().sink { [weak self] code in
            self?.setLanguage(code)
        }
    }

    func retarget(to newStore: any TranscriptTarget) {
        reviveIfParked()
        WebLifecycleLog.note(.transcript, store === newStore ? "reattach (ready=\(ready))" : "retarget (ready=\(ready))")
        if store === newStore {
            newStore.attachBridge(self)
        } else {
            keyboardMotion?.reset()
            collapseHtmlPreview()
            // A DIFFERENT store for the same conversation (the LRU evicted this
            // session's store and re-opening minted a fresh one) keeps the very
            // same React tree — `<Transcript>` is keyed on `sessionId`, so `init`
            // re-renders nothing and the outline effect never re-fires. Clearing
            // the index there would blank it with nothing left to re-post it.
            let sameSession = shownSessionId == newStore.sessionId
            if let old = store {
                if ready { call("flushPersist", "") }
                old.detachBridge(self)
            }
            store = newStore
            positionedComposerAnchor = nil
            if !sameSession { contentVisible = false }
            if ready {
                deliverInit()
            } else {
                // ready initializes the current target before draining pending.
                // A send queued for the previous target must never follow it.
                if !sameSession { pending.removeAll() }
                shownSessionId = newStore.sessionId
            }
            newStore.attachBridge(self)
            lastBottomInset = Int.min
            pushBottomInset()
            jumpVisible = false
            if !sameSession { resetOutline() }
        }
        // Last, so the re-seeded bubbles land at the tail — where an optimistic
        // send always sits — behind whatever the attach just flushed. Skipped
        // while the page is still loading: those calls would only queue in
        // `pending`, and the `ready` that flushes them re-seeds again — the same
        // work twice, arriving before the web side has committed the first pass
        // and can recognise it.
        if ready { newStore.replayUnconfirmedSends(to: self) }
    }

    /// The other half of `subagentsPresent`. The web side only sees the rows it
    /// has LOADED, and the spawning turn leaves that window routinely (a
    /// REPLACE rebuilds from the newest page), so entering a conversation also
    /// asks the gateway once. Latching here rather than assigning keeps the two
    /// sources OR-ed.
    func noteSubagentsPresent() {
        subagentsPresent = true
    }

    /// ONE webview serves every conversation, so an index left behind renders
    /// over the next session's header — and its rows jump into a thread that no
    /// longer holds them. Safe to call on a page reload too: that remounts the
    /// React tree, whose mount effect posts a fresh outline.
    private func resetOutline() {
        outline = []
        outlineHasMoreOlder = false
        outlineLoadingOlder = false
        outlineFailed = false
        outlineHereId = nil
        subagentsPresent = false
    }

    /// Rebuild the page from scratch — the second half of `ChatStore.resync`,
    /// taken only when the mounted page is that session's. Any other session's
    /// resync needs no reload: its next open re-inits under a different key and
    /// remounts the React tree with the mirror already gone.
    ///
    /// The same load `TranscriptHost.init` performs, so every piece of
    /// in-memory web state dies with the document: the rows, the sync cursor,
    /// and above all the live latches (an open work block, `turnActive`, the
    /// streaming buffer). A "reset yourself" bridge message is deliberately NOT
    /// what this is — it could only clear the state we thought to enumerate,
    /// and state that was not cleared when it should have been is exactly what
    /// the hatch exists to escape.
    ///
    /// The leg is untouched: this session stays subscribed, so frames keep
    /// arriving through the reload (they buffer in `pending` and flush after
    /// the fresh `init`).
    func rebuildIfShowing(_ sessionId: String) {
        guard shownSessionId == sessionId else { return }
        // The mirror was just deleted; a late persist from the dying document
        // would resurrect it.
        discardPersist = true
        reloadDocument()
    }

    /// Back-to-back WebContent deaths, capped (see `CrashReloadBudget`). Past
    /// the cap the page PARKS; `reviveIfParked` buys it one more reload on the
    /// next user-driven edge.
    private var crashBudget = CrashReloadBudget()

    /// The WebContent process died. WebKit will not reload it for us — not
    /// visible, and not offscreen either: implementing the delegate method that
    /// lands here opts the view out of WebKit's automatic recovery (a probe
    /// kept a killed offscreen view's pid at 0 through re-attach and window
    /// toggles until it was reloaded by hand). Without this, `ready` stays
    /// latched true and every call() silently no-ops against a blank page.
    /// Same recovery as `rebuildIfShowing` minus the mirror drop: the mirror
    /// is intact and IS what the fresh `ready`'s init restores (which is also
    /// why `discardPersist` stays false here — a late persist from the dead
    /// process carries the freshest pre-crash state, exactly what the mirror
    /// should hold).
    func contentProcessDied() {
        switch crashBudget.recordDeath() {
        case .reload:
            NSLog("baybo: transcript web content process died; reloading")
            WebLifecycleLog.note(.transcript, "content process died; reloading")
            reloadDocument()
        case .park:
            NSLog("baybo: transcript web content process died again; parking until revived")
            WebLifecycleLog.note(.transcript, "content process died again; parked")
            park()
        }
    }

    /// A parked page has no live document to talk to, so `call()` drops
    /// instead of buffering: nothing would ever flush `pending`, and the reload
    /// that ends the park re-inits from the store and mirror and re-runs the
    /// mount sync, which re-derives everything a dropped call carried.
    private func park() {
        ready = false
        pending.removeAll()
        htmlPreviewMaximized = false
    }

    /// Where the reader is parked in this page's history, as the page's JSON
    /// `ReadingPosition` — nil while they follow the newest edge, or when there
    /// is no live page to ask. Read off a page about to be replaced
    /// (`AppStore.recycleWebHostsIfStale`); its JS still runs even when its
    /// paint is what broke.
    func captureReadingPosition(_ done: @escaping (String?) -> Void) {
        guard ready, !crashBudget.parked, let webView else {
            done(nil)
            return
        }
        webView.evaluateJavaScript(
            "window.baybo && window.baybo.readingPosition ? window.baybo.readingPosition() : null"
        ) { result, error in
            if let error {
                NSLog("baybo: reading position eval failed: %@", error.localizedDescription)
                WebLifecycleLog.note(.transcript, "reading position eval failed")
            }
            done(result as? String)
        }
    }

    /// Park the reader where a replaced page left them. The JSON is re-encoded
    /// rather than spliced in as received, so only an object reaches the call.
    func restoreReadingPosition(_ positionJson: String) {
        guard let data = positionJson.data(using: .utf8),
            let object = try? JSONSerialization.jsonObject(with: data),
            object is [String: Any],
            let clean = try? JSONSerialization.data(withJSONObject: object),
            let literal = String(data: clean, encoding: .utf8)
        else { return }
        WebLifecycleLog.note(.transcript, "restoring reading position")
        call("restoreReadingPosition", literal)
    }

    /// A user-driven edge (opening a conversation, returning to the
    /// foreground): a parked page gets one more reload.
    func reviveIfParked() {
        guard crashBudget.revive() else { return }
        NSLog("baybo: transcript reviving parked page")
        WebLifecycleLog.note(.transcript, "revived parked page")
        reloadDocument()
    }

    /// The one reload body both hatches share, so a latch added to one reset
    /// list cannot silently miss the other. What it deliberately does NOT
    /// own is `discardPersist` — whether a late persist from the dying
    /// document is welcome is the one load-bearing difference between the
    /// callers, and it must stay visible at each call site.
    private func reloadDocument() {
        guard let webView, let url = TranscriptSchemeHandler.indexURL else { return }
        keyboardMotion?.reset()
        ready = false
        // Buffered calls target a document about to be destroyed — and one of
        // them may be an `init` carrying state the new document must rebuild
        // for itself.
        pending.removeAll()
        htmlPreviewMaximized = false
        webView.load(URLRequest(url: url))
    }

    func detachCurrent(_ leaving: any TranscriptTarget) {
        composerTops.removeValue(forKey: ObjectIdentifier(leaving))
        // SwiftUI can run the next screen's `onAppear` before this `onDisappear`.
        guard store === leaving else { return }
        positionedComposerAnchor = nil
        keyboardMotion?.reset()
        collapseHtmlPreview()
        call("flushPersist", "")
        store?.detachBridge(self)
    }

    // MARK: - Native → web

    func pushFrame(_ frameJson: String) {
        call("pushFrame", jsonLiteral(frameJson))
    }

    // One WebKit task lets React retire the streamed answer and append the
    // next user bubbles before the browser measures or paints an intermediate tail.
    func pushReply(_ frameJson: String, advancingQueue advance: () -> Void) {
        turnScript = ""
        pushFrame(frameJson)
        advance()
        let script = turnScript
        turnScript = nil
        if let script, !script.isEmpty { deliver(script) }
    }

    func setConnEpoch(_ epoch: Int) {
        call("setConnEpoch", String(epoch))
    }

    /// Ask the webview to run its sync loop (from its own cursor) — the
    /// offscreen-buffer-overflow re-attach edge, where native dropped the live
    /// frames and the durable record must be re-pulled.
    func requestSync() {
        call("requestSync", "")
    }

    func replayUserSend(msgId: String, text: String, attachments: [AttachmentRef]) {
        userSent(msgId: msgId, text: text, attachments: attachments, replay: true)
    }

    func userSent(
        msgId: String, text: String, attachments: [AttachmentRef], automatic: Bool = false, replay: Bool = false
    ) {
        // The previous document's bottom is no longer a keyboard animation target.
        keyboardMotion?.reset()
        let payload: [String: Any] = [
            "automatic": automatic,
            "replay": replay,
            "msgId": msgId,
            "text": text,
            "attachments": attachments.map { ref in
                var dict: [String: Any] = [
                    "kind": kindString(ref.kind),
                    "blob_id": ref.blobId,
                    "mime_type": ref.mimeType,
                    "size": ref.size,
                ]
                if let filename = ref.filename {
                    dict["filename"] = filename
                }
                return dict
            },
        ]
        call("userSent", jsonObjectLiteral(payload))
    }

    /// A send Task errored — flag that optimistic bubble failed (red retry dot),
    /// keyed by the msgId minted in the matching `userSent`.
    func sendFailed(_ msgId: String) {
        call("sendFailed", jsonLiteral(msgId))
    }

    /// The outbox released that send — it is durable, so the transcript may stop
    /// overlaying its optimistic bubble across a REPLACE. The durable row's
    /// ordinal rides along (when the proof carried one) so the bubble gains
    /// sync coverage the echo never gave it.
    func sendConfirmed(_ msgId: String, ordinal: Int64?) {
        call("sendConfirmed", "\(jsonLiteral(msgId)), \(ordinal.map(String.init) ?? "null")")
    }

    func blobResult(id: Int, dataBase64: String?, mimeType: String, error: String?) {
        let payload: [String: Any] = [
            "id": id,
            "dataBase64": dataBase64 as Any,
            "mimeType": mimeType,
            "error": error as Any,
        ]
        call("blobResult", jsonObjectLiteral(payload))
    }

    func retryBlob(id: Int) {
        call("retryBlob", String(id))
    }

    /// One file card's lifecycle step. `loaded`/`total` only ride a `loading`
    /// tick; `error` only a `failed` one.
    func fileState(
        blobId: String, state: String, loaded: UInt64?, total: UInt64?, error: String?
    ) {
        var payload: [String: Any] = ["blobId": blobId, "state": state]
        if let loaded { payload["loaded"] = loaded }
        if let total { payload["total"] = total }
        if let error { payload["error"] = error }
        call("fileState", jsonObjectLiteral(payload))
    }

    /// One audio track's engine state (see `AudioPlayerCenter`): play/pause
    /// flips, 2 Hz position ticks, and the `stopped` reset on end/usurp.
    func audioState(blobId: String, state: String, position: Double, duration: Double) {
        let payload: [String: Any] = [
            "blobId": blobId,
            "state": state,
            "position": position,
            "duration": duration,
        ]
        call("audioState", jsonObjectLiteral(payload))
    }

    /// Answer to `requestVideoPoster`: the poster frame's JPEG bytes plus the
    /// natural size and duration, or `dataBase64: nil` + error.
    func videoPoster(
        id: Int, dataBase64: String?, width: Int, height: Int, durationMs: Int, error: String?
    ) {
        let payload: [String: Any] = [
            "id": id,
            "dataBase64": dataBase64 as Any,
            "width": width,
            "height": height,
            "durationMs": durationMs,
            "error": error as Any,
        ]
        call("videoPoster", jsonObjectLiteral(payload))
    }

    func setLanguage(_ lang: String) {
        call("setLanguage", jsonLiteral(lang))
    }

    /// The composer's top edge in `.global` (window) coordinates. Fires once
    /// per keyboard/composer settle, at the animation START (SwiftUI geometry
    /// jumps to the target). The page commits its spacer height and the native
    /// scroll layer presents the keyboard motion.
    func setComposerTop(_ minYInWindow: CGFloat, for target: any TranscriptTarget, tracksKeyboard: Bool = true) {
        // SwiftUI also measures the dock before its screen enters the window.
        // Only two positions of the same mounted dock describe real motion.
        if target === store && !tracksKeyboard { keyboardMotion?.reset() }
        if target === store, let anchor = composerAnchors.object(forKey: target),
           let window = webView?.window, anchor.window === window, !anchor.bounds.isEmpty {
            if tracksKeyboard, positionedComposerAnchor === anchor, contentVisible,
               let old = composerTops[ObjectIdentifier(target)] {
                keyboardMotion?.move(from: old, to: minYInWindow, with: anchor)
            }
            positionedComposerAnchor = anchor
        }
        composerTops[ObjectIdentifier(target)] = minYInWindow
        pushBottomInset()
    }

    func setComposerAnchor(_ view: UIView, for target: any TranscriptTarget) {
        composerAnchors.setObject(view, forKey: target)
    }

    func inheritComposerGeometry(from other: TranscriptBridge) {
        guard let store, store === other.store,
            let composerTop = other.composerTops[ObjectIdentifier(store)]
        else { return }
        setComposerTop(composerTop, for: store)
    }

    /// Convert the composer edge to the covered-strip height against the
    /// WINDOW bottom (`.global` is window space; UIScreen would over-inset any
    /// non-fullscreen iPad window). Deduped on whole pixels; the dedup — and
    /// the value itself — is replayed from the `ready` handler because a
    /// jetsammed web process silently reloads to a page whose inset var is
    /// back at 0 while the composer geometry never re-fires.
    /// `InsetTrackingWebView` also retries on window attachment and layout.
    func pushBottomInset() {
        guard let store, let px = bottomInset else { return }
        guard px != lastBottomInset else { return }
        lastBottomInset = px
        call("setBottomInset", "\(px),\(jsonLiteral(store.sessionId))")
    }

    var bottomInset: Int? {
        guard hasComposer else { return 0 }
        guard let store, let composerTop = composerTops[ObjectIdentifier(store)],
            let window = webView?.window
        else { return nil }
        return max(0, Int((window.bounds.height - composerTop).rounded()))
    }

    /// A native jump-button tap runs the web side's glide (scroll state and
    /// settle logic live with the scroll container).
    func jumpToLatest() {
        call("jumpToLatest", "")
    }

    /// Park the transcript on one of the user's own messages (an index row tap).
    /// The web side owns the scroll and the ring bloom, as with `jumpToLatest`.
    func jumpToMessage(_ rowId: String) {
        call("jumpToMessage", jsonLiteral(rowId))
    }

    /// Park the transcript on a search hit, addressed BY ORDINAL.
    ///
    /// Not a row id: a user row is keyed by its `platform_msg_id` with the
    /// ordinal carried beside it, so building `m<ordinal>` here would resolve
    /// agent rows and silently miss every user-authored hit — most of what a
    /// search finds.
    ///
    /// Fire-and-forget, and deliberately stateful on the far side. `call`'s
    /// pending queue covers "the webview has not loaded yet", but the ordinary
    /// case is a webview that IS loaded and simply has not paged back far
    /// enough — so the web side holds the request and pages toward it, giving up
    /// against its own budget. Nothing here waits on the outcome.
    func jumpToOrdinal(_ ordinal: Int64) {
        call("jumpToOrdinal", String(ordinal))
    }

    /// Page one more screen of older rows into the thread, so the index can
    /// reach further back than the thread currently holds.
    func outlineLoadOlder() {
        call("outlineLoadOlder", "")
    }

    /// Ask which entry the reader is parked on right now — answered by an
    /// `outlineHere` post. The previous answer is dropped up front: the reply is
    /// a round trip through the web-content process, so a sheet that read the
    /// value as it presented would otherwise scroll to the LAST visit's
    /// position and never correct itself.
    func requestOutlineHere() {
        outlineHereId = nil
        call("requestOutlineHere", "")
    }

    private func collapseHtmlPreview() {
        htmlPreviewMaximized = false
        call("collapseHtmlPreview", "")
    }

    /// The left-edge swipe over a full-screen preview, streamed to the page that
    /// draws it. The pop is held off for the duration (`EdgeSwipeOverride`), so
    /// this is the ONLY thing the gesture can mean while one is up.
    ///
    /// Guarded on the maximized flag rather than fired blind: the flag drops the
    /// instant the web side commits to a dismissal, and a `move` that lands
    /// after that would re-address a box already on its way out.
    func htmlPreviewDragBegin() {
        guard htmlPreviewMaximized else { return }
        call("htmlPreviewDragBegin", "")
    }

    func htmlPreviewDragMove(_ points: CGFloat) {
        guard htmlPreviewMaximized else { return }
        call("htmlPreviewDragMove", String(Int(points.rounded())))
    }

    /// Native judged the release, so native retires the flag — the web echo
    /// that follows is confirmation, not the trigger.
    ///
    /// This is the screen's escape hatch, and it must not depend on the web
    /// process. While the flag is up there is no back button, no composer and
    /// no interactive pop, so every way out of the conversation runs through a
    /// page rendering ARBITRARY agent-authored script. One `while(true)` in
    /// there and a swipe whose dismissal only the page can conclude would leave
    /// nothing but a force-quit. (A jetsammed web process heals itself — the
    /// reload's `ready` clears the flag — but a wedged one never does.)
    /// Behaviour-neutral on the happy path: the page posts `false` at the very
    /// start of its exit animation anyway, i.e. this same instant.
    func htmlPreviewDragEnd(dismiss: Bool) {
        guard htmlPreviewMaximized else { return }
        call("htmlPreviewDragEnd", dismiss ? "true" : "false")
        if dismiss { htmlPreviewMaximized = false }
    }

    #if DEBUG
        /// `-baybo-demo-jump`: 4s in, shove the document off the newest edge from
        /// inside the page — the REAL window scroll → showJump → `jumpVisible`
        /// mirror fires — then 3s later run the native jump path. The glass
        /// button's full round trip, screenshot-verifiable headlessly (pair
        /// with -baybo-open-chat -baybo-demo-frames). Scrolls the MAIN FRAME
        /// (the single scroller); `.chat-log` no longer scrolls.
        func startDemoJumpIfRequested() {
            guard ProcessInfo.processInfo.arguments.contains("-baybo-demo-jump") else { return }
            Task { @MainActor in
                try? await Task.sleep(for: .seconds(4))
                evaluate(
                    "window.scrollBy({top: -1400, behavior: 'instant'});"
                )
                try? await Task.sleep(for: .seconds(3))
                jumpToLatest()
            }
        }
    #endif

    private func deliverInit() {
        guard let store else { return }
        shownSessionId = store.sessionId
        let restored: String?
        if store.mirrored {
            restored = TranscriptStore.read(sessionId: store.sessionId)
        } else {
            // A read-only page renders the server's CURRENT truth only. Delete
            // rather than merely skip: installs that viewed this child against
            // an old gateway already hold a mirror full of rows the fixed read
            // path no longer serves, and nothing else would ever remove it.
            TranscriptStore.delete(
                sessionId: store.sessionId, in: SessionIndex.supportDirectory())
            restored = nil
        }
        // The in-app language override (falls back to the device language) —
        // the same source the native chrome renders from, so the two can't
        // diverge.
        let language = Lang.shared.code
        // The inset rides `init` because a separate `setBottomInset` call is a
        // separate evaluation, and the page may commit and pin its first paint
        // between the two.
        let payload = """
            {"language":\(jsonLiteral(language)),\
            "sessionId":\(jsonLiteral(store.sessionId)),\
            "restoredState":\(restored ?? "null"),\
            "connEpoch":\(store.connEpoch),\
            "bottomInset":\(bottomInset.map(String.init) ?? "null"),\
            "expandUnansweredTail":\(store.expandsUnansweredTail)}
            """
        call("init", payload)
    }

    private func call(_ method: String, _ argumentLiteral: String) {
        guard !crashBudget.parked else { return }
        let js = "window.baybo && window.baybo.\(method)(\(argumentLiteral));"
        if turnScript != nil {
            turnScript?.append(js)
        } else {
            deliver(js)
        }
    }

    private func deliver(_ js: String) {
        guard ready, webView != nil else {
            pending.append(js)
            return
        }
        evaluate(js)
    }

    private func flushPending() {
        for js in pending {
            evaluate(js)
        }
        pending.removeAll()
    }

    /// A thrown exception inside an evaluated call surfaces ONLY through the
    /// completion handler (window.onerror never sees it) — log it, or bridge
    /// failures are invisible.
    private func evaluate(_ js: String) {
        webView?.evaluateJavaScript(js) { _, error in
            if let error {
                NSLog("baybo: bridge eval failed: %@", error.localizedDescription)
            }
        }
    }

    private func kindString(_ kind: AttachmentKind) -> String {
        switch kind {
        case .image: return "image"
        case .audio: return "audio"
        case .file: return "file"
        }
    }

    /// A Swift string as a JS string literal (JSON-escaped).
    private func jsonLiteral(_ value: String) -> String {
        guard let data = try? JSONSerialization.data(withJSONObject: [value]),
            let wrapped = String(data: data, encoding: .utf8)
        else {
            return "\"\""
        }
        // Strip the array brackets that made the fragment serializable.
        return String(wrapped.dropFirst().dropLast())
    }

    private func jsonObjectLiteral(_ object: [String: Any]) -> String {
        guard let data = try? JSONSerialization.data(withJSONObject: object),
            let json = String(data: data, encoding: .utf8)
        else {
            return "{}"
        }
        return json
    }
}

extension TranscriptBridge: TranscriptSurface {}

// MARK: - Web → native

extension TranscriptBridge: WKScriptMessageHandlerWithReply {
    func userContentController(
        _ userContentController: WKUserContentController,
        didReceive message: WKScriptMessage,
        replyHandler: @escaping @MainActor (Any?, String?) -> Void
    ) {
        let unavailable = "Tool details unavailable"
        guard message.frameInfo.isMainFrame, message.name == Self.toolHandlerName,
            let body = message.body as? [String: Any]
        else {
            replyHandler(nil, unavailable)
            return
        }
        Task {
            let json = await toolCallDetail(body)
            replyHandler(json, json == nil ? unavailable : nil)
        }
    }

    func toolCallDetail(_ body: [String: Any]) async -> String? {
        guard let sessionId = body["sessionId"] as? String,
            let store, store.sessionId == sessionId, let lookup = store.toolCallLookup,
            let callId = body["callId"] as? String,
            let ordinal = body["messageOrdinal"] as? Int64
        else { return nil }
        let json = try? await lookup.fetch(
            callId: callId, messageOrdinal: ordinal, resultOrdinal: body["resultOrdinal"] as? Int64)
        return self.store === store ? json : nil
    }
}

extension TranscriptBridge: WKScriptMessageHandler {
    nonisolated func userContentController(
        _ userContentController: WKUserContentController,
        didReceive message: WKScriptMessage
    ) {
        // WKScriptMessageHandler always delivers on the main thread; assume the
        // actor rather than re-dispatch so bridge messages keep their order
        // relative to each other and to frame pushes.
        MainActor.assumeIsolated {
            // WKWebView exposes a script handler in every subframe. Agent HTML
            // runs in a sandboxed iframe and must never drive native actions
            // directly; only the trusted transcript main frame owns this seam.
            guard message.frameInfo.isMainFrame,
                message.name == Self.messageHandlerName,
                let body = message.body as? [String: Any],
                let type = body["type"] as? String
            else { return }
            self.handle(type: type, body: body)
        }
    }

    private func handle(type: String, body: [String: Any]) {
        if type != "persist", let target = body["targetId"] as? String, target != store?.sessionId { return }
        if let store, WebMediaDispatch.handle(type: type, body: body, target: store) { return }
        switch type {
        case "ready":
            NSLog("baybo: transcript bridge ready (session=%@)", store?.sessionId ?? "?")
            WebLifecycleLog.note(.transcript, "ready")
            #if DEBUG
                // Freeze the actual animation halfway through for the pixel assertion.
                if ProcessInfo.processInfo.arguments.contains("-baybo-hold-copy-pill") {
                    evaluate("""
                        (() => {
                            const style = document.createElement("style");
                            style.textContent = ".copy-toast { animation-duration: 2s; animation-delay: -1s; animation-play-state: paused; }";
                            document.head.appendChild(style);
                        })();
                        """)
                }
            #endif
            ready = true
            deliverInit()
            flushPending()
            (store as? ChatStore)?.publishQuestionPresentation()
            (store as? ChatStore)?.publishDeferred()
            // Fresh pages reset CSS vars, so replay inset past the dedup.
            lastBottomInset = Int.min
            pushBottomInset()
            jumpVisible = false
            resetOutline()
            contentVisible = !hasComposer && store?.listed == false
            // Queued durability confirms first, then the outbox replay: the
            // confirm retires ids the replay must not re-seed, and neither may
            // sit in `pending` where a rebuild/crash reload would destroy the
            // transcript half of a release whose outbox half already committed.
            store?.flushPendingSendConfirms(to: self)
            // After the flush, so the live frames that arrived during the load
            // keep their arrival order and the re-seeded bubbles land at the
            // tail — where an optimistic send always sits.
            store?.replayUnconfirmedSends(to: self)
            discardPersist = false
            htmlPreviewMaximized = false
        case "questionAction":
            guard let chat = store as? ChatStore, body["targetId"] as? String == chat.sessionId,
                  let data = try? JSONSerialization.data(withJSONObject: body),
                  let action = try? JSONDecoder().decode(QuestionAction.self, from: data) else { return }
            chat.performQuestionAction(action)
        case "readingPositionSettled":
            WebLifecycleLog.note(.transcript, "reading position settled")
            readingPositionSettled = true
        case "shown":
            guard let sessionId = body["sessionId"] as? String, sessionId == store?.sessionId else { return }
            // Deliberately NOT a crash-reload budget re-arm: a page can paint
            // and still re-explode moments later (the white-flash loop), so
            // surviving is proven by time between deaths, not by a paint.
            if !contentVisible { WebLifecycleLog.note(.transcript, "shown") }
            contentVisible = true
        case "sync":
            // The one forward-recovery pull: the webview posts its cursor
            // (`sinceOrdinal` null = baseline) and the page size it elected.
            let since = (body["sinceOrdinal"] as? NSNumber)?.int64Value
            let limit = (body["limit"] as? NSNumber)?.uint32Value ?? 50
            store?.requestSync(sinceOrdinal: since, limit: limit)
        case "mark_read":
            // The viewer has read up to `ordinal` — advance the server chat-list
            // read cursor (`ChatStore.markRead`).
            if let ordinal = (body["ordinal"] as? NSNumber)?.int64Value {
                store?.markRead(ordinal: ordinal)
            }
        case "persist":
            // A resync rebuild is in flight: this is the outgoing document's
            // `pagehide` flush, and honouring it would restore the mirror the
            // hatch just deleted, with exactly the state being thrown away.
            if discardPersist { break }
            // Persist is async and may arrive after the bridge retargets.
            // A bridge whose target opted out of mirroring hosts only such
            // targets (the subagent sheet's own webview), so drop the write for
            // ANY session id — a late flush from the previously shown child
            // must not mint a mirror either. deliverInit's delete is the
            // backstop for a flush that slips through a mid-retarget nil store.
            if let store, !store.mirrored { break }
            if let sessionId = (body["sessionId"] as? String) ?? store?.sessionId,
                let stateJson = body["stateJson"] as? String
            {
                TranscriptStore.write(sessionId: sessionId, stateJson: stateJson)
            }
        case "fetchHistory":
            let before = (body["beforeOrdinal"] as? NSNumber)?.int64Value
            let limit = (body["limit"] as? NSNumber)?.uint32Value ?? 50
            store?.fetchHistory(beforeOrdinal: before, limit: limit)
        case "retry":
            // The failed-bubble dot was tapped. The webview carries the payload
            // (so retry survives an eviction/relaunch that rebuilt the bubble);
            // reuse the msgId so the resend is idempotent.
            if let msgId = body["msgId"] as? String,
                let text = body["text"] as? String
            {
                store?.retrySend(
                    msgId: msgId, text: text, attachments: parseAttachments(body["attachments"]))
            }
        case "jumpVisible":
            guard let sessionId = body["sessionId"] as? String, sessionId == store?.sessionId else { return }
            jumpVisible = (body["visible"] as? Bool) ?? false
        case "outline":
            outlineHasMoreOlder = (body["hasMoreOlder"] as? Bool) ?? false
            outlineLoadingOlder = (body["loadingOlder"] as? Bool) ?? false
            if let entries = body["entries"],
                let data = try? JSONSerialization.data(withJSONObject: entries),
                let decoded = try? JSONDecoder().decode([OutlineEntry].self, from: data)
            {
                outline = decoded
                outlineFailed = false
            } else {
                // Keeping the previous rows would leave the sheet offering jumps
                // into a thread that has moved on — an empty index is honest.
                // But an empty index and a BROKEN one read identically to the
                // reader, and only one of them is their own fault, so the sheet
                // is told which happened.
                NSLog("baybo: outline decode failed")
                outline = []
                outlineFailed = true
            }
        case "outlineHere":
            outlineHereId = body["rowId"] as? String
        case "subagents":
            // OR, never assignment: the flag is a latch (see the property), and
            // the REST backstop below can also raise it for spawns that never
            // scrolled into the loaded window.
            if (body["present"] as? Bool) ?? false {
                subagentsPresent = true
            }
        case "htmlPreviewMaximized":
            htmlPreviewMaximized = (body["maximized"] as? Bool) ?? false
        case "openUrl":
            // Markdown links leave the app for the system browser — navigating
            // the transcript webview itself would replace the thread.
            if let raw = body["url"] as? String,
                let url = URL(string: raw),
                let scheme = url.scheme?.lowercased(),
                scheme == "http" || scheme == "https"
            {
                UIApplication.shared.open(url)
            }
        case "copy":
            // A user-bubble long-press. Native owns the write: a WKWebView
            // rejects `navigator.clipboard` outside a live gesture (the web
            // timer has none), and only native can fire the confirming haptic.
            if let text = body["text"] as? String, !text.isEmpty {
                UIPasteboard.general.string = text
                UIImpactFeedbackGenerator(style: .medium).impactOccurred()
            }
        case "log":
            let level = body["level"] as? String ?? "info"
            let message = body["message"] as? String ?? ""
            NSLog("baybo[web:%@]: %@", level, message)
        default:
            break
        }
    }

    /// Reconstruct `[AttachmentRef]` from the webview's wire attachments (the
    /// snake_case shape `userSent` posts) for a retry. Drops any entry missing
    /// its blob id / mime — a malformed item can't be re-enqueued.
    private func parseAttachments(_ raw: Any?) -> [AttachmentRef] {
        guard let items = raw as? [[String: Any]] else { return [] }
        return items.compactMap { item in
            guard let blobId = item["blob_id"] as? String,
                let mimeType = item["mime_type"] as? String
            else { return nil }
            return AttachmentRef(
                kind: attachmentKind(item["kind"] as? String),
                blobId: blobId,
                mimeType: mimeType,
                size: (item["size"] as? NSNumber)?.uint32Value ?? 0,
                filename: item["filename"] as? String)
        }
    }

    private func attachmentKind(_ raw: String?) -> AttachmentKind {
        switch raw {
        case "image": return .image
        case "audio": return .audio
        default: return .file
        }
    }
}
