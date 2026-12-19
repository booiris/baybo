import AVFoundation
import SwiftUI
import UIKit
import UniformTypeIdentifiers

/// A file attachment sitting in the app's temp dir, ready for QuickLook or the
/// share sheet. Identified by its URL so `.sheet(item:)` re-presents when the
/// user taps a different file.
struct FilePreview: Identifiable {
    let url: URL
    var id: URL { url }
}

/// A downloaded video the user tapped, materialised on disk and awaiting the
/// native full-screen player. Identified by blob id so `.fullScreenCover(item:)`
/// re-presents when a different video is tapped.
struct VideoPlayback: Identifiable {
    let id: String
    let url: URL
}

/// Bridges the core's `BlobProgress` callback (a tokio worker) onto the main
/// actor. The core already rate-limits the ticks.
final class BlobProgressForwarder: BlobProgress, @unchecked Sendable {
    private let onTick: @MainActor (UInt64, UInt64?) -> Void

    init(onTick: @escaping @MainActor (UInt64, UInt64?) -> Void) {
        self.onTick = onTick
    }

    func onProgress(downloaded: UInt64, total: UInt64?) {
        Task { @MainActor in onTick(downloaded, total) }
    }
}

/// The slice of the shared transcript webview the resync path drives
/// (`TranscriptBridge` is the only conformer). A protocol because both callers
/// reach it from OUTSIDE a chat visit — the list's long-press menu, and the
/// bridge's own mount edges — where the store may hold no bridge at all, and
/// because the re-seeded bubbles' order and failed state are the contract worth
/// pinning without standing up a `WKWebView`.
@MainActor
protocol TranscriptSurface: AnyObject {
    func userSent(msgId: String, text: String, attachments: [AttachmentRef])
    func sendFailed(_ msgId: String)
    /// The return leg of `userSent`: this outbox no longer owes that send. The
    /// webview keeps the ids it was handed so its REPLACE-overlay knows which
    /// bubbles no page can carry yet (`applySyncReplace`), and it cannot infer
    /// the release on its own — the proof native acts on is often a per-key
    /// point lookup that never touches a frame, and even the sync-page proof is
    /// unreachable for an ordinary send, whose ordinal the turn's reply has
    /// already carried the cursor past.
    ///
    /// `ordinal` is the durable row's, when the proof carried one (a sync-page
    /// row or the point lookup — both do). Retiring the id alone would leave
    /// the row with NO keep predicate: the echo never stamps an ordinal, so the
    /// next REPLACE whose page lacks the row (the point-lookup release ships no
    /// page at all) would delete the very bubble the release just proved
    /// durable. The stamp files it under the ceiling rule instead.
    func sendConfirmed(_ msgId: String, ordinal: Int64?)
    func rebuildIfShowing(_ sessionId: String)
}

/// The chat screen's connection state machine + send path — the native owner of
/// everything the webview's reconnect effect used to do (App.tsx 903-984).
///
/// Contract preserved from the web implementation:
/// * `offline` has exactly one trigger: a failed dial. An unsolicited pump
///   death (`onDisconnected`) flips back to `connecting` and schedules a
///   backoff redial; deliberate disconnect never fires the callback.
/// * Foreground reconnects are debounced (400ms) and coalesce with the dial
///   already in flight (the core's registry also coalesces).
/// * A dial generation guards late callbacks from a superseded sink.
@MainActor
final class ChatStore: ObservableObject, TranscriptTarget {
    enum ConnState {
        case draft
        case connecting
        case connected
        case offline
    }

    static let reconnectBackoff: Duration = .milliseconds(2000)
    static let foregroundDebounce: Duration = .milliseconds(400)
    /// Ceiling on the offscreen frame buffer. A long agent turn on a
    /// backgrounded session streams every delta as a JSON string into
    /// `bufferedFrames`; past this the buffer is dropped and the transcript
    /// refetched on re-attach (`overflowBufferedFrames`) instead of growing
    /// without bound. Generous enough that a normal turn flushes intact.
    static let maxBufferedFrames = 2000
    // Mirrors baybo_channels::STOP_CANCELLED_REPLY_LINE.
    private static let cancelledReplyLine = "Cancelled the in-progress reply"
    private static let idleStopNotice = "Nothing in progress to stop."

    let sessionId: String
    /// Whether this session already exists on the gateway — an existing
    /// conversation (tapped from the list or a push), as opposed to a fresh
    /// compose draft. Gates connecting (a draft stays offline until its first
    /// send) and sync eligibility (a draft has nothing to pull). The webview no
    /// longer needs this: its sync loop runs the same on every open, and a
    /// draft's sync request is simply skipped native-side until the session
    /// exists.
    let listed: Bool
    /// One-shot composer seed for a fresh draft (the Deck "Quick setup"): on
    /// appear `ComposerView` copies it into the field and sends it, then
    /// clears this; nil for every normal open. Not `@Published` — it is read
    /// once at mount, never observed.
    var initialDraft: String?
    @Published private(set) var connState: ConnState {
        didSet {
            watchLegDown()
            if connState != .connected, submittingQuestion != nil { submittingQuestion = nil }
            if connState != oldValue, hasPendingQuestion { publishQuestionPresentation() }
        }
    }
    /// Sustained-disconnect signal behind the header's offline icon. Raw
    /// `connState` can't drive it: a real outage OSCILLATES `connecting ↔
    /// offline` through the retry loop — `offline` is only the 2s gap between
    /// failed dials, and a dead network's dial can hang in `connecting` for
    /// its whole timeout — so an `offline`-gated indicator barely ever showed.
    /// This flips true once the leg has been away from `.connected` for
    /// `legDownDelay` (drafts have no leg to be down), and clears the moment
    /// a dial lands.
    @Published private(set) var legDown = false
    /// A real outage wants seconds of debounce (entry/foreground dials pass
    /// through `.connecting` on every healthy open); a test wants ms.
    var legDownDelay: Duration = .seconds(4)
    private var legDownTask: Task<Void, Never>?
    /// Transient composer notice (send failed / waiting for upload / too large).
    /// Its lifetime is the VISIT, not the writer's, and that is enforced on the
    /// WRITE: a raise is dropped once `chatOpen` is false. Retracting always
    /// lands — taking a line back can never strand one.
    ///
    /// `leaveChat`'s retraction alone could not hold this. Every raise but the
    /// strip's comes from an unstructured `Task` that nothing cancels on leave —
    /// an approval echo that times out seconds later, the pin line a send defers
    /// to its tail, a queued model PUT — so each could land AFTER the retraction
    /// ran; and this store stays cached resident (`AppStore`'s LRU), so the line
    /// then stood in red over the composer on the next visit to the
    /// conversation.
    var notice: String? {
        get { noticeLine }
        set {
            guard chatOpen || newValue == nil else { return }
            // Whoever writes next OWNS the line: a resync banner the user
            // dismissed, or a dial cleared, must not be retracted a second time
            // (by then the line belongs to someone else).
            resyncNoticeOpen = false
            noticeLine = newValue
        }
    }
    @Published private var noticeLine: String?
    /// Whether the dock's line is still the resync banner. Set right after the
    /// raise; the banner announces a rebuild, so the rebuild's own sync answer
    /// is what takes it back (`retractResyncNotice`) — it is never left to
    /// expire on a timer, and `leaveChat` retracts it like any other line.
    private var resyncNoticeOpen = false
    /// Whether this conversation is the one the user is in — the property every
    /// notice write consults. A store exists because a conversation is being
    /// opened, so it starts true; `leaveChat` ends the visit; `attachBridge`
    /// starts the next one (the single transcript webview is aimed at exactly
    /// the conversation on screen, and `ChatScreen.onAppear` re-aims it through
    /// `TranscriptBridge.retarget` on every entry).
    private(set) var chatOpen = true
    /// The composer's unsent DRAFT for this conversation — what the user typed
    /// and the staged attachment strip. Owned by the SESSION, not by the
    /// composer frame: `ChatScreen` docks the composer in a `.safeAreaInset`,
    /// and every `fullScreenCover` it presents — the image viewer, the video
    /// player — tears that inset down and puts it back. A draft whose lifetime
    /// was the frame's therefore lost mid-upload picks to a tap on a transcript
    /// image. Beyond the frame it is `DraftStore` that carries it, so leaving
    /// the conversation and relaunching the app both give it back.
    ///
    /// Materialised on first use and held in an explicit optional rather than a
    /// `lazy var`: `flushDraft` runs for every resident store when the app
    /// leaves the foreground, and a `lazy var` there would build the machine for
    /// conversations nobody has opened — reading their drafts off disk and
    /// starting the uploads those still owe.
    private var composerDraft: ComposerStaging?
    var staging: ComposerStaging {
        if let composerDraft { return composerDraft }
        let made = ComposerStaging(
            host: self, client: client, pasteboard: pasteboard,
            supportDirectory: supportDirectory)
        composerDraft = made
        return made
    }
    /// The attachment engine, shared with the subagent viewer's read-only
    /// store. It publishes nothing; the four `@Published` slots below are this
    /// store's own, and it fills them through the hooks wired in `init`.
    private lazy var media: TranscriptMedia = {
        let media = TranscriptMedia(client: client)
        media.onPreview = { [weak self] in self?.filePreview = $0 }
        media.onShare = { [weak self] in self?.fileShare = $0 }
        media.onViewImage = { [weak self] in self?.viewedImage = $0 }
        media.onPlayVideo = { [weak self] in self?.videoPlayback = $0 }
        return media
    }()
    /// A tapped file attachment, materialised on disk and awaiting presentation.
    @Published var filePreview: FilePreview?
    /// A long-pressed attachment awaiting the system share sheet.
    @Published var fileShare: FilePreview?
    /// A tapped image attachment, decoded and awaiting the full-screen viewer.
    @Published var viewedImage: ImageGallery?
    /// A tapped (downloaded) video attachment, awaiting the full-screen player.
    @Published var videoPlayback: VideoPlayback?
    let interjections: InterjectionQueue
    private enum TurnPhase: Equatable {
        case idle, awaitingStart, working, streaming, awaitingFinalReply, stopped

        var running: Bool { self == .awaitingStart || self == .working || self == .streaming }
    }
    private var turnPhase = TurnPhase.idle {
        willSet {
            // Switching between tool work and streaming leaves the composer's controls unchanged.
            if newValue.running != turnPhase.running
                || (newValue == .awaitingFinalReply) != (turnPhase == .awaitingFinalReply) {
                objectWillChange.send()
            }
        }
    }
    private var awaitingStartIDs: Set<String> = []
    private var turnStart: String?
    private var endedTurnStarts: [String] = []
    private var lastReplyOrdinal: Int64?
    private var startTimeout: Task<Void, Never>?
    private var pendingTransmission: Task<Void, Never>?
    private var removedFromIndex = false
    private var unavailableForQueue: Bool {
        (listed || removedFromIndex) && !index.contains(sessionId: sessionId)
    }

    var needsLiveQueue: Bool {
        !unavailableForQueue && (agentRunning || turnPhase == .awaitingFinalReply)
            && (!interjections.deferred.isEmpty || (!interjections.paused && !interjections.items.isEmpty))
    }

    var canResumeQueue: Bool {
        !hasPendingQuestion && !unavailableForQueue
            && (interjections.paused || (!agentRunning && turnPhase != .awaitingFinalReply))
    }
    var agentRunning: Bool { turnPhase.running }
    var queuesComposerMessages: Bool {
        agentRunning || hasPendingQuestion || waitingForQuestionTurnEnd || interjections.count > 0
    }
    /// Tool calls blocked on this user's decision, oldest first — the composer's
    /// approval card renders the head and counts the rest. Derived NATIVELY from
    /// the frame stream (`pushFrame`), not mirrored from the webview: the
    /// offscreen buffer can overflow and drop frames, and the sync loop restores
    /// rows but not pending prompts, so a web-held queue could lose a card for
    /// the rest of the connection. Publish only when the pending set changes.
    @Published private(set) var pendingApprovals: [PendingApproval] = []
    /// The session's model pin (`last_llm`): the LLM entry name its turns
    /// resolve against, or `nil` to follow the gateway's `default-llm`. Drives
    /// the header pill + picker checkmarks. Written optimistically by
    /// `selectModel`, seeded from the session meta by `refreshModelPin`.
    @Published private(set) var modelPin: String?
    /// The model chosen WITHIN `modelPin`'s entry (a `model_candidates` id),
    /// or `nil` for the entry's default model. Paired with `modelPin`
    /// everywhere; the pill shows this.
    @Published private(set) var modelPinModel: String?
    /// The session's reasoning-effort pin (`last_effort`), or `nil` for the
    /// entry's default effort. Independent of the llm/model pin (applies
    /// whatever entry runs); drives the header's thinking-level checkmark.
    @Published private(set) var modelPinEffort: String?
    /// Whether the pin is trustworthy: a seed fetch succeeded, or the user
    /// picked locally. Until then the pill shows a neutral placeholder — a
    /// listed session whose pin read FAILED (offline open) may well be pinned,
    /// and confidently labelling it with the default entry would misreport
    /// what the next turn runs. A draft starts resolved: it has no remote row,
    /// so its nil pin is authoritative.
    @Published private(set) var modelPinResolved: Bool

    /// Increments on every successful dial; the webview uses it to retry
    /// attachments that raced ahead of the leg going live, and — the sync-loop
    /// reconnect edge — to run one forward-recovery pull (`handleConnEpoch`).
    private(set) var connEpoch = 0
    /// The Rust core. Injected (UniFFI generates `BayboClientProtocol` and
    /// `BayboClient` conforms) so the send/sync/approval machinery can be driven
    /// without a gateway, a tokio runtime, or a keychain.
    private let client: any BayboClientProtocol
    /// The device-local chat-list registry this store records sends/replies into.
    private let index: SessionIndex
    private var remoteSessionEnsured: Bool
    /// The gateway has a row for this session — a draft has nothing to read,
    /// fetch, or mark.
    var hasRemoteSession: Bool { listed || remoteSessionEnsured }
    private var ensureRemoteSessionTask: Task<Void, Error>?
    /// The persisted send outbox (survives relaunch alongside the transcript
    /// mirror). Confirmation is two-stage: the echo proves transport, an
    /// ordinal-stamped row (sync/backfill) proves durability. See sync-v2.
    private let outbox: OutboxStore
    /// The system clipboard, held only to hand on to `staging` (built on first
    /// use, so it cannot take it as an init argument).
    private let pasteboard: any PasteboardReading
    /// Where durable per-session state lives, held for the same reason: the
    /// composer's draft (`DraftStore`) is a sibling of the transcript mirror and
    /// the outbox under this root.
    private let supportDirectory: URL
    /// The pending-approval state machine; `pendingApprovals` is its published
    /// mirror.
    private var approvals = ApprovalQueue()
    private var questions = PendingPromptQueue<PendingQuestion>()
    @Published private(set) var submittingQuestion: String? {
        didSet { publishQuestionPresentation() }
    }
    @Published private(set) var writingQuestionAnswer = false
    private var waitingForQuestionTurnEnd = false
    @Published private(set) var questionDraft: QuestionDraft?
    var hasPendingQuestion: Bool { questionDraft != nil }
    /// Monotonic guard for model-pin traffic: a slow `refreshModelPin` fetch or
    /// an out-of-order PUT failure must never clobber a newer selection.
    private var modelPinEpoch = 0
    /// Coalesces the per-open pin reads; deliberately NOT a once-per-store
    /// latch. This store is cached resident by `AppStore` (LRU), the gateway
    /// broadcasts no frame when another client re-pins the session, and the
    /// open-edge read is therefore the ONLY sync point — latching it off left
    /// the pill stale forever on exactly the most-used sessions.
    private var modelPinFetchInFlight = false
    /// A selection made while the session was still a draft (no remote row to
    /// pin), stamped with the epoch of that pick: a newer selection supersedes
    /// it and the stale PUT is skipped outright — re-sending it could land
    /// AFTER the newer pick's PUT (writes have no wire order) and flip the
    /// gateway back. `entry: nil` means "picked the default back": a draft's
    /// remote pin doesn't exist yet, so there is nothing to create.
    private var pendingModelPin: (entry: String?, model: String?, effort: String?, epoch: Int)?
    /// The last gateway-acknowledged selection (seed fetch or successful PUT)
    /// — what a failed PUT reverts the pill to. Reverting to the previous
    /// DISPLAY value would resurrect a selection the gateway never accepted
    /// (two failures in a row rest on the first failed pick).
    private var confirmedModelPin: (entry: String?, model: String?, effort: String?) = (
        nil, nil, nil
    )
    /// A draft-time pin PUT failed inside `ensureRemoteSession`; the notice is
    /// raised by the send path AFTER the send settles, because the dial path
    /// clears `notice` on its way out (the redial-supersedes-notice contract)
    /// and would wipe one raised here.
    private var draftPinFailed = false
    /// Tail of the serialized pin-PUT chain + how many are queued/in flight.
    /// Every pin write awaits the one before it: two overlapping PUTs have no
    /// wire order (pooled direct connections; the relay replays a silently
    /// failed leg after its first-byte timeout), so the older could land last
    /// and pin the gateway to a pick the pill no longer shows.
    private var modelPutTail: Task<Void, Never>?
    private var modelPutsInFlight = 0
    /// Highest read cursor this resident store has sent or is sending. Sync
    /// completion and the transcript's live-frame callback can report the same
    /// ordinal; one gateway write is enough because the cursor is max-wins.
    private var markedReadOrdinal: Int64?

    /// Accepted floor: sinks below this are muted. Advanced when a dial
    /// actually REPLACES the pump (success) or on deliberate disconnect — NOT
    /// at dial start, so the still-live prior pump keeps rendering through the
    /// redial window (streamed deltas aren't durable rows; dropping them leaves
    /// holes).
    private var generation = 0
    /// Last generation handed to a dial's sink.
    private var issuedGeneration = 0
    /// Highest sink generation that has reported its pump dead. A dial whose
    /// generation is ≤ this must not claim `.connected` on return: the leg it
    /// subscribed on died while the success was still unwinding, and letting
    /// the stale success land would erase the reconnect `pumpDisconnected`
    /// armed — `.connected` has no other exit, so the store would be wedged
    /// until relaunch (the cold-start send black hole of 2026-08-16).
    private var lastDisconnectGeneration = 0
    private var retryTask: Task<Void, Never>?
    private var debounceTask: Task<Void, Never>?
    private var connectTask: Task<Void, Error>?
    /// Fires the outbox retry sweep (10 s no-echo → one blind resend, up to the
    /// 3-transmission cap). Started lazily when the outbox is non-empty.
    private var outboxTimer: Task<Void, Never>?
    /// Recovers a DRAFT whose first send failed offline. A draft has no live leg
    /// and no reconnect loop (`connect`/`scheduleReconnect` are gated off until a
    /// real send commits it), and `ensureRemoteSession` — the network step
    /// `dispatchSend` fails on offline — is exactly what would lift it; the sweep
    /// only runs on a live leg and `resumeStrandedSends` won't fire until the app
    /// is foregrounded. So nothing else re-drives such a send in-session. This
    /// loop retries the draft recovery on a backoff until the draft resolves (the
    /// reconnect machinery + sweep take over) or the outbox drains.
    private var sendRecoveryTask: Task<Void, Never>?
    /// Launch and `didBecomeActive` can both discover the same persisted file.
    /// Keep their adoption work single-flight so they cannot race two lookups or
    /// two local list insertions for one outbox.
    private var persistedSendRecoveryInFlight = false
    private weak var bridge: TranscriptBridge?
    private var bufferedFrames: [String] = []
    /// Durability releases that arrived while no bridge was attached — the
    /// transcript half of `releaseDurable`, owed to the next mount edge. The
    /// outbox half already ran, so nothing re-seeds these ids; without the
    /// queue the live tree a same-session re-entry reuses would keep their
    /// membership (and miss their ordinal stamp) forever.
    private var pendingSendConfirms: [(platformMsgId: String, ordinal: Int64?)] = []
    /// Set when the offscreen buffer overflowed and was dropped: the next
    /// `attachBridge` asks the webview to run its sync loop (from its own
    /// durable cursor) rather than flushing a hole-punched stream. Frames
    /// arriving meanwhile are dropped, not re-buffered.
    private var needsSyncOnAttach = false
    /// `claimConnected` bumped `connEpoch` while no bridge was attached; the
    /// next `attachBridge` delivers it (see there).
    private var connEpochOwed = false
    /// A sync failed while no page was attached; the next `attachBridge`
    /// re-runs the pull in its place.
    private var syncReplyOwed = false

    convenience init(sessionId: String, client: any BayboClientProtocol = Baybo.client) {
        self.init(
            sessionId: sessionId, client: client, index: .shared,
            outbox: OutboxStore(sessionId: sessionId))
    }

    init(
        sessionId: String,
        client: any BayboClientProtocol,
        index: SessionIndex,
        outbox: OutboxStore,
        pasteboard: any PasteboardReading = Pasteboards.launch(),
        supportDirectory: URL = SessionIndex.supportDirectory()
    ) {
        self.sessionId = sessionId
        self.client = client
        self.index = index
        self.outbox = outbox
        interjections = InterjectionQueue(outbox: outbox)
        self.pasteboard = pasteboard
        self.supportDirectory = supportDirectory
        let listed = index.contains(sessionId: sessionId)
        self.listed = listed
        connState = listed ? .connecting : .draft
        remoteSessionEnsured = false
        modelPinResolved = !listed
    }

    // MARK: - Connection lifecycle

    func connectIfNeeded() {
        guard connState != .connected else { return }
        // Persisted-send reconciliation can prove that a former draft exists
        // remotely while correctly leaving it out of the local list. If that
        // session later becomes reachable (for example via an unhide or push),
        // its cached store must be able to connect on the explicit open edge.
        if connState == .draft {
            guard remoteSessionEnsured else { return }
            connState = .connecting
        }
        connect()
    }

    func connect() {
        guard connState != .connected, connState != .draft else { return }
        let task = startConnect()
        Task {
            do {
                try await task.value
            } catch {}
        }
    }

    @discardableResult
    private func startConnect() -> Task<Void, Error> {
        if let connectTask {
            return connectTask
        }
        retryTask?.cancel()
        retryTask = nil
        if connState != .connected {
            connState = .connecting
        }
        // A redial supersedes any lingering transient notice (old contract).
        notice = nil
        issuedGeneration += 1
        let gen = issuedGeneration
        let task = Task {
            defer {
                if issuedGeneration == gen {
                    connectTask = nil
                }
            }
            do {
                try await client.chatConnect(
                    sessionId: sessionId,
                    sink: Sink(store: self, generation: gen)
                )
                claimConnected(gen: gen)
            } catch {
                dialFailed(gen: gen)
                guard gen >= generation else { return }  // superseded: swallowed
                throw error
            }
        }
        connectTask = task
        return task
    }

    /// A dial's success continuation, shared by `startConnect` and the send
    /// slow path — the ONE place `.connected` is written. The claim yields to
    /// a disconnect that superseded the dial (`generation` moved past it) and
    /// to a death report for the leg the dial subscribed on
    /// (`lastDisconnectGeneration`): claiming there would erase the heal
    /// `pumpDisconnected` wrote, and with the callback already consumed
    /// nothing would ever exit `.connected` again. On yield the store stays
    /// `.connecting` with the retry armed.
    private func claimConnected(gen: Int, justSent: String? = nil) {
        guard gen >= generation else { return }  // superseded by disconnect
        guard gen > lastDisconnectGeneration else {
            connState = .connecting
            scheduleRetry()
            return
        }
        // The subscribe is now accepted; only NOW mute older sinks. The
        // server replays no history — the connEpoch bump drives the
        // webview's sync loop (its `handleConnEpoch` → one forward pull).
        generation = gen
        connEpoch += 1
        connState = .connected
        if let bridge {
            bridge.setConnEpoch(connEpoch)
        } else {
            connEpochOwed = true
        }
        // Reconcile the outbox against the reconnect: entries still
        // lacking durability confirmation resend (sync-v2 send path).
        reconcileOutboxOnConnect(justSent: justSent)
    }

    /// A dial's failure continuation — the one place `.offline` is set. A
    /// superseded dial changes nothing: the newer dial owns the state.
    private func dialFailed(gen: Int) {
        guard gen >= generation else { return }
        connState = .offline
        scheduleRetry()
    }

    /// Foreground / visibility signal: debounce, then redial (a no-op when the
    /// live session is healthy — the gateway replays only the gap).
    func scheduleReconnect() {
        guard connState != .draft else { return }
        debounceTask?.cancel()
        debounceTask = Task {
            try? await Task.sleep(for: Self.foregroundDebounce)
            guard !Task.isCancelled else { return }
            connect()
        }
    }

    private func scheduleRetry() {
        retryTask?.cancel()
        retryTask = Task {
            try? await Task.sleep(for: Self.reconnectBackoff)
            guard !Task.isCancelled else { return }
            connect()
        }
    }

    /// Arm/clear the sustained-disconnect debounce on every `connState` edge.
    /// Same-value writes re-enter here (the dial loop re-asserts
    /// `.connecting`), so the armed timer is kept, not restarted — restarting
    /// would let a fast retry loop starve the signal forever.
    private func watchLegDown() {
        switch connState {
        case .connected, .draft:
            legDownTask?.cancel()
            legDownTask = nil
            if legDown { legDown = false }
        case .connecting, .offline:
            guard legDownTask == nil, !legDown else { return }
            legDownTask = Task { [weak self] in
                guard let delay = self?.legDownDelay else { return }
                try? await Task.sleep(for: delay)
                guard !Task.isCancelled, let self else { return }
                self.legDownTask = nil
                if self.connState != .connected, self.connState != .draft {
                    self.legDown = true
                }
            }
        }
    }

    /// The pump died (its own exit, or a reaper delivering on the corpse's
    /// behalf — the FFI guarantees this callback for every unsolicited death).
    private func pumpDisconnected(sessionId: String, generation: Int) {
        guard sessionId == self.sessionId else { return }
        // Recorded before the mute guard: even a superseded sink's death report
        // still tells a dial of that generation not to trust its success.
        lastDisconnectGeneration = max(lastDisconnectGeneration, generation)
        guard generation >= self.generation else { return }
        connState = .connecting
        scheduleRetry()
    }

    private func retireSessionTasks() {
        startTimeout?.cancel()
        startTimeout = nil
        composerDraft?.retire()
        composerDraft = nil
        retryTask?.cancel()
        retryTask = nil
        debounceTask?.cancel()
        debounceTask = nil
        outboxTimer?.cancel()
        outboxTimer = nil
        sendRecoveryTask?.cancel()
        sendRecoveryTask = nil
        connectTask?.cancel()
        connectTask = nil
        legDownTask?.cancel()
        legDownTask = nil
        issuedGeneration += 1
        generation = issuedGeneration
    }

    func disconnect() async {
        connState = remoteSessionEnsured ? .connecting : .draft
        retireSessionTasks()
        await client.chatDisconnect()
    }

    /// LRU eviction: this store is idle and offscreen. Cancel its timers and
    /// drop its gateway sink WITHOUT tearing the shared leg down (unlike
    /// `disconnect`, a binding-wide teardown) — every other subscribed session
    /// stays live. With its timers cancelled the store can deallocate; re-opening
    /// the session mints a fresh one that re-subscribes, and the transcript
    /// mirror + gateway history replay make that a cheap catch-up. The generation
    /// bump mutes any late sink callback that raced the unsubscribe.
    ///
    /// The composer's draft machine is RETIRED first — written out, then made
    /// inert and dropped. Re-opening the conversation builds a fresh one that
    /// reads the draft back off disk; the old one can outlive this store (an
    /// upload Task holds it strongly, and the call itself is not cancellable),
    /// and two live machines over one draft directory is how a sent draft comes
    /// back from the dead. See `ComposerStaging.retire`.
    func evict() async {
        retireSessionTasks()
        await client.chatUnsubscribe(sessionId: sessionId)
    }

    /// The user left this conversation: its `.session` route dropped off
    /// `AppStore.chatPath`. A cover or a sheet OVER the chat is emphatically NOT
    /// this — see `staging`. The visit closes FIRST, so everything the teardown
    /// below stirs up can only retract a line, never raise one.
    ///
    /// Nothing unsent is discarded here. Walking away from a half-written
    /// message is not the same as deciding against it, and the conversation is
    /// one tap away — so the composer's draft is FLUSHED to disk rather than
    /// cleared, and the next visit (this run or the next launch) opens on it.
    /// Only sending it discards it (`ComposerStaging.discardDraft`).
    func leaveChat() {
        chatOpen = false
        writingQuestionAnswer = false
        composerDraft?.leaveConversation()
        retractNotice()
    }

    /// Write the composer's unsent draft now — the app is leaving the
    /// foreground, or this store is about to be dropped. A no-op for a
    /// conversation whose composer was never built, and for one whose draft has
    /// not changed since the last write.
    func flushDraft() {
        composerDraft?.flushDraft()
    }

    /// The conversation is being deleted: its half-written message goes with it,
    /// in memory as well as on disk. The in-memory half is the load-bearing one
    /// — `AppStore.requestDelete` also EVICTS this store, and an eviction
    /// flushes, so a machine still holding the draft would write it back over
    /// the file `SessionIndex.beginHide` had just deleted (and the resurrected
    /// one, having no row, would then read as an unsent new-chat draft).
    func sessionWasHidden() {
        removedFromIndex = true
        interjections.sessionWasHidden()
        discardDraft()
    }

    func discardDraft() {
        composerDraft?.discardDraft()
        DraftStore.delete(key: .chat(sessionId), in: supportDirectory)
    }

    /// The dock's line dies with the VISIT, whoever raised it. The strip retracts
    /// its own (`ComposerStaging.clear` above), but a model-pin, draft-pin, or
    /// approval failure names no tile and so has nothing to take it back. This
    /// only covers what is on the dock at the moment of leaving; everything that
    /// lands after it is refused by the `chatOpen` gate on `notice` itself. The
    /// guard is the one `ComposerView.send` documents — an unconditional write
    /// publishes an `objectWillChange` even when already nil.
    private func retractNotice() {
        guard notice != nil else { return }
        notice = nil
    }

    // MARK: - Resync (the per-session escape hatch)

    /// Throw this conversation's local state away and let the COLD-OPEN path
    /// rebuild it from the gateway. Deliberately not a new synchronisation
    /// routine: a freshly installed device renders the same session correctly
    /// off the same server data, so the reconstruction known to be right is the
    /// one a first open runs — no mirror on disk, a page with no memory, one
    /// baseline sync. Two steps, and nothing else:
    ///
    /// 1. delete the mirror, so `deliverInit` has nothing to restore;
    /// 2. reload the page — but ONLY if the webview is standing on this
    ///    conversation right now (`rebuildIfShowing`), so every in-memory latch
    ///    (an open work block, `turnActive`, the streaming buffer) dies with the
    ///    document rather than being enumerated and cleared. It is the entry
    ///    point that makes step 2 conditional: reached from the chat list, this
    ///    session usually has no page to reload, and the cold open its next
    ///    visit runs IS the rebuild. Reached for the chat the user just backed
    ///    out of, re-entering would reuse the live React tree (`retarget`'s
    ///    same-session early return) and show rows the mirror no longer has —
    ///    so that page has to die now. `transcript` is nil only before the
    ///    webview has booted at all.
    ///
    /// What it does NOT touch: the leg (this session stays subscribed, so an
    /// in-flight turn keeps running and lands its terminal message on the
    /// rebuilt thread), the send outbox (queued and failed sends are re-seeded
    /// onto the rebuilt page by `replayUnconfirmedSends`), and the pending
    /// approvals — those are native, frame-derived, and unanswerable if
    /// dropped: the gate would deny itself five minutes later with the user
    /// never asked.
    func resync(transcript: (any TranscriptSurface)?) {
        index.dropTranscriptMirror(sessionId: sessionId)
        notice = Lang.shared.t("chat.resyncing")
        resyncNoticeOpen = true
        transcript?.rebuildIfShowing(sessionId)
    }

    /// The rebuild's rows are back — take the banner down. Announcing a rebuild
    /// and then leaving the line up once it finished would make the dock lie.
    private func retractResyncNotice() {
        guard resyncNoticeOpen else { return }
        notice = nil
    }

    /// Re-seed the optimistic bubbles for sends the outbox still owns. The
    /// gateway has no row for a queued send, so no sync can bring one back:
    /// without this the user's unsent message silently disappears, and a
    /// `failed` one loses the red dot that is its ONLY retry affordance (the
    /// retry payload lives in the web row).
    ///
    /// Run on EVERY mount edge (`ready` and every bridge attach), never behind a
    /// "a resync just happened" latch. A latch only covers the hatch; the bubbles
    /// go missing whenever the thread the page mounts from is older than the
    /// outbox — a jetsam between the send and the debounced mirror write, a
    /// session whose mirror was never written, a rebased page that dropped the
    /// row. Running it always is safe because the re-seed is IDEMPOTENT: the
    /// webview keys a user bubble by its `platform_msg_id` and drops a
    /// `userSent` for a row it already holds, so a mirror that carries the
    /// bubble takes this as a no-op and only a thread missing it gains one.
    func replayUnconfirmedSends(to transcript: any TranscriptSurface) {
        for entry in unconfirmedSends() where entry.state != .parked {
            transcript.userSent(
                msgId: entry.platformMsgId, text: entry.text,
                attachments: entry.attachments.map(Self.toAttachmentRef))
            if entry.state == .failed { transcript.sendFailed(entry.platformMsgId) }
        }
    }

    /// The outbox's entries oldest first, so the re-seeded bubbles come back in
    /// the order they were sent. Recovery and the retry sweep use the same order.
    func unconfirmedSends() -> [OutboxEntry] {
        outbox.entries().sorted { $0.createdAt < $1.createdAt }
    }

    // MARK: - Bridge lifecycle

    func attachBridge(_ bridge: TranscriptBridge) {
        // The transcript is aimed here, so this conversation is the open one
        // again — a resident store left on a previous visit may raise notices.
        chatOpen = true
        self.bridge = bridge
        defer {
            media.attach(bridge)
            if bridge.ready {
                publishQuestionPresentation()
                publishDeferred()
            }
        }
        // Before the frame flush / sync branch: both are idempotent against a
        // retired send (the replay skips ids the outbox no longer owes). Only
        // onto a READY page — earlier, the calls would park in the bridge's
        // `pending`, which the rebuild/crash reloads destroy; the not-ready
        // case flushes from the bridge's `ready` handler instead.
        if bridge.ready {
            flushPendingSendConfirms(to: bridge)
        }
        // A reconnect claimed while no page was attached. A page that mounts
        // from here learns the epoch from its `init`, but a same-session
        // re-entry does not remount — without this its sync loop never sees
        // the reconnect edge and a thread whose first pull failed offline
        // stays empty after the network is back.
        let owedEpoch = connEpochOwed
        connEpochOwed = false
        let owedSync = syncReplyOwed
        syncReplyOwed = false
        if needsSyncOnAttach {
            needsSyncOnAttach = false
            bufferedFrames.removeAll()
            // The buffer was dropped while offscreen; the webview re-hydrates by
            // running its sync loop from its own durable cursor (which the
            // dropped live frames never advanced) rather than flushing a
            // hole-punched stream.
            if owedEpoch {
                bridge.setConnEpoch(connEpoch)
            } else {
                bridge.requestSync()
            }
            return
        }
        flushBufferedFrames(to: bridge)
        if owedEpoch {
            bridge.setConnEpoch(connEpoch)
        } else if owedSync {
            bridge.requestSync()
        }
    }

    func isAttached(to bridge: TranscriptBridge) -> Bool {
        self.bridge === bridge
    }

    func detachBridge(_ bridge: TranscriptBridge) {
        if self.bridge === bridge {
            self.bridge = nil
        }
        // The engine keeps its own ref — it is the on-screen token three of its
        // handlers refuse to present without.
        media.detach(bridge)
    }

    private func pushFrame(_ frameJson: String) {
        // Passive observers on the same frame stream, parsed once: a user Echo
        // (ordinal-less, matching platform_msg_id) advances the outbox; the
        // turn's terminal assistant `message` updates the chat-list preview in
        // place; approval frames drive the composer's card. They run even while
        // offscreen (bridge nil, buffered) so a reply that lands after the user
        // backs out still updates the list live.
        //
        // They also run AHEAD of the overflow bail below — deliberately. The
        // buffer is the WEBVIEW's replay queue, and dropping it only costs the
        // webview a re-sync; the observers own native state the sync can't
        // rebuild. An approval in particular: `sync_page` carries rows, not
        // pending prompts, and a re-attach doesn't re-Subscribe, so a card
        // dropped here would only return on the next subscription.
        // The reply must reach the transcript before the next optimistic bubble.
        var observed: [String: Any]?
        if let data = frameJson.data(using: .utf8),
            let frame = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        {
            observed = frame
            outboxObserveFrame(frame)
            noteChatListPreview(frame)
            approvalObserveFrame(frame)
            questionObserveFrame(frame)
        }
        // Already overflowed while offscreen: the webview re-syncs on the next
        // attach, so don't buffer past the hole the dropped frames left.
        if let bridge {
            if interjections.count > 0, let observed, observed["kind"] as? String == "message",
               observed["role"] as? String != "user" {
                bridge.pushReply(frameJson) { observeTurn(observed) }
                return
            }
            bridge.pushFrame(frameJson)
        } else if !needsSyncOnAttach {
            bufferedFrames.append(frameJson)
            if bufferedFrames.count > Self.maxBufferedFrames {
                overflowBufferedFrames()
            }
        }
        if let observed { observeTurn(observed) }
    }

    /// The offscreen buffer blew its cap (a long agent turn on a backgrounded
    /// session). Streamed deltas aren't durable rows, so a truncated flush would
    /// leave a hole — drop the buffer and mark the session for a sync on the
    /// next `attachBridge`, where the webview pulls the whole gap from its own
    /// cursor.
    private func overflowBufferedFrames() {
        bufferedFrames.removeAll()
        needsSyncOnAttach = true
    }

    private func flushBufferedFrames(to bridge: TranscriptBridge) {
        guard !bufferedFrames.isEmpty else { return }
        let frames = bufferedFrames
        bufferedFrames.removeAll()
        for frame in frames {
            bridge.pushFrame(frame)
        }
    }

    #if DEBUG
        func pushDemoUserSent(
            msgId: String, text: String, attachments: [AttachmentRef] = []
        ) {
            bridge?.userSent(msgId: msgId, text: text, attachments: attachments)
        }

        func pushDemoFrame(_ frameJson: String) {
            pushFrame(frameJson)
        }

        /// Through the SAME buffered emitters the real download path uses, not
        /// straight at `bridge?`. A demo drive runs on a timer from launch, but
        /// the transcript webview boots on its own schedule — several times
        /// slower on a hosted CI runner than on a dev Mac. An optional-chained
        /// push at a bridge that has not attached yet is silently DROPPED, so
        /// the cards never left `idle` and the UI smokes read it as the product
        /// failing to download. Production already solved this (the detach
        /// window); the demo just wasn't using it.
        func pushDemoFileState(
            blobId: String, state: String, loaded: UInt64? = nil, total: UInt64? = nil
        ) {
            media.pushDemoFileState(blobId: blobId, state: state, loaded: loaded, total: total)
        }
    #endif

    // MARK: - Sending

    func send(text: String, attachments: [AttachmentRef]) {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty || !attachments.isEmpty else { return }
        if ChatCommand.isStop(trimmed) {
            stopAgent()
        } else if queuesComposerMessages {
            interjections.append(text: text, attachments: attachments.map(Self.toOutboxAttachment))
        } else {
            let message = ChatSendItem(text: text, msgId: UUID().uuidString, attachments: attachments)
            outbox.beginSend(
                platformMsgId: message.msgId, text: text, attachments: attachments.map(Self.toOutboxAttachment))
            transmit([message])
        }
    }

    func fireQueued(_ id: String, resume: Bool = false) {
        guard connState == .connected, !hasPendingQuestion, !unavailableForQueue else { return }
        let streaming = turnPhase == .streaming
        let entries = interjections.fire(id, streaming: streaming, resume: resume)
        if streaming { publishDeferred() }
        dispatchQueued(entries)
    }

    private func setPhase(_ phase: TurnPhase) {
        startTimeout?.cancel()
        startTimeout = nil
        if turnPhase != phase { turnPhase = phase }
        if phase != .awaitingStart && !awaitingStartIDs.isEmpty { awaitingStartIDs.removeAll() }
        guard phase == .awaitingStart || phase == .awaitingFinalReply else { return }
        startTimeout = Task { [weak self] in
            try? await Task.sleep(for: .seconds(OutboxStore.queuedTimeout))
            guard !Task.isCancelled, let self else { return }
            setPhase(.idle)
            restoreDeferred()
        }
    }

    private func endTurn(_ phase: TurnPhase = .idle) {
        if let turnStart {
            endedTurnStarts.append(turnStart)
            if endedTurnStarts.count > 8 { endedTurnStarts.removeFirst() }
            self.turnStart = nil
        }
        if !hasPendingQuestion { waitingForQuestionTurnEnd = false }
        setPhase(phase)
    }

    private func stopQueue() {
        endTurn(.stopped)
        interjections.pause()
        publishDeferred()
    }

    private func observeTurn(_ frame: [String: Any]) {
        guard let kind = frame["kind"] as? String else { return }
        if let session = frame["session_id"] as? String, session != sessionId { return }
        switch kind {
        case "gap":
            // Sync restores rows only. Re-subscribe for the authoritative turn and pending asks.
            if connState == .connected, !unavailableForQueue { startConnect() }
        case "turn_state", "subscribe_state":
            let snapshot = kind == "subscribe_state"
            let turn = snapshot ? frame["turn"] as? [String: Any] : frame
            guard let active = turn?["active"] as? Bool else { return }
            if active {
                let start = turn?["started_at"] as? String
                if let start, endedTurnStarts.contains(start) { return }
                if snapshot && turnPhase == .stopped && start == nil { return }
                turnStart = start
                let steps = frame["work_steps"] as? [[String: Any]]
                let streaming = steps?.last?["kind"] as? String == "prose"
                setPhase(streaming ? .streaming : .working)
            } else {
                // A previous turn's closing edge can follow the next optimistic send.
                guard turnPhase != .awaitingStart else { return }
                // The live inactive edge can race ahead of the final message.
                // An idle snapshot must never release an old send.
                if !snapshot, turnPhase == .awaitingFinalReply { return }
                if !snapshot, turnPhase.running, interjections.count > 0 {
                    endTurn(.awaitingFinalReply)
                } else {
                    endTurn()
                    restoreDeferred()
                }
            }
        case "answer_delta", "reasoning", "tool_started", "tool_completed", "status":
            guard turnPhase != .stopped, turnPhase != .awaitingFinalReply else { return }
            if kind == "tool_completed" && (turnPhase == .idle || turnPhase == .awaitingStart) { return }
            // Background compaction can finish after the chat turn has ended.
            if kind == "status" && turnPhase == .idle { return }
            setPhase(kind == "answer_delta" ? .streaming : .working)
        case "notice":
            if frame["transient"] as? Bool == true {
                if turnPhase == .streaming { setPhase(.working) }
                return
            }
            guard frame["mid_turn"] as? Bool != true else { return }
            let notice = frame["text"] as? String
            if frame["level"] as? String == "error" || notice == Self.idleStopNotice ||
                notice?.contains(Self.cancelledReplyLine) == true {
                stopQueue()
            } else if frame["mid_turn"] as? Bool == false && turnPhase == .awaitingStart {
                // A command can finish with just a notice and no chat turn.
                endTurn()
            }
        case "message":
            guard frame["role"] as? String != "user", !hasPendingQuestion else { return }
            if let ordinal = frame["ordinal"] as? Int64 {
                if let lastReplyOrdinal, ordinal <= lastReplyOrdinal { return }
                lastReplyOrdinal = ordinal
            }
            // A quick reply can beat the turn-start frame. A durable ordinal
            // distinguishes it from a repeat of the previous closing message.
            let quickReply = turnPhase == .awaitingStart && frame["ordinal"] is Int64
            guard turnPhase == .working || turnPhase == .streaming
                || turnPhase == .awaitingFinalReply || quickReply else { return }
            endTurn()
            guard connState == .connected, !unavailableForQueue else {
                restoreDeferred()
                return
            }
            let hadDeferred = !interjections.deferred.isEmpty
            let entries = interjections.complete()
            // Successful promotions replace each deferred row inside userSent's React commit.
            if hadDeferred && entries.isEmpty { publishDeferred() }
            dispatchQueued(entries, automatic: true)
        default: break
        }
    }

    private func restoreDeferred() {
        guard !interjections.deferred.isEmpty else { return }
        interjections.restoreDeferred()
        publishDeferred()
    }

    private func dispatchQueued(_ entries: [OutboxEntry], automatic: Bool = false) {
        transmit(entries.map {
            ChatSendItem(text: $0.text, msgId: $0.id, attachments: $0.attachments.map(Self.toAttachmentRef))
        }, automatic: automatic)
    }

    private func transmit(_ messages: [ChatSendItem], automatic: Bool = false) {
        guard !messages.isEmpty else { return }
        expectTurn(for: messages)
        for message in messages {
            bridge?.userSent(msgId: message.msgId, text: message.text, attachments: message.attachments, automatic: automatic)
        }
        startOutboxTimerIfNeeded()
        enqueueTransmission { await self.dispatchSend(messages) }
    }

    private func expectTurn(for messages: [ChatSendItem]) {
        guard turnPhase != .working && turnPhase != .streaming else { return }
        awaitingStartIDs.formUnion(messages.map(\.msgId))
        setPhase(.awaitingStart)
    }

    private func enqueueTransmission(_ send: @escaping @MainActor () async -> Void) {
        // Separate taps can reach the async FFI executor out of order.
        let previous = pendingTransmission
        pendingTransmission = Task {
            await previous?.value
            await send()
        }
    }

    func publishDeferred() {
        guard let bridge else { return }
        let rows = interjections.deferred.map { entry in
            ["id": entry.id, "text": ([entry.text] + entry.attachments.map { $0.filename ?? $0.mimeType })
                .filter { !$0.isEmpty }.joined(separator: "\n")]
        }
        let frame: [String: Any] = ["kind": "chat_deferred", "session_id": sessionId, "rows": rows]
        if let data = try? JSONSerialization.data(withJSONObject: frame) {
            bridge.pushFrame(String(decoding: data, as: UTF8.self))
        }
    }

    /// Retry a send the webview flagged failed (its red dot tap). Reuses the
    /// original msgId as the idempotency key, so a resend that races a late
    /// first delivery still lands as a single row. The optimistic bubble already
    /// exists (the webview flipped it back to sending), so no fresh `userSent`.
    /// The manual retry resets the automatic-transmission budget.
    func retrySend(msgId: String, text: String, attachments: [AttachmentRef]) {
        guard !ChatCommand.isStop(text) else {
            failOutboxEntry(msgId)
            return
        }
        outbox.resetForManualRetry(
            platformMsgId: msgId, text: text, attachments: attachments.map(Self.toOutboxAttachment))
        startOutboxTimerIfNeeded()
        let message = ChatSendItem(text: text, msgId: msgId, attachments: attachments)
        expectTurn(for: [message])
        enqueueTransmission { await self.dispatchSend([message]) }
    }

    /// Enqueue on the live leg (dialing first if needed). A transport failure
    /// here — no network, dial refused — is NOT (yet) a send failure: the
    /// optimistic bubble stays in its `sending` (spinner) state and the persisted
    /// outbox keeps the message queued, auto-retrying on reconnect (10 s no-echo →
    /// one blind resend, capped at 3 transmissions) and resending-after-sync on
    /// the reconnect edge. The `failed` red-dot affordance is raised only by
    /// `failOutboxEntry` — the automatic budget spent on a live leg, OR the
    /// message left queued past `queuedTimeout` on a sustained down leg — never
    /// prematurely on the single failed dial the outbox is about to retry (the old
    /// catch flagged `sendFailed` on every offline send, then the outbox auto-sent
    /// it anyway).
    private func dispatchSend(_ messages: [ChatSendItem]) async {
        guard !unavailableForQueue, let last = messages.last else { return }
        do {
            try await ensureRemoteSession()
            guard !unavailableForQueue else { return }
            index.recordUserSend(sessionId: sessionId, text: last.text, attachments: last.attachments)
            if messages.count == 1 {
                try await sendWhenReady(text: last.text, msgId: last.msgId, attachments: last.attachments)
            } else {
                do {
                    try await client.chatSendBatch(sessionId: sessionId, messages: messages)
                } catch BayboError.NotConnected {
                    legLost()
                }
            }
        } catch {
            // Queued, not failed: the outbox owns redelivery (see above). A
            // draft is the one state the outbox can't drain on its own — arm
            // the in-session recovery so it delivers when the network returns
            // rather than sitting as a spinner until the next foreground.
            NSLog("baybo: send deferred to outbox: %@", bayboErrorText(error))
            scheduleSendRecovery()
        }
        surfaceDraftPinFailure()
    }

    /// Raise the model notice a failed draft-time pin deferred — AFTER the
    /// send settled, because the dial path clears `notice` as it starts and
    /// would wipe one raised mid-flight (see `applyPendingModelPin`).
    private func surfaceDraftPinFailure() {
        guard draftPinFailed else { return }
        draftPinFailed = false
        notice = Lang.shared.t("chat.modelFailed")
    }

    private func sendWhenReady(
        text: String,
        msgId: String,
        attachments: [AttachmentRef]
    ) async throws {
        if connState == .connected {
            do {
                try await client.chatSend(
                    sessionId: sessionId, text: text, msgId: msgId, attachments: attachments)
                return
            } catch BayboError.NotConnected {
                // The registry disowned the leg (dead pump, or a fresh leg the
                // session never re-subscribed on) while this store still said
                // `.connected`. Not a deferral: fall through to the
                // dial-and-send path, which re-subscribes and carries this very
                // message behind the Subscribe.
                NSLog("baybo: send on a stale connected leg; redialing")
            }
        }

        retryTask?.cancel()
        retryTask = nil
        connectTask?.cancel()
        connectTask = nil

        connState = .connecting
        notice = nil
        issuedGeneration += 1
        let gen = issuedGeneration
        do {
            try await client.chatSendAfterConnect(
                sessionId: sessionId,
                sink: Sink(store: self, generation: gen),
                text: text,
                msgId: msgId,
                attachments: attachments
            )
            // On a fence yield the message itself is safe: the outbox still
            // holds it and the retry's reconcile resends it.
            claimConnected(gen: gen, justSent: msgId)
        } catch {
            dialFailed(gen: gen)
            throw error
        }
    }

    /// Adopt sends a previous process enrolled. `send` writes the outbox BEFORE
    /// it touches the network — so a kill in that window leaves entries for a
    /// session the gateway was never told about and `SessionIndex` never listed,
    /// and nothing would ever drain them: `connect()` is a no-op on a draft, the
    /// sweep only fires on a connected leg, and compose mints a FRESH id, so the
    /// conversation is unreachable from the list. Ensure the remote row, then
    /// resolve every entry by point lookup BEFORE synthesising a missing local
    /// list row: a send that did land may belong to a session the user has since
    /// hidden, and re-listing it first makes that conversation flash on every
    /// launch until the REST list removes it again. Only a provably absent send
    /// is made visible for redelivery. Best-effort — a failure stays `unknown`
    /// and retries on the next launch or foreground.
    func resumePersistedSends() {
        guard !unavailableForQueue, !persistedSendRecoveryInFlight,
            outbox.entries().contains(where: \.canRecover)
        else { return }
        persistedSendRecoveryInFlight = true
        Task {
            defer {
                persistedSendRecoveryInFlight = false
                // The recovery path is what actually creates the session for an
                // offline draft send, so a draft-time pin that failed inside its
                // `ensureRemoteSession` must surface here too — not wait for the
                // user's next (possibly never) manual send.
                surfaceDraftPinFailure()
            }
            do {
                try await ensureRemoteSession()
                if !index.contains(sessionId: sessionId) {
                    await reconcileStrandedOutboxBeforeListing()
                    // All entries were either already durable or could not be
                    // resolved safely. The authoritative session-list pull owns
                    // whether a durable session is visible; an unresolved one
                    // stays off-list until a later recovery can prove absence.
                    let remaining = outbox.entries()
                    guard remaining.contains(where: {
                        $0.state == .sending || $0.state == .sent
                    }) else { return }
                }
                // The remote row exists and at least one send needs redelivery,
                // so `connect()` must no longer reject this store as a draft.
                if connState == .draft {
                    connState = .connecting
                }
                // The kill landed before `dispatchSend`'s `recordUserSend`: the
                // list never learned about this conversation. Register it so the
                // pending message is visible while it redelivers. An already
                // listed row is left alone — `recordUserSend` would rewind its
                // preview to the user's question.
                guard !unavailableForQueue else { return }
                if !index.contains(sessionId: sessionId), let text = strandedPreviewText() {
                    index.recordUserSend(sessionId: sessionId, text: text)
                }
                connect()
            } catch {
                NSLog("baybo: resume persisted sends: %@", bayboErrorText(error))
            }
        }
    }

    /// Resolve restored sends before deciding whether a missing registry row is
    /// real. Sequential lookup keeps the state transition deterministic and the
    /// outboxes involved here are normally one entry deep.
    private func reconcileStrandedOutboxBeforeListing() async {
        for entry in unconfirmedSends() where entry.state.canReconcile {
            outbox.markUnknown(platformMsgId: entry.platformMsgId)
            await lookUpUnknownEntry(platformMsgId: entry.platformMsgId)
        }
    }

    /// The newest retryable entry's text — the list preview for a conversation
    /// the registry never learned about. An unresolved `unknown` entry cannot
    /// seed the row; attachment-only sends carry no text.
    private func strandedPreviewText() -> String? {
        let text =
            outbox.entries()
            .filter { $0.state == .sending || $0.state == .sent }
            .max(by: { $0.createdAt < $1.createdAt })?
            .text
        return (text?.isEmpty ?? true) ? nil : text
    }

    private func ensureRemoteSession() async throws {
        if remoteSessionEnsured { return }
        if let task = ensureRemoteSessionTask {
            try await task.value
            return
        }

        let sessionId = sessionId
        let task = Task {
            _ = try await client.chatCreateSession(sessionId: sessionId)
            // Both INSIDE the coalesced task, so every awaiter — the first
            // send, the recovery loop, a foreground resume — proceeds only
            // after the draft-time pin (if any) landed, and the first turn
            // reads it. Ensured flips BEFORE the pin PUT on purpose: a pick
            // made during that PUT must take `selectModel`'s direct branch
            // (onto the same serialized chain), not stash a pending pin that
            // nothing would ever apply again.
            remoteSessionEnsured = true
            await applyPendingModelPin()
        }
        ensureRemoteSessionTask = task
        do {
            try await task.value
            ensureRemoteSessionTask = nil
        } catch {
            ensureRemoteSessionTask = nil
            throw error
        }
    }

    // MARK: - Model pin

    /// Re-read `last_llm` from the session meta — on EVERY chat open, not once
    /// per store: this store stays cached resident, the gateway broadcasts no
    /// frame when another client re-pins the session, so the open-edge read is
    /// the only sync point. A draft has no remote row to read; its pin starts
    /// nil (authoritative) and any choice rides `pendingModelPin` instead.
    func refreshModelPin() {
        guard hasRemoteSession, !modelPinFetchInFlight else { return }
        modelPinFetchInFlight = true
        let epoch = modelPinEpoch
        Task {
            defer { modelPinFetchInFlight = false }
            do {
                let pin = try await client.chatSessionModel(sessionId: sessionId)
                // Apply only when nothing moved locally since the read left:
                // a selection bumps the epoch, and a queued/in-flight PUT
                // means the value just read is already stale — applying it
                // would clobber the optimistic pill with the pre-PUT state.
                if modelPinEpoch == epoch, modelPutsInFlight == 0 {
                    modelPin = pin.llm
                    modelPinModel = pin.model
                    modelPinEffort = pin.effort
                    confirmedModelPin = (pin.llm, pin.model, pin.effort)
                    modelPinResolved = true
                }
            } catch {
                NSLog("baybo: session model: %@", bayboErrorText(error))
            }
        }
    }

    /// Pin the session to LLM entry `entry` + model `model` within it,
    /// KEEPING the current reasoning effort. (`entry == nil` ⇒ follow
    /// `default-llm`; `model == nil` ⇒ the entry's default model.)
    func selectModel(entry: String?, model: String?) {
        applySelection(entry: entry, model: model, effort: modelPinEffort)
    }

    /// Pin the session to (entry, model) AND set its reasoning effort — the
    /// chat header's thinking level, PER-SESSION (no global entry edit). The
    /// panel calls this with the entry+model the Thinking submenu sits under.
    func selectEffort(entryName: String, model: String, effort: String, catalog _: ModelCatalog) {
        applySelection(entry: entryName, model: model, effort: effort)
    }

    /// The one selection path. Optimistic: the pill flips immediately; a
    /// failed PUT reverts to the last gateway-acknowledged triple and raises
    /// the composer notice. Applies from the session's next turn (gateway
    /// contract). A no-op when the resolved pin already equals the pick.
    private func applySelection(entry: String?, model: String?, effort: String?) {
        guard (entry, model, effort) != (modelPin, modelPinModel, modelPinEffort)
            || !modelPinResolved
        else { return }
        modelPinEpoch += 1
        let epoch = modelPinEpoch
        modelPin = entry
        modelPinModel = model
        modelPinEffort = effort
        modelPinResolved = true
        guard hasRemoteSession else {
            pendingModelPin = (entry: entry, model: model, effort: effort, epoch: epoch)
            return
        }
        enqueueModelPut { [weak self] in
            await self?.putModelPin(
                entry: entry, model: model, effort: effort, epoch: epoch, deferNotice: false)
        }
    }

    /// Deliver a draft-time selection now that the session exists — runs
    /// inside `ensureRemoteSession`'s coalesced task, BEFORE any awaiting send
    /// proceeds, so the first turn's actor already reads the pin. A pick that
    /// was superseded while the draft sat unsent is skipped: the newer
    /// selection's own PUT covers the wire. A pure-effort pick (no entry) is
    /// still applied — effort is independent of the llm/model pin. Failure
    /// degrades to the default: revert the pill and flag `draftPinFailed` for
    /// the send path to surface, never block the send. (The notice can't be
    /// raised here: the dial that follows clears `notice` as it starts.)
    private func applyPendingModelPin() async {
        guard let pending = pendingModelPin else { return }
        pendingModelPin = nil
        guard pending.epoch == modelPinEpoch else { return }
        guard pending.entry != nil || pending.effort != nil else { return }
        await enqueueModelPut { [weak self] in
            await self?.putModelPin(
                entry: pending.entry, model: pending.model, effort: pending.effort,
                epoch: pending.epoch, deferNotice: true)
        }.value
    }

    /// One serialized pin write. On failure — if no newer selection has moved
    /// the epoch — the pill reverts to the last gateway-acknowledged triple.
    private func putModelPin(
        entry: String?, model: String?, effort: String?, epoch: Int, deferNotice: Bool
    ) async {
        do {
            try await client.chatSetSessionModel(
                sessionId: sessionId, llm: entry, model: model, effort: effort)
            if modelPinEpoch == epoch { confirmedModelPin = (entry, model, effort) }
        } catch {
            NSLog("baybo: set session model: %@", bayboErrorText(error))
            guard modelPinEpoch == epoch else { return }
            modelPin = confirmedModelPin.entry
            modelPinModel = confirmedModelPin.model
            modelPinEffort = confirmedModelPin.effort
            if deferNotice {
                draftPinFailed = true
            } else {
                notice = Lang.shared.t("chat.modelFailed")
            }
        }
    }

    /// Append a pin write to the chain: it runs only after every earlier one
    /// finished, so writes reach the gateway in pick order.
    @discardableResult
    private func enqueueModelPut(_ op: @escaping () async -> Void) -> Task<Void, Never> {
        modelPutsInFlight += 1
        let previous = modelPutTail
        let task = Task {
            await previous?.value
            await op()
            modelPutsInFlight -= 1
        }
        modelPutTail = task
        return task
    }

    // MARK: - Bridge callbacks (webview → native)

    /// The one forward-recovery pull. The webview posts its cursor (`nil` =
    /// baseline); native fetches `GET …/sync?since_ordinal=…&limit=…` over the
    /// active leg, reconciles the outbox against the returned rows, then pushes
    /// the `sync_page` frame back for the webview to apply.
    func requestSync(sinceOrdinal: Int64?, limit: UInt32) {
        guard hasRemoteSession else {
            #if DEBUG
                // A demo fixture pushes a canned turn into this very draft, and
                // the empty baseline page below would REPLACE it away (see
                // `isDrivingCannedTurn`). Unwind the webview's in-flight guard
                // without touching the thread — `sync_failed` does exactly that.
                if Self.isDrivingCannedTurn {
                    pushSynthesizedFrame([
                        "kind": "sync_failed",
                        "error": "demo fixture: no gateway to sync against",
                    ])
                    return
                }
            #endif
            // A draft has nothing to pull yet — but the webview already flipped
            // its in-flight guard, so we MUST reply. An empty baseline
            // `sync_page` clears it; otherwise the guard would stay set forever
            // and the connEpoch sync after the first send would be a no-op
            // until reload. An optimistic bubble is safe here twice over:
            // `applySyncPage` treats an empty REPLACE against a non-empty
            // thread as stale outright, and `applySyncReplace` overlays every
            // send this outbox still owes as the row-level backstop.
            retractResyncNotice()
            pushSynthesizedFrame([
                "kind": "sync_page",
                "rows": [],
                "since_ordinal": sinceOrdinal.map { NSNumber(value: $0) } ?? NSNull(),
                "next_cursor": NSNull(),
                "rebased": false,
                "oldest_ordinal": NSNull(),
                "has_more_older": false,
            ])
            return
        }
        Task {
            do {
                let frame = try await client.chatFetchSync(
                    sessionId: sessionId, sinceOrdinal: sinceOrdinal, limit: limit)
                let readOrdinal = reconcileOutboxAfterSync(frameJson: frame)
                pushFrame(frame)
                if chatOpen, let readOrdinal {
                    markRead(ordinal: readOrdinal)
                }
                retractResyncNotice()
            } catch {
                NSLog("baybo: sync: %@", bayboErrorText(error))
                // Unwind the webview's in-flight sync guard so the next trigger
                // retries; the durable record is intact server-side. With no
                // page attached, a buffered failure would reach whichever tree
                // mounts next and unwind ITS in-flight pull instead — so owe the
                // attach a fresh pull (which also releases a reused tree's guard).
                if bridge == nil {
                    syncReplyOwed = true
                } else {
                    pushSynthesizedFrame(["kind": "sync_failed", "error": bayboErrorText(error)])
                }
            }
        }
    }

    /// Advance the server chat-list read cursor (max-wins) to `ordinal` — the
    /// viewer has read up to here. Fire-and-forget; the list row's badge is held
    /// at zero until it lands (`SessionIndex.markingRead`).
    func markRead(ordinal: Int64) {
        guard hasRemoteSession else { return }
        if let markedReadOrdinal, ordinal <= markedReadOrdinal { return }
        let previous = markedReadOrdinal
        markedReadOrdinal = ordinal
        Task {
            do {
                try await index.markingRead([sessionId]) {
                    try await client.chatMarkRead(sessionId: sessionId, ordinal: ordinal)
                }
            } catch {
                if markedReadOrdinal == ordinal { markedReadOrdinal = previous }
                NSLog("baybo: mark read: %@", bayboErrorText(error))
            }
        }
    }

    /// Opening the chat reads all of it: move the cursor to the session's tail
    /// now, resolved by the gateway, rather than one sync round trip later when
    /// the transcript first reports a cursor of its own.
    func markReadOnOpen() {
        guard hasRemoteSession else { return }
        Task {
            do {
                try await index.markingRead([sessionId]) {
                    try await client.chatMarkManyRead(sessionIds: [sessionId])
                }
            } catch {
                NSLog("baybo: mark read on open: %@", bayboErrorText(error))
            }
        }
    }

    func composerShowsStop(hasDraft: Bool) -> Bool {
        agentRunning && !hasDraft
    }

    /// Cancel the session's in-flight turn: deliver `/stop` over the live leg.
    /// The gateway's agent Router intercepts it out-of-band (before routing a
    /// turn), so it never becomes a user message / bubble; it cancels the turn
    /// and every subagent it spawned. Fire-and-forget and deliberately lighter
    /// than `send` — no optimistic bubble, no outbox enrolment: a stop that
    /// fails leaves the turn running and the user can tap again. When the leg is
    /// mid-reconnect (a turn keeps running server-side while `connState` briefly
    /// leaves `.connected`) we don't silently drop the tap — kick a redial so the
    /// leg comes back and re-syncs, and the user can stop again once connected.
    func stopAgent() {
        guard connState == .connected else {
            if connState != .draft { connect() }
            return
        }
        // Keep the stop button available until the gateway confirms termination.
        interjections.pause()
        publishDeferred()
        let msgId = UUID().uuidString
        Task {
            do {
                try await client.chatSend(
                    sessionId: sessionId, text: ChatCommand.stop, msgId: msgId, attachments: [])
            } catch BayboError.NotConnected {
                // A stop that died on a stale leg must still exit `.connected`,
                // or the redial that could deliver a retried stop never comes.
                NSLog("baybo: stop on a stale connected leg; redialing")
                legLost()
            } catch {
                NSLog("baybo: stop: %@", bayboErrorText(error))
            }
        }
    }

    var toolCallLookup: ToolCallLookup? {
        ToolCallLookup(
            client: client, source: .chat(sessionId: sessionId),
            sessionId: sessionId, supportDirectory: supportDirectory)
    }

    func fetchHistory(beforeOrdinal: Int64?, limit: UInt32) {
        Task {
            do {
                let frame = try await client.chatFetchHistory(
                    sessionId: sessionId, beforeOrdinal: beforeOrdinal, limit: limit)
                pushFrame(frame)
            } catch {
                NSLog("baybo: fetchHistory: %@", bayboErrorText(error))
                // The web bundle's paging guards armed for this request must
                // unwind; a synthesized frame rides the ordered frame path just
                // like a successful native history fetch.
                pushSynthesizedFrame(["kind": "history_failed", "error": bayboErrorText(error)])
            }
        }
    }

    private func pushSynthesizedFrame(_ payload: [String: Any]) {
        if let data = try? JSONSerialization.data(withJSONObject: payload),
            let json = String(data: data, encoding: .utf8)
        {
            pushFrame(json)
        }
    }

    // MARK: - Outbox (persisted send reconciliation)

    /// A frame flowing to the webview: a user Echo (role `user`, a
    /// `platform_msg_id`, no `ordinal`) proves transport, flipping its outbox
    /// entry to `sent`. Durability release happens on a sync/backfill row
    /// instead (`reconcileOutboxAfterSync`). `frame` is the caller's one-time
    /// parse of the JSON, shared with `noteChatListPreview`.
    private func outboxObserveFrame(_ frame: [String: Any]) {
        guard (frame["kind"] as? String) == "message",
            (frame["role"] as? String) == "user",
            let pmid = frame["platform_msg_id"] as? String, !pmid.isEmpty,
            frame["ordinal"] == nil || frame["ordinal"] is NSNull
        else { return }
        outbox.markEchoed(platformMsgId: pmid)
    }

    /// Drive the pending-approval queue off the frame stream — the composer's
    /// approval card. Native, not web: it runs BEFORE the frame reaches (or
    /// misses) the webview, so a prompt raised while the user is parked on the
    /// chat list still lands, and an offscreen buffer overflow can't drop the
    /// prompt while the gateway waits for a response. The four
    /// inputs and their id semantics live in `ApprovalQueue`.
    private func approvalObserveFrame(_ frame: [String: Any]) {
        guard approvals.apply(frame) else { return }
        pendingApprovals = approvals.cards
    }

    /// The user answered. Dismiss optimistically (the server's `ask_resolved`
    /// fan-out confirms it, and re-adding the card on the frame's return would
    /// flash a prompt they just answered), then echo the decision on the live
    /// leg. A failed send surfaces a notice. The next subscription restores
    /// any prompt still pending on the gateway.
    func resolveApproval(_ approval: PendingApproval, decision: ApprovalDecision) {
        dropApproval(askId: approval.askId)
        Haptics.tap()
        #if DEBUG
            if resolveDemoApprovalIfRequested(approval, decision: decision) { return }
        #endif
        Task {
            do {
                try await client.chatResolveApproval(
                    askId: approval.askId, decision: decision)
            } catch {
                notice = Lang.shared.t("chat.approvalFailed", bayboErrorText(error))
            }
        }
    }

    func publishQuestionPresentation() {
        guard let bridge, bridge.ready else { return }
        struct Frame: Encodable {
            let kind = "chat_questions"
            let sessionId: String
            let toolCallId: String?
            let prompt: QuestionPresentation?
        }
        let frame = Frame(sessionId: sessionId, toolCallId: questionDraft?.card.toolCallId,
                          prompt: questionDraft?.presentation(connected: connState == .connected, submitting: submittingQuestion != nil))
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        if let data = try? encoder.encode(frame) {
            bridge.pushFrame(String(decoding: data, as: UTF8.self))
        }
    }

    func performQuestionAction(_ action: QuestionAction) {
        guard let draft = questionDraft, draft.card.askId == action.askId,
              draft.active == action.active, submittingQuestion == nil else { return }
        switch action.action {
        case .tab:
            guard let index = action.index, draft.answers.indices.contains(index) else { return }
            draft.selectTab(index)
        case .select:
            guard let index = action.index, draft.question.options.indices.contains(index) else { return }
            draft.select(draft.question.options[index].label)
        case .other:
            writingQuestionAnswer = true
            return
        case .next:
            guard draft.nextTab != nil, draft.isAnswered(draft.active) else { return }
            draft.advance()
        case .autoNext:
            guard !writingQuestionAnswer, let index = action.index else { return }
            draft.advanceAfterSelection(at: index)
        case .submit:
            guard draft.nextTab == nil, let reply = draft.reply else { return }
            answerQuestion(askId: action.askId, reply: reply)
        case .cancel:
            answerQuestion(askId: action.askId, reply: .cancelled)
        }
        writingQuestionAnswer = false
        publishQuestionPresentation()
    }

    func finishWritingQuestionAnswer() { writingQuestionAnswer = false }

    private func questionObserveFrame(_ frame: [String: Any]) {
        let kind = frame["kind"] as? String
        let changed = questions.apply(frame)
        if changed || kind == "subscribe_state" {
            if let submittingQuestion, kind == "subscribe_state" || !questions.cards.contains(where: { $0.askId == submittingQuestion }) {
                self.submittingQuestion = nil
            }
            if questionDraft?.card != questions.cards.first {
                writingQuestionAnswer = false
                questionDraft = questions.cards.first.map(QuestionDraft.init)
            }
            if hasPendingQuestion { waitingForQuestionTurnEnd = true }
            publishQuestionPresentation()
        }
    }

    func answerQuestion(askId: String, reply: QuestionReply) {
        guard questionDraft?.card.askId == askId, submittingQuestion == nil, connState == .connected else { return }
        submittingQuestion = askId
        Task {
            do {
                let data = try JSONEncoder().encode(reply)
                try await client.chatAnswerQuestion(askId: askId, replyJson: String(decoding: data, as: UTF8.self))
            } catch {
                guard submittingQuestion == askId else { return }
                submittingQuestion = nil
                notice = Lang.shared.t("chat.questionFailed", bayboErrorText(error))
            }
        }
    }

    private func dropApproval(askId: String) {
        guard approvals.resolve(askId: askId) else { return }
        pendingApprovals = approvals.cards
    }

    /// The turn's terminal assistant `message` is the authoritative, tool-free
    /// final answer (the web bundle treats it as such — it supersedes the
    /// stream and closes the work block). Capture its text as the chat-list
    /// row's preview so the list's second line updates in place while the chat
    /// is open (or still resident after backing out), sparing the user the
    /// user-message→reply jump the return refresh would otherwise show.
    private func noteChatListPreview(_ frame: [String: Any]) {
        guard (frame["kind"] as? String) == "message",
            (frame["role"] as? String) == "assistant",
            let content = frame["content"] as? String
        else { return }
        index.recordAgentReply(sessionId: sessionId, text: content)
    }

    /// Native holds the `sync_page` it fetched, so it reconciles the outbox and
    /// captures the page's read cursor before the webview applies it. An
    /// ordinal-stamped row with a matching `platform_msg_id` proves DURABILITY
    /// and releases the entry. A rebased page hides the floor, so each
    /// still-unconfirmed entry resolves via the per-key point lookup (no retry
    /// transmission consumed).
    private func reconcileOutboxAfterSync(frameJson: String) -> Int64? {
        guard let data = frameJson.data(using: .utf8),
            let frame = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else { return nil }
        let rows = (frame["rows"] as? [[String: Any]]) ?? []
        for row in rows {
            if let pmid = row["platform_msg_id"] as? String, !pmid.isEmpty {
                releaseDurable(
                    platformMsgId: pmid, ordinal: (row["ordinal"] as? NSNumber)?.int64Value)
            }
        }
        if (frame["rebased"] as? Bool) == true {
            for entry in outbox.entries() where entry.state.canReconcile {
                resolveUnknownEntry(platformMsgId: entry.platformMsgId)
            }
        }
        return (frame["next_cursor"] as? NSNumber)?.int64Value
    }

    /// Release a send the gateway has provably written: drop the outbox entry
    /// AND tell the webview, which overlays a bubble across every REPLACE until
    /// it hears this. The two must move together — this is the ONLY place that
    /// retires a send, precisely so a future release path cannot take the outbox
    /// half and forget the transcript half, stranding a bubble that a narrow
    /// page then welds below the newest answer.
    ///
    /// "Together" includes an offscreen release: an optional-chained
    /// `bridge?.sendConfirmed` would retire the outbox half and silently drop
    /// the transcript half whenever the chat is closed — and a same-session
    /// re-entry reuses the live React tree, so the stranded membership (and the
    /// never-stamped ordinal) would survive right into the next REPLACE. Queue
    /// it instead; the next mount edge flushes. Gated on `ready`, not on the
    /// bridge alone: a call before the page's `ready` parks in the bridge's own
    /// `pending`, which the rebuild/crash reload paths destroy — the store
    /// queue is the one place a confirm survives every reload.
    ///
    /// Accepted residual: the queue is memory-only, so an LRU eviction or a
    /// process death between the outbox half and the next mount edge still
    /// loses the transcript half. That window is a fraction of the one this
    /// closes (every offscreen release), and it self-heals on the next sync
    /// page carrying the row.
    private func releaseDurable(platformMsgId: String, ordinal: Int64?) {
        outbox.confirmDurable(platformMsgId: platformMsgId)
        if let bridge, bridge.ready {
            bridge.sendConfirmed(platformMsgId, ordinal: ordinal)
        } else {
            pendingSendConfirms.append((platformMsgId: platformMsgId, ordinal: ordinal))
        }
    }

    /// Deliver (and drain) the queued transcript halves of offscreen releases.
    /// Called from both mount edges — `attachBridge` for a retarget onto a
    /// standing page, the bridge's `ready` for a fresh document — and from
    /// tests, which is why it takes the surface protocol rather than reaching
    /// for `self.bridge`.
    func flushPendingSendConfirms(to transcript: any TranscriptSurface) {
        guard !pendingSendConfirms.isEmpty else { return }
        let confirms = pendingSendConfirms
        pendingSendConfirms.removeAll()
        for confirm in confirms {
            transcript.sendConfirmed(confirm.platformMsgId, ordinal: confirm.ordinal)
        }
    }

    /// After a rebased sync hid the floor: probe the key's durability directly.
    /// Found → release; provably absent → the retry machine resumes.
    private func resolveUnknownEntry(platformMsgId: String) {
        outbox.markUnknown(platformMsgId: platformMsgId)
        pendingLookups[platformMsgId, default: 0] += 1
        Task {
            await lookUpUnknownEntry(platformMsgId: platformMsgId)
            pendingLookups[platformMsgId, default: 1] -= 1
            if pendingLookups[platformMsgId] == 0 {
                pendingLookups.removeValue(forKey: platformMsgId)
            }
        }
    }

    private var pendingLookups: [String: Int] = [:]

    /// Complete a point lookup for an entry already parked as `unknown`. A
    /// transport error deliberately leaves it there; reconnect and persisted
    /// recovery both include `unknown`, so either edge will try again.
    private func lookUpUnknownEntry(platformMsgId: String) async {
        do {
            let lookup = try await client.chatLookupMessage(
                sessionId: sessionId, platformMsgId: platformMsgId)
            if lookup.found {
                releaseDurable(platformMsgId: platformMsgId, ordinal: lookup.ordinal)
            } else {
                outbox.resumeSending(platformMsgId: platformMsgId)
                startOutboxTimerIfNeeded()
            }
        } catch {
            NSLog("baybo: point lookup: %@", bayboErrorText(error))
        }
    }

    /// Reconnect edge: resend every outbox entry still lacking durability
    /// confirmation (the loop's sync runs first as the reconciliation gate — the
    /// webview drives it off the connEpoch bump). The gateway-restart crash
    /// window (echoed, never persisted) is exactly what this recovers.
    /// `justSent` is the message this very dial carried (`sendWhenReady`), if
    /// any — it is exempt, see below.
    private func reconcileOutboxOnConnect(justSent: String? = nil) {
        // Reconciliation gate: resolve each unconfirmed entry by a per-key
        // durability point lookup BEFORE any resend. A blind resend here would
        // double-run a send that IS durable when the gateway restarted and
        // evicted its in-memory dedup — the lookup (served from the persisted
        // column, which survives a restart) confirms it instead. Found →
        // release; provably absent → the retry timer resends (or fails at the
        // cap); a lookup error defers to the next reconnect (never a blind
        // resend). This is the iOS analogue of the web loop's "sync first".
        for entry in unconfirmedSends() {
            guard entry.state.canReconcile else { continue }
            // The send that DROVE this dial is microseconds old: the gateway has
            // not persisted it yet, so the lookup races its own write, answers
            // `found: false`, and `resumeSending` re-arms it for a blind resend
            // at the next 3 s tick — spending a transmission on a message still
            // in flight, well inside the 10 s the echo needs. The sweep already
            // owns it; every OTHER entry rode a previous leg and is fair game.
            guard entry.platformMsgId != justSent else { continue }
            resolveUnknownEntry(platformMsgId: entry.platformMsgId)
        }
        startOutboxTimerIfNeeded()
    }

    private func resendOutboxEntry(_ entry: OutboxEntry) {
        enqueueTransmission { [self] in
            // An earlier send can lose the leg, or the echo can arrive while we wait.
            guard connState == .connected, !unavailableForQueue,
                  let current = outbox.entry(entry.id), outbox.dueForBlindResend(current) else { return }
            if ChatCommand.isStop(current.text) {
                failOutboxEntry(current.id)
                return
            }
            outbox.recordTransmission(platformMsgId: current.id)
            do {
                try await client.chatSend(
                    sessionId: sessionId, text: current.text, msgId: current.id,
                    attachments: current.attachments.map(Self.toAttachmentRef))
            } catch BayboError.NotConnected {
                legLost()
            } catch {
                NSLog("baybo: outbox resend: %@", bayboErrorText(error))
            }
        }
    }

    /// The registry's stale-leg verdict arrived on a believed-connected store:
    /// exit `.connected` (its only other exit is the FFI death callback) and
    /// arm the redial ladder.
    private func legLost() {
        guard connState == .connected else { return }
        connState = .connecting
        scheduleRetry()
    }

    private nonisolated static func toOutboxAttachment(_ ref: AttachmentRef) -> OutboxAttachment {
        let kind: String
        switch ref.kind {
        case .image: kind = "image"
        case .audio: kind = "audio"
        case .file: kind = "file"
        }
        return OutboxAttachment(
            kind: kind, blobId: ref.blobId, mimeType: ref.mimeType, size: ref.size,
            filename: ref.filename)
    }

    private nonisolated static func toAttachmentRef(_ att: OutboxAttachment) -> AttachmentRef {
        let kind: AttachmentKind
        switch att.kind {
        case "image": kind = .image
        case "audio": kind = .audio
        default: kind = .file
        }
        return AttachmentRef(
            kind: kind, blobId: att.blobId, mimeType: att.mimeType, size: att.size,
            filename: att.filename)
    }

    private func failOutboxEntry(_ platformMsgId: String) {
        outbox.markFailed(platformMsgId: platformMsgId)
        if awaitingStartIDs.remove(platformMsgId) != nil && awaitingStartIDs.isEmpty {
            endTurn()
        }
        bridge?.sendFailed(platformMsgId)
    }

    /// A committed send failed to reach the wire on a DRAFT store — the one case
    /// nothing else re-drives in-session (see `sendRecoveryTask`). Retry the
    /// draft recovery (`resumePersistedSends`: ensure the session, dial,
    /// reconcile) on a backoff until the draft resolves — at which point the
    /// reconnect loop and sweep own redelivery — or the outbox drains. A single
    /// loop regardless of how many draft sends fail; a no-op for a non-draft
    /// store, which already has a live/reconnecting leg to drain the outbox.
    private func scheduleSendRecovery() {
        guard connState == .draft, sendRecoveryTask == nil else { return }
        sendRecoveryTask = Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: Self.reconnectBackoff)
                guard let self else { return }
                if self.stepSendRecovery() { return }
            }
        }
    }

    /// One recovery attempt (`resumePersistedSends`: ensure the session, dial,
    /// reconcile). Returns `true` when the loop should stop — the draft resolved
    /// (the reconnect machinery + sweep own redelivery from here) or the outbox
    /// drained. Not `private`: the recovery loop is its only production caller,
    /// but a test steps it directly rather than sleeping through
    /// `reconnectBackoff`.
    @discardableResult
    func stepSendRecovery() -> Bool {
        guard connState == .draft,
            outbox.entries().contains(where: { $0.state.canReconcile })
        else {
            sendRecoveryTask = nil
            return true
        }
        resumePersistedSends()
        return false
    }

    /// The retry sweep: while there are `sending`/`sent` entries, every ~3 s
    /// resend one whose 10 s echo window lapsed or fail one that exhausted the
    /// 3-transmission cap (live leg); on a down leg, fail one that outlived the
    /// `queuedTimeout`. Self-stops when the outbox drains. The `Task` inherits
    /// this store's `@MainActor` isolation, so the sweep touches state directly.
    private func startOutboxTimerIfNeeded() {
        guard outboxTimer == nil else { return }
        outboxTimer = Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: OutboxStore.retryTick)
                guard let self else { return }
                if self.sweepOutbox() { return }
            }
        }
    }

    /// One retry-sweep pass. Returns `true` when the timer should stop — the
    /// outbox is idle. Not `private`: `outboxTimer` is its only production
    /// caller, but a test steps it directly rather than sleeping through
    /// `retryTick` on every assertion.
    @discardableResult
    func sweepOutbox() -> Bool {
        guard !unavailableForQueue else {
            outboxTimer = nil
            return true
        }
        var active = false
        for entry in unconfirmedSends() {
            // A later lookup may finish first. Never retry past an unresolved predecessor.
            if entry.state == .unknown && connState == .connected && pendingLookups[entry.id] != nil { return false }
            guard entry.state == .sending || entry.state == .sent else { continue }
            active = true
            if entry.state != .sending { continue }
            if connState == .connected {
                // A transmission is only ever spent on the wire: resend one whose
                // echo window lapsed, or fail one that burned its budget.
                if outbox.dueForBlindResend(entry) {
                    resendOutboxEntry(entry)
                } else if outbox.resendExhausted(entry) {
                    failOutboxEntry(entry.platformMsgId)
                }
            } else if outbox.queuedTooLong(entry) {
                // Down leg: nothing to resend on, but a message queued past its
                // lifetime cap IS a send failure — surface the red dot the user
                // retries by hand instead of a spinner that never resolves. The
                // sweep keeps ticking until then (not parked), so the timeout
                // actually fires; a brief outage still delivers on reconnect,
                // well inside the cap.
                failOutboxEntry(entry.platformMsgId)
            }
        }
        if !active {
            outboxTimer = nil
            return true
        }
        return false
    }

    // MARK: - Attachments
    //
    // The work lives in `TranscriptMedia`, shared with the subagent viewer's
    // read-only store — see that file for why. What stays here is this store's
    // own presentation state, which only its screen observes.

    func requestBlob(id: Int, blobId: String) {
        media.requestBlob(id: id, blobId: blobId)
    }

    func queryFileState(blobId: String) {
        media.queryFileState(blobId: blobId)
    }

    func downloadFile(blobId: String) {
        media.downloadFile(blobId: blobId)
    }

    func previewFile(blobId: String, filename: String, mimeType: String) {
        media.previewFile(blobId: blobId, filename: filename, mimeType: mimeType)
    }

    func shareFile(blobId: String, filename: String, mimeType: String) {
        media.shareFile(blobId: blobId, filename: filename, mimeType: mimeType)
    }

    func viewImage(_ images: [ImageReference], selected: Int) {
        media.viewImage(images, selected: selected)
    }

    func audioToggle(blobId: String, filename: String, mimeType: String) {
        media.audioToggle(blobId: blobId, filename: filename, mimeType: mimeType)
    }

    func audioSeek(blobId: String, position: Double) {
        media.audioSeek(blobId: blobId, position: position)
    }

    func queryAudioState(blobId: String) {
        media.queryAudioState(blobId: blobId)
    }

    func playVideo(blobId: String, filename: String, mimeType: String) {
        media.playVideo(blobId: blobId, filename: filename, mimeType: mimeType)
    }

    func requestVideoPoster(id: Int, blobId: String, filename: String, mimeType: String) {
        media.requestVideoPoster(id: id, blobId: blobId, filename: filename, mimeType: mimeType)
    }


    /// The per-dial frame sink. Callbacks arrive on the core's tokio workers;
    /// hop to the main queue before touching state. GCD (not `Task`) on purpose:
    /// the main queue is FIFO, so streamed frames can't reorder — an
    /// `answer_delta` arriving before its predecessor would corrupt the
    /// transcript. Late callbacks from a superseded dial are dropped by the
    /// generation guard.
    ///
    /// `@unchecked Sendable`: the only mutable state is the auto-nilling weak
    /// ref (atomic), and all real work hops to the main queue.
    private final class Sink: FrameSink, @unchecked Sendable {
        private weak var store: ChatStore?
        private let generation: Int

        init(store: ChatStore, generation: Int) {
            self.store = store
            self.generation = generation
        }

        func onFrame(frameJson: String) {
            DispatchQueue.main.async { [weak store, generation] in
                MainActor.assumeIsolated {
                    guard let store, generation >= store.generation else { return }
                    store.pushFrame(frameJson)
                }
            }
        }

        func onDisconnected(sessionId: String) {
            DispatchQueue.main.async { [weak store, generation] in
                MainActor.assumeIsolated {
                    store?.pumpDisconnected(sessionId: sessionId, generation: generation)
                }
            }
        }
    }
}

extension ChatStore: ComposerHost {
    var draftKey: DraftKey { .chat(sessionId) }
}
