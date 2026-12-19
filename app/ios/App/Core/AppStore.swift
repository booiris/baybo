import Combine
import SwiftUI

/// The root state machine: unbound (landing / direct login / scan / pair
/// confirm) vs bound (home). Home is the chat list — sessions are entered by
/// pushing onto `chatPath` (a tap, a compose, a push-notification route) and
/// left with the back chevron or the edge-swipe pop.
@MainActor
final class AppStore: ObservableObject {
    /// The app's one live store, reachable from UIKit delegate callbacks (the
    /// notification-tap router) that sit outside the SwiftUI environment.
    private(set) static weak var shared: AppStore?

    enum Route: Equatable {
        case launching
        case landing
        case home
    }

    enum LandingView {
        case menu
        case direct
    }

    /// The home shell's bottom-menu sections. `deck` (the board of
    /// agent-authored live cards — docs/modules/deck.md), `chats`, and
    /// `settings` have real screens; `projects` is a placeholder. Compose and
    /// push-tap routing force `chats` so backing out of a conversation lands on
    /// the list, not whatever section was showing.
    enum HomeTab: CaseIterable {
        case deck
        case projects
        case chats
        case settings
        /// Full-text search over every conversation. Carries `TabRole.search`,
        /// which on iOS 26 the system renders as a SEPARATED circle trailing the
        /// tab pill rather than as a fifth item inside it; on 18–25 it is an
        /// ordinary tab. Last in `allCases` because that is the bar's order.
        case search
    }

    struct ProjectIssueRoute: Hashable {
        let id: UUID
        let projectId: String
        let number: Int64

        init(id: UUID = UUID(), projectId: String, number: Int64) {
            self.id = id
            self.projectId = projectId
            self.number = number
        }
    }

    /// One entry on the outer NavigationStack over the home shell: a pushed
    /// conversation, the archived list, or one scheduled job's fires.
    enum ChatRoute: Hashable {
        case connection
        case session(String)
        case archived
        /// A **cron group** (`docs/cron-groups.md`): every fire of one cron job,
        /// keyed by the job id. A pushed screen rather than an inline expansion —
        /// `Section(isExpanded:)`'s chevron only renders under `.listStyle(.sidebar)`,
        /// and `DisclosureGroup` nests rows inside one cell, which kills per-row
        /// `.swipeActions`. The Archived screen already established this shape.
        case cronGroup(String)
        /// The owner's live scheduled JOBS — the schedules, not the fires. A
        /// sibling of `archived`: same ☰ menu, same push, no argument (the list
        /// fetches itself).
        case cronJobs
        /// The Deck's recycle bin: soft-deleted cards, each restorable. Pushed
        /// from the Deck header's ☰ menu, mirroring `archived` for Chats.
        case deckRecycle
        case projectBoard(String)
        /// One card on a board. Pushed over its board, so the edge swipe goes
        /// back to the column it came from.
        case projectIssue(ProjectIssueRoute)
        case newProject
        case newIssue(project: String, status: IssueStatus)
    }

    /// A scheduled job's delete, waiting on the confirm dialog. Carries the name
    /// so the dialog can say WHICH job it is about to stop — the list is the only
    /// place these are told apart, and the dialog covers it.
    struct PendingCronJobDelete: Equatable {
        let jobId: String
        let name: String
    }

    /// A board row whose terminal cancel is waiting on the root-hosted
    /// destructive confirmation. Reopening is reversible and skips this step.
    struct PendingIssueCancel: Equatable {
        let projectId: String
        let number: Int64
    }

    /// A conversation's rename, waiting on the editor dialog.
    ///
    /// The **seed** is snapshotted when the editor opens, like
    /// `PendingCronGroupDelete`'s members: it is what decides whether an
    /// untouched field commits anything (`RenameTitle.toCommit`), so re-deriving
    /// it at the commit — after a live title patch or a list merge landed — could
    /// turn "the user changed nothing" into a rename, or the reverse.
    struct PendingRename: Equatable {
        let sessionId: String
        let seed: String
    }

    /// A cron group's delete, waiting on the confirm dialog.
    ///
    /// The members are **snapshotted when the dialog opens**, and the confirm
    /// deletes exactly those: the dialog names a count ("all 12 execution
    /// records"), and a group is a live view over its fires — the job can fire
    /// again while the user reads. Re-deriving the members at the tap would
    /// delete a fire the user was never shown, which is the one thing a
    /// destructive confirm must not do.
    struct PendingCronGroupDelete: Equatable {
        let jobId: String
        /// The group's **visible** members. An escapee (pinned, archived) is its
        /// own row elsewhere and is deleted from where it lives.
        let memberIds: [String]
    }

    @Published var route: Route = .launching
    @Published var landingView: LandingView = .menu
    /// The selected home section (the bottom menu bar's current tab).
    @Published var homeTab: HomeTab = .chats {
        willSet {
            // Remember where we came FROM, so ✕ returns there. Only on the way
            // in — re-entering search from search must not overwrite it.
            if newValue == .search && homeTab != .search { tabBeforeSearch = homeTab }
        }
    }

    /// Which tab the user was on when they opened search, so the search field's
    /// ✕ can put them back rather than guessing `.chats`.
    var tabBeforeSearch: HomeTab = .chats

    /// Leave search, restoring the tab that was showing before it.
    func exitSearch() {
        // The same instant switch a tab-bar tap gets (`searchAwareSelection`):
        // leaving through ✕ must not animate a bar back in over the field.
        var instant = Transaction()
        instant.disablesAnimations = true
        withTransaction(instant) { homeTab = tabBeforeSearch }
    }

    /// Search results waiting to be parked on: `sessionId -> ordinal`.
    ///
    /// Written by `openSearchResult` just before the push and consumed ONCE by
    /// `ChatScreen` when it appears. Not `@Published` and not on the route: it
    /// is a one-shot instruction, not view state, and putting it on `ChatRoute`
    /// (which is `Hashable` and compared for equality in several places) would
    /// turn one conversation into two distinct routes.
    var pendingJump: [String: Int64] = [:]

    /// Take the pending jump for a session, if any. Removing on read is what
    /// makes it one-shot: a later re-appear (a cover dismissing, a tab switch)
    /// must not re-park the reader on a message they have already left.
    func takePendingJump(_ sessionId: String) -> Int64? {
        pendingJump.removeValue(forKey: sessionId)
    }
    /// The NavigationStack path over the chat list. A session opened from the
    /// list/compose/push resets it to `[.session(id)]`; one opened from the
    /// archived screen appends, so the pop chain runs chat → archived → list.
    ///
    /// This is where "the user LEFT a conversation" is decided, for everything
    /// that has to end when they do.
    ///
    /// Popping the last conversation off the stack stops chat audio: a track
    /// playing over the list — with no visible card to control it — reads as
    /// a bug, not a feature. The path only changes on navigation, so
    /// lock-screen/background playback while parked IN a chat is untouched.
    /// (`ChatScreen.onDisappear` can't be this hook: it also fires under
    /// fullScreenCovers like the image viewer.) Each conversation the change
    /// dropped also reclaims its composer's staged strip, and for the same
    /// reason: `ComposerView` is docked in a `.safeAreaInset` that a cover
    /// tears down and puts back.
    @Published var chatPath: [ChatRoute] = [] {
        didSet {
            let open = Self.sessionIds(chatPath)
            let left = Self.sessionIds(oldValue).subtracting(open)
            if !left.isEmpty, open.isEmpty {
                AudioPlayerCenter.shared.stop()
            }
            for sessionId in left {
                chatStores[sessionId]?.leaveChat()
            }
            let openVisits = Self.issueVisitIds(chatPath)
            let leftVisits = Self.issueVisitIds(oldValue).subtracting(openVisits)
            for visitId in leftVisits {
                issueVisits.removeValue(forKey: visitId)
            }
        }
    }

    /// The conversations a path holds open. Their difference across a change is
    /// exactly the set the user just left — a cover or a sheet over a chat
    /// changes no route, so it names nobody.
    static func sessionIds(_ path: [ChatRoute]) -> Set<String> {
        var ids: Set<String> = []
        for route in path {
            if case .session(let sessionId) = route { ids.insert(sessionId) }
        }
        return ids
    }

    /// Whether the Chats tab is a split view — the list beside the open
    /// conversation — rather than a list that pushes it (`ChatSplit`). Set by
    /// `RootView` off the window's size classes.
    ///
    /// While it is on, every conversation the user opens DOCKS: the path is
    /// reset to `[.session(id)]` and the Chats tab is selected, wherever the
    /// open came from. That keeps one rule true — at most one conversation in
    /// the path, and it is the first route — which is what lets the one shared
    /// transcript webview stay in one `ChatScreen` at a time.
    @Published var splitView = false {
        didSet {
            guard splitView, !oldValue, dockedSession != nil else { return }
            // Unfolding over a conversation a search result pushed: it docks
            // in the Chats tab, so that is the tab to show.
            homeTab = .chats
        }
    }

    /// The conversation docked beside the list, if the split view holds one.
    var dockedSession: String? {
        Self.dockedSession(in: chatPath, splitView: splitView)
    }

    /// What the NavigationStack pushes: the path without the docked
    /// conversation, which the Chats tab draws in place instead.
    var stackPath: [ChatRoute] {
        get { Self.stackPath(chatPath, docked: dockedSession) }
        set { chatPath = dockedSession.map { [.session($0)] + newValue } ?? newValue }
    }

    static func dockedSession(in path: [ChatRoute], splitView: Bool) -> String? {
        guard splitView, case .session(let sessionId) = path.first else { return nil }
        return sessionId
    }

    static func stackPath(_ path: [ChatRoute], docked: String?) -> [ChatRoute] {
        docked == nil ? path : Array(path.dropFirst())
    }

    static func issueVisitIds(_ path: [ChatRoute]) -> Set<UUID> {
        Set(path.compactMap { route in
            guard case .projectIssue(let issue) = route else { return nil }
            return issue.id
        })
    }
    /// Landing / pairing status line (localized, already resolved).
    @Published var status: String?
    @Published var busy = false
    /// Non-nil while the pair-confirm screen is up.
    @Published var challenge: PairChallenge?
    @Published var scanPresented = false
    /// The hand-rolled logout confirm (`ConfirmDialog` in `RootView`). App-shell
    /// state, not screen state, so the overlay can dim the ENTIRE shell — tab
    /// bar included — and tab switches can't orphan a system presentation (the
    /// stock `.confirmationDialog` left `isPresented` latched true after a
    /// scrim dismiss, deadening the logout button).
    @Published var confirmLogout = false
    /// The session a swipe-delete is asking to confirm — hosted in `RootView`
    /// exactly like the logout confirm, and for the same latch/coverage reasons.
    @Published var confirmDeleteSession: String?
    /// The issue-list cancel waiting on the same root-hosted confirmation.
    @Published var confirmCancelIssue: PendingIssueCancel?
    /// The cron group a swipe-delete is asking to confirm, same host and reasons.
    @Published var confirmDeleteCronGroup: PendingCronGroupDelete?
    /// The conversation the list's long-press rename is editing — the one dialog
    /// here that takes input rather than a decision, hosted at the app root for
    /// the same latch/coverage reasons as the confirms.
    @Published var renameSession: PendingRename?
    /// Job id → name, learned from the scheduled-jobs list. See
    /// `rememberCronJobTitles`.
    @Published private(set) var cronJobTitles: [String: String] = [:]
    /// The scheduled job a swipe-delete is asking to confirm.
    @Published var confirmDeleteCronJob: PendingCronJobDelete?
    /// The scheduled-jobs list `CronJobsScreen` renders.
    ///
    /// Held here rather than in the screen's `@State` for the reason the chat
    /// list's rows are in `SessionIndex`: the delete confirm mounts at the app
    /// root (it must dim the whole shell), so the rows it removes have to be
    /// reachable from outside the screen. `nil` = never loaded; `[]` = proven
    /// empty — only the latter may say "no scheduled jobs".
    ///
    /// In memory only. It is re-fetched on every appear, so what survives here is
    /// one screen's worth of rows to paint while that lands — not a cache that
    /// can outlive the app and disagree with the gateway about what is scheduled.
    @Published private(set) var cronJobs: [CronJobSummary]?
    /// A cron mutation that failed, rendered by the jobs screen. Its own line, not
    /// `sessionNotice`: that belongs to the chat list's mutations, and would
    /// surface this on a screen the user already left.
    @Published var cronJobNotice: String?
    /// Transient pin/rename failure line, rendered by the list headers the way
    /// compose failures are. Cleared when the next mutation starts.
    @Published var sessionNotice: String?
    /// Whether the active binding is direct (drives push re-registration).
    @Published private(set) var directBound = false

    private var relayPreconnectInFlight = false
    private var directPreconnectInFlight = false
    /// The tap that LAUNCHED the process, handed over by the scene before this
    /// store exists (it is a `@StateObject`, built on the first body pass).
    private static var launchPushSession: String?
    private var chatStores: [String: ChatStore] = [:]
    /// Session ids in least→most recently used order, bounding the resident
    /// `chatStores` working set (`evictIdleStores`). Kept in sync with the map:
    /// `chatStore(for:)` promotes, eviction/reset removes.
    private var chatStoreLRU: [String] = []
    /// The resident `chatStores` cap. Beyond it, the least-recently-used idle
    /// (offscreen, not-pushed) stores are evicted so a long run that opens many
    /// conversations doesn't keep every store — and its buffer + timers —
    /// resident forever.
    static let maxResidentStores = 12
    private var transcriptHost: TranscriptHost?
    private var prewarmedDraftId: String?
    /// When the scene last reached `.background`; consumed by the next
    /// `didBecomeActive` to decide whether the warm webviews are recycled.
    private var backgroundedAt: Date?
    /// Bumped each time the warm webviews are replaced
    /// (`recycleWebHostsIfStale`). Screens that hold a host for their whole
    /// life key on it, so a screen showing the old webview is rebuilt around
    /// the new one instead of keeping a torn-down view on screen.
    @Published private(set) var webHostGeneration = 0
    /// The transcript's own generation, which the pushed `ChatScreen` is keyed
    /// on (`ChatScreenIdentity`). Separate from `webHostGeneration` because a
    /// conversation on screen swaps only once its replacement is ready
    /// (`swapTranscriptHostWhenSettled`), not at the moment of the recycle.
    @Published private(set) var transcriptHostGeneration = 0
    /// The staged replacement's wait, while one is in flight.
    private var transcriptSwap: AnyCancellable?
    /// The Deck tab's engine + its kept-warm shell webview, prewarmed once a
    /// binding reaches home and torn down with that binding.
    @Published private(set) var deckStore = DeckStore()
    @Published private(set) var projectsStore = ProjectsStore()
    private var _deckHost: DeckHost?
    let issueHostPool = IssueHostPool()
    private var issueVisits: [UUID: IssueVisit] = [:]
    /// Sessions with an archive/hide request on the wire — the per-session
    /// serialization gate (`pumpSessionMutation`).
    private var sessionMutationsInFlight: Set<String> = []
    /// Durable archive/hide retries. A bounded backoff keeps an offline app from
    /// hot-looping, while foreground/rebind explicitly wakes every pending id.
    private var sessionMutationRetryTasks: [String: Task<Void, Never>] = [:]
    private var sessionMutationRetryAttempts: [String: Int] = [:]
    private var sessionMutationGeneration = 0
    private static let sessionMutationRetryDelays: [Duration] = [
        .seconds(2), .seconds(5), .seconds(15), .seconds(30), .seconds(60),
    ]
    /// Sessions with a rename on the wire — `pumpRename`'s gate. Its own set,
    /// because a rename and an archive are independent requests that may fly at
    /// the same time; sharing the gate would serialize two unrelated PUTs.
    private var renamesInFlight: Set<String> = []
    /// `-baybo-open-home` (DEBUG): no gateway is bound, so archive/delete
    /// mutations resolve locally instead of failing + rolling back — the
    /// headless UI tests assert on the optimistic flip staying put.
    private var demoHomeMode = false

    #if DEBUG
        /// The session `-baybo-open-chat` pushes. The demo frame feeders key on
        /// it so they can only ever write into this throwaway conversation — a
        /// demo turn pushed into a REAL session (`-baybo-open-session`) would land
        /// in that session's durable mirror and registry row.
        static let debugSessionId =
            AppStoreScreenshotData.requested ? "appstore-safe-html-v2" : "debug-session"
    #endif

    /// XCTest sets this in the host app's environment; the unit bundle is HOSTED
    /// (see project.yml), so `BayboApp` still constructs this store at launch.
    static let testEnvironmentKey = "XCTestConfigurationFilePath"

    /// DEBUG-only on purpose: this gate turns the whole app boot into a no-op,
    /// and the test bundle only ever builds Debug. A release binary must have no
    /// environment variable that disables it.
    static var runningUnderTest: Bool {
        #if DEBUG
            return ProcessInfo.processInfo.environment[testEnvironmentKey] != nil
        #else
            return false
        #endif
    }

    init() {
        AppStore.shared = self
        // Under test the store must not boot the world: constructing the client
        // spins the tokio runtime and reads the keychain, and `restoreOnLaunch`
        // dials the gateway and rewrites the simulator's real `sessions.json`
        // out from under the suites. The unit tests drive their own stores with
        // injected clients and temp support dirs.
        if Self.runningUnderTest { return }
        // Deleting a conversation's durable files is only half of it: a resident
        // store holds that conversation's composer draft IN MEMORY and writes it
        // back on its next flush. Registered ahead of the fixture returns below —
        // a delete performed on another client arrives through an ordinary list
        // merge, which needs no fixture at all.
        SessionIndex.shared.onSessionsRemoved = { [weak self] sessionIds in
            for sessionId in sessionIds {
                if let store = self?.chatStores[sessionId] {
                    store.sessionWasHidden()
                } else {
                    InterjectionQueue(outbox: OutboxStore(sessionId: sessionId)).sessionWasHidden()
                }
            }
        }
        // The chat list's live unread/recency source: connection-global
        // `SessionActivity` pings land here for ANY session, subscribed or not.
        Baybo.client.setSessionListSink(sink: SessionActivityHandler())
        // Deck pushes are session-less by design; the connection-global sink
        // is the only way they reach a user parked on the Deck tab.
        Baybo.client.setDeckSink(sink: DeckEventsRelay(store: { AppStore.shared?.deckStore }))
        // Board invalidations are session-less; this is their only live route.
        Baybo.client.setProjectSink(
            sink: ProjectEventsRelay(store: { AppStore.shared?.projectsStore }))
        // The Settings Connection row's only source; the core delivers the
        // current carrier state at once, then every change.
        Baybo.client.setCarrierSink(sink: CarrierEventsRelay())
        // From launch on, whatever the binding: a direct carrier must be
        // retired the moment its network goes, and only the monitor knows.
        PathMonitor.start()
        #if DEBUG
        // UI-verification hooks: land straight on interaction-gated screens so
        // they are screenshotable/log-verifiable headlessly on the simulator.
        // `-baybo-landing-direct` opens the direct-login form; `-baybo-open-chat`
        // opens the chat screen unbound (the dial fails offline — the transcript
        // webview + bridge still come up, which is what these runs verify); a
        // back-pop from it lands on the (empty) chat list.
        // `BAYBO_DEBUG_DIRECT_URL` + `BAYBO_DEBUG_DIRECT_TOKEN` in the launch
        // environment log in exactly as the direct form would, binding a
        // simulator to a local gateway without typing (host pasteboard sync
        // overwrites `simctl pbcopy`). Environment rather than argv, which
        // lands in launch logs.
        let launchEnv = ProcessInfo.processInfo.environment
        if let url = launchEnv["BAYBO_DEBUG_DIRECT_URL"],
            let token = launchEnv["BAYBO_DEBUG_DIRECT_TOKEN"]
        {
            Task {
                if let failure = await directConnect(baseUrl: url, token: token) {
                    NSLog("baybo: debug direct login failed: %@", failure)
                }
            }
            return
        }
        if ProcessInfo.processInfo.arguments.contains("-baybo-landing-direct") {
            landingView = .direct
            route = .landing
            return
        }
        if ProcessInfo.processInfo.arguments.contains("-baybo-open-chat") {
            route = .home
            chatPath = [.session(Self.debugSessionId)]
            return
        }
        // `-baybo-open-session <id>`: push a REAL (bound, registry-known) session
        // headlessly. The demo sessions above are local-only, so a list merge on a
        // bound sim drops their row — and a mirror dies with its row — so anything
        // that has to survive a relaunch (a restored transcript, the image sizes it
        // carries) can only be verified on an UNBOUND sim, or on a session the
        // gateway actually knows.
        let args = ProcessInfo.processInfo.arguments
        if let flag = args.firstIndex(of: "-baybo-open-session"), flag + 1 < args.count {
            route = .home
            chatPath = [.session(args[flag + 1])]
            restoreOnLaunch()
            return
        }
        if ProcessInfo.processInfo.arguments.contains("-baybo-demo-switch") {
            route = .home
            chatPath = [.session("demo-a")]
            Task { @MainActor in
                try? await Task.sleep(for: .seconds(5))
                chatPath = [.session("demo-b")]
            }
            return
        }
        // `-baybo-open-home` lands on the tabbed home shell (chat list + bottom
        // menu bar) WITHOUT pushing a conversation, so the bar/header/sections
        // are screenshotable headlessly. Optional `-baybo-home-tab
        // <agents|projects|chats|settings>` preselects a section; a few demo rows
        // seed the list so content ghosts under the glass bar.
        if ProcessInfo.processInfo.arguments.contains("-baybo-open-home") {
            demoHomeMode = true
            let args = ProcessInfo.processInfo.arguments
            let appStoreData = AppStoreScreenshotData.requested
            let rowCount = appStoreData ? 10 : 6
            let appStorePreviews = [
                "demo-1": "Connected the knowledge base through MCP and indexed the Markdown sources.",
                "demo-2": "Mapped a quiet three-day route with trains, stays, and local food.",
                "demo-3": "Compared memory benchmarks and summarized the reproducible findings.",
                "demo-4": "Processed the transcript and captured the key software design principles.",
                "demo-5": "Compared developer tools and summarized the most useful engineering patterns.",
                "demo-6": "Reviewed the paper and mapped its architecture to practical agent harnesses.",
                "demo-7": "Compiled test coverage, crash reports, and performance signals for the week.",
                "demo-8": "Built an interactive HTML dashboard with live quality metrics.",
                "demo-9": "Verified the archive, signing, entitlements, and App Store screenshots.",
                "demo-10": "Seven specialist agents completed the implementation and review cycle.",
            ]
            // `-baybo-demo-pin` records the pin reorder in isolation: the bottom
            // row (demo-1, oldest) springs to the top ~2s in. Start with nothing
            // pinned so it lands at the very top, not below demo-3.
            let demoPin = args.contains("-baybo-demo-pin")
            if args.contains("-baybo-test-list-transcripts") {
                for (session, count) in [("demo-3", 8), ("demo-5", 65)] {
                    let rows: [[String: Any]] = (1...count).map { ordinal in
                        ["id": "\(session)-\(ordinal)", "role": ordinal.isMultiple(of: 2) ? "assistant" : "user",
                         "ordinal": ordinal, "content": "\(session) row \(ordinal)\n\n" +
                            String(repeating: "A sample message with enough text to wrap inside the transcript. ", count: 2)]
                    }
                    let mirror: [String: Any] = ["messages": rows, "lastOrdinal": count,
                                                 "oldestOrdinal": 1, "hasMoreOlder": false]
                    if let data = try? JSONSerialization.data(withJSONObject: mirror),
                       let json = String(data: data, encoding: .utf8) {
                        TranscriptStore.write(sessionId: session, stateJson: json)
                    }
                }
            }
            for i in 1...rowCount {
                SessionIndex.shared.recordUserSend(
                    sessionId: "demo-\(i)",
                    text: appStoreData
                        ? appStorePreviews["demo-\(i)"] ?? ""
                        : "Demo conversation number \(i)")
            }
            // Normalize archive state so repeated headless runs start identical
            // (the container persists across suite runs, and a UI test
            // deliberately leaves rows archived): only demo-2 starts archived.
            for i in 1...rowCount {
                SessionIndex.shared.setArchivedFlag("demo-\(i)", archived: i == 2)
                SessionIndex.shared.setPinnedFlag("demo-\(i)", pinned: !demoPin && i == 3)
            }
            // Titles + a couple of unread badges so the Telegram-style row (bold
            // title over grey preview, time + count) is screenshotable; demo-6
            // stays untitled to exercise the single-line fallback. Past-dated
            // activity bumps unread WITHOUT reordering (`at` isn't newer than the
            // row's `lastActive`), so the pin-reorder demo's ordering is intact.
            let demoTitles =
                appStoreData
                ? [
                    "demo-1": "LLM Wiki integration",
                    "demo-2": "Weekend trip planning",
                    "demo-3": "Memory benchmark review",
                    "demo-4": "Save interview notes to memory",
                    "demo-5": "Developer toolkit review",
                    "demo-6": "HGM paper and harness evolution",
                    "demo-7": "Release quality weekly",
                    "demo-8": "Interactive release dashboard",
                    "demo-9": "iOS release readiness",
                    "demo-10": "Agent team architecture",
                ]
                : [
                    "demo-1": "Ship the iOS chat list",
                    "demo-2": "Weekend trip planning",
                    "demo-3": "Refactor the sync loop",
                    "demo-4": "Groceries and errands",
                    "demo-5": "Design review notes",
                ]
            for (id, title) in demoTitles {
                SessionIndex.shared.applyTitle(sessionId: id, title: title)
            }
            // Reset unread first so repeated headless launches show a stable
            // count (it persists in sessions.json, so an unbalanced bump would
            // accumulate across runs), then seed exactly one on two rows.
            for i in 1...rowCount {
                SessionIndex.shared.clearUnread("demo-\(i)")
            }
            // Badge demo-1 / demo-5 (not the pinned demo-3) so the screenshot
            // shows a pinned-but-read row carrying only its tint, no glyph.
            for id in ["demo-1", "demo-5"] {
                SessionIndex.shared.noteActivity(sessionId: id, source: "assistant", atMillis: 0)
            }
            // The approval mark, seeded LIVE rather than statically: the flip
            // runs through `noteApprovalPending`, the same entry point the
            // connection-global `SessionUpdated` patch drives in production, so
            // a before/after screenshot pair proves the live path and not just
            // the renderer. Shoot at ~1s (no marks) and ~3s (three).
            //
            // Three cases in one frame: the mark on a PINNED row (demo-3, which
            // also keeps it clear of the centred notification-permission alert
            // on a fresh install), the mark beside an unread capsule (demo-5),
            // and a cron GROUP row surfacing a child fire's prompt
            // (demo-cron-2).
            if args.contains("-baybo-demo-approval") {
                Task { @MainActor in
                    try? await Task.sleep(for: .seconds(2))
                    for id in ["demo-3", "demo-5", "demo-cron-2"] {
                        SessionIndex.shared.noteApprovalPending(sessionId: id, pending: true)
                    }
                }
            }
            // Two fires of one scheduled job, so the CRON GROUP row (clock glyph,
            // newest fire's preview, summed unread) is screenshotable headlessly —
            // and so is the screen it pushes. They collapse into ONE row; that is
            // the whole feature (`docs/cron-groups.md`).
            for i in 1...2 {
                SessionIndex.shared.recordUserSend(
                    sessionId: "demo-cron-\(i)", text: "Overnight build is green; 3 PRs merged.")
                SessionIndex.shared.applyTitle(
                    sessionId: "demo-cron-\(i)", title: "Morning brief · 7/\(15 - i)")
                SessionIndex.shared.setCronGroupForDemo(
                    "demo-cron-\(i)", jobId: "demo-job", title: "Morning brief")
                SessionIndex.shared.clearUnread("demo-cron-\(i)")
                SessionIndex.shared.noteActivity(
                    sessionId: "demo-cron-\(i)", source: "assistant", atMillis: 0)
            }
            if demoPin {
                Task { @MainActor in
                    try? await Task.sleep(for: .seconds(2))
                    requestPin("demo-1", pinned: true)
                }
            }
            // `-baybo-demo-cron-pin`: pin the seeded cron GROUP ~2s in. The demo
            // fires are stamped at the epoch, so the group sits at the BOTTOM of
            // the list — the pin lifting it to the top is exactly the reorder the
            // feature exists for (a low-frequency job that would otherwise sink),
            // and this makes it screenshot-verifiable with no gateway.
            if args.contains("-baybo-demo-cron-pin") {
                Task { @MainActor in
                    try? await Task.sleep(for: .seconds(2))
                    requestCronPin(jobId: "demo-job", pinned: true)
                }
            }
            if let idx = args.firstIndex(of: "-baybo-home-tab"), idx + 1 < args.count {
                switch args[idx + 1] {
                case "deck": homeTab = .deck
                case "projects": homeTab = .projects
                case "settings": homeTab = .settings
                case "search": homeTab = .search
                default: homeTab = .chats
                }
            }
            // `-baybo-demo-logout-confirm`: raise the logout confirm dialog on
            // arrival so the overlay is screenshotable headlessly.
            if args.contains("-baybo-demo-logout-confirm") {
                confirmLogout = true
            }
            if args.contains("-baybo-demo-connection") {
                ConnectionStore.shared.apply(CarrierStatus(
                    carrier: .lan,
                    lastProbe: ProbeReport(
                        finishedAtMs: Int64(Date().timeIntervalSince1970 * 1000),
                        network: .wifi, endedOn: .lan,
                        tiers: [TierReport(tier: .lan, outcome: .ok),
                                TierReport(tier: .ipv6, outcome: .notOffered),
                                TierReport(tier: .ipv4, outcome: .notOffered),
                                TierReport(tier: .ipv4Punched, outcome: .skipped)])))
            }
            if args.contains("-baybo-demo-board") {
                homeTab = .projects
                chatPath = [.projectBoard(ProjectsStore.demoBoardId)]
            }
            if args.contains(IssueStore.demoCardArg) {
                homeTab = .projects
                chatPath = [
                    .projectBoard(ProjectsStore.demoBoardId),
                    .projectIssue(
                        ProjectIssueRoute(projectId: ProjectsStore.demoBoardId, number: 41)),
                ]
            }
            if AppStoreScreenshotData.launchesBoard,
                let project = projectsStore.projects.first(where: {
                    $0.name == AppStoreScreenshotData.boardProjectName
                })
            {
                homeTab = .projects
                chatPath = [.projectBoard(project.id)]
            }
            route = .home
            if args.contains("-baybo-demo-projects") { issueHostPool.prewarm() }
            return
        }
        #endif
        restoreOnLaunch()
    }

    /// Probe the durable binding and land on home (the chat list). No session
    /// is minted at launch — the compose button is the only session creator.
    ///
    /// The route is resolved HERE, synchronously, so the first committed frame is
    /// already the screen the launch ends on: both probes are synchronous
    /// keychain reads, and deferring them drew the `.launching` spinner and then
    /// the chat list ahead of a conversation a notification tap had asked for.
    private func restoreOnLaunch() {
        let paired = Baybo.client.pairedDevice()
        let direct = (try? Baybo.client.directStatus()) ?? nil
        directBound = direct != nil
        guard paired != nil || direct != nil else {
            route = .landing
            return
        }
        if directBound {
            // Detached, exactly as the foreground path runs it
            // (`didBecomeActive`). Awaiting it here put TWO REST round trips
            // (`GET /v1/push/params`, `POST /v1/push/register`, 30 s reply
            // budget each on a 20 s connect budget) in front of the chat
            // leg's warm-up, the chat list, the push-tap route and the
            // stranded-send resume — on the one code path where none of
            // them is on screen yet. Whether a given launch paid for it was
            // a race with the APNs token callback, which is what made it
            // feel intermittent. Nothing below needs its result.
            Task { await registerPushBestEffort() }
            preconnectDirectBestEffort()
        } else if paired != nil {
            preconnectRelayBestEffort()
        }
        route = .home
        // Ahead of the prewarm: a tapped conversation claims the one transcript
        // host for itself, so its page starts loading now instead of being
        // retargeted from a throwaway draft.
        if let sessionId = Self.launchPushSession {
            Self.launchPushSession = nil
            routeToSession(sessionId)
        }
        Task {
            prewarmTranscriptHost()
            prewarmDeckHost()
            prewarmIssueHosts()
            resumeStrandedSends()
            resumePendingSessionMutations()
        }
    }

    /// Sends that outlived the process. `ChatStore.send` enrols the outbox
    /// before it touches the network, so a kill in that window can leave a
    /// message for a session the gateway never heard of and the list never
    /// showed — unreachable from the UI and drained by nothing. Re-drive every
    /// session that still has one: the store ensures its remote row and looks
    /// each entry up before deciding whether a missing local row should be
    /// listed for redelivery. Idempotent and cheap on the common path; only the
    /// active server namespace is inspected.
    private func resumeStrandedSends() {
        for sessionId in OutboxStore.recoverableSessionIds(in: SessionIndex.supportDirectory()) {
            chatStore(for: sessionId).resumePersistedSends()
        }
    }

    /// Foreground hook (scenePhase → .active): re-arm APNs registration while
    /// no token landed, refresh the direct push binding or warm the relay leg,
    /// re-prove the direct carrier, and re-subscribe cached chat stores so
    /// catch-up does not wait for a screen to reappear.
    func didBecomeActive() {
        recycleWebHostsIfStale()
        reviveParkedWebHosts()
        SessionIndex.shared.reconcileAppBadge()
        if !AppDelegate.hasToken {
            AppDelegate.registerForPush()
        }
        if directBound {
            Task { await registerPushBestEffort() }
            preconnectDirectBestEffort()
        } else if Baybo.client.pairedDevice() != nil {
            preconnectRelayBestEffort()
        }
        // The other half of the `.background` barrier's carrier suspend:
        // re-prove the suspended direct carrier or retire it, then look for
        // one. Best-effort, and a no-op unless the binding is a relay one.
        Baybo.client.carrierForeground()
        for store in chatStores.values {
            store.scheduleReconnect()
        }
        // Re-armed on every foreground, not just launch: an LRU eviction can
        // cancel a recovery's timers mid-flight, and a recovery that failed
        // offline deserves the next live leg.
        resumeStrandedSends()
        resumePendingSessionMutations()
        // The deck's only live refresh signal is `DeckChanged`, and the gateway
        // broadcasts it to whoever is connected at that instant — no buffer, no
        // replay. A card installed while this device's leg was down therefore
        // never reaches an already-warm shell, which then shows it blank (or
        // not at all) until the app is relaunched, because `requestRefresh`
        // otherwise fires only on bridge-ready, on `DeckChanged` itself, and on
        // a layout rollback. One coalesced REST call per foreground closes that
        // whole class.
        deckStore.requestRefresh()
        if route == .home {
            prewarmTranscriptHost()
            prewarmDeckHost()
            prewarmIssueHosts()
        }
    }

    /// The scene reached `.background` — the start of the suspension window
    /// `recycleWebHostsIfStale` measures.
    func didEnterBackground() {
        backgroundedAt = Date()
        WebLifecycleLog.note(.app, "background")
    }

    /// A suspension at least this long replaces every warm webview on return.
    static let webHostRecycleInterval: TimeInterval = 5 * 60

    /// `webHostRecycleInterval`, unless a DEBUG launch passes
    /// `-baybo-web-recycle-after <seconds>` so the recycle can be driven on a
    /// simulator without waiting out the real interval.
    private static var effectiveWebHostRecycleInterval: TimeInterval {
        #if DEBUG
            let args = ProcessInfo.processInfo.arguments
            if let flag = args.firstIndex(of: "-baybo-web-recycle-after"), flag + 1 < args.count,
                let seconds = TimeInterval(args[flag + 1])
            {
                return seconds
            }
        #endif
        return webHostRecycleInterval
    }

    /// After a long suspension, rebuild the transcript, deck and issue
    /// webviews from scratch — what killing and relaunching the app does.
    ///
    /// iOS reclaims a suspended app's WebKit GPU and Networking processes under
    /// memory pressure while leaving its WebContent processes alive. The page
    /// never dies, so no termination callback fires and nothing reloads; WebKit
    /// relaunches the GPU process on resume, but on device the surviving view
    /// kept trying to reach the reclaimed one (`BERenderingVisibilitySink …
    /// does not exist` on every attach) and every conversation the one shared
    /// transcript webview was pointed at stayed white until the process was
    /// killed. There is no public signal that those helpers died, so the
    /// length of the suspension stands in for it. A fresh `WKWebView` brings
    /// fresh process bindings; a reload of the old one would not.
    ///
    /// The rebuilt pages restore from the mirror / store exactly as a cold
    /// launch would, so the cost is a document load per host.
    private func recycleWebHostsIfStale() {
        guard let since = backgroundedAt else { return }
        backgroundedAt = nil
        let suspended = Date().timeIntervalSince(since)
        WebLifecycleLog.note(.app, "foreground after \(Int(suspended))s")
        guard suspended >= Self.effectiveWebHostRecycleInterval, route == .home else { return }
        WebLifecycleLog.note(.app, "recycling warm webviews")
        recycleTranscriptHost()
        if let old = _deckHost {
            old.teardown()
            _deckHost = DeckHost(store: deckStore)
        }
        issueHostPool.recycle()
        webHostGeneration += 1
    }

    /// A conversation on screen is double-buffered: the replacement loads
    /// BEHIND the old webview, is put back where the reader was, and only then
    /// takes its place — one swap instead of a blank, a newest-edge paint and a
    /// jump. With nothing on screen the new host is simply prewarmed on a fresh
    /// draft, as at launch.
    private func recycleTranscriptHost() {
        guard let old = transcriptHost else { return }
        guard case .session(let sessionId) = chatPath.last, let stage = old.webView.superview
        else {
            transcriptHost = nil
            prewarmTranscriptHost()
            transcriptHostGeneration += 1
            retire(old)
            return
        }
        transcriptSwap?.cancel()
        let fresh = TranscriptHost(store: chatStore(for: sessionId))
        fresh.bridge.inheritComposerGeometry(from: old.bridge)
        fresh.webView.frame = old.webView.frame
        fresh.webView.autoresizingMask = [.flexibleWidth, .flexibleHeight]
        stage.insertSubview(fresh.webView, belowSubview: old.webView)

        // Nil until the old page answers: whether there is a place to restore
        // at all decides what "settled" means.
        let restoring = CurrentValueSubject<Bool?, Never>(nil)
        old.bridge.captureReadingPosition { [weak fresh] position in
            WebLifecycleLog.note(
                .transcript, position == nil ? "no reading position" : "reading position captured")
            if let position { fresh?.bridge.restoreReadingPosition(position) }
            restoring.send(position != nil)
        }
        let settled = Publishers.CombineLatest3(
            fresh.bridge.$contentVisible, fresh.bridge.$readingPositionSettled, restoring
        )
        .filter { visible, positioned, restoring in
            guard visible, let restoring else { return false }
            return !restoring || positioned
        }
        .map { _ in "settled" }
        let timeout = Just("timed out").delay(
            for: .seconds(Self.transcriptSwapTimeout), scheduler: DispatchQueue.main)
        transcriptSwap = settled.merge(with: timeout).first()
            .sink { [weak self] outcome in
                WebLifecycleLog.note(.transcript, "swapped in rebuilt page (\(outcome))")
                self?.transcriptHost = fresh
                self?.transcriptHostGeneration += 1
                self?.transcriptSwap = nil
                self?.retire(old)
            }
    }

    /// The longest a staged transcript may take to load and settle before it is
    /// swapped in anyway.
    private static let transcriptSwapTimeout: TimeInterval = 2

    /// The outgoing ChatScreen's `onDisappear` flushes the old page's debounced
    /// `persist` through the old bridge; keep its message handler installed long
    /// enough for that write to land in the mirror.
    private func retire(_ old: TranscriptHost) {
        Task { @MainActor in
            try? await Task.sleep(for: Self.recycledHostGrace)
            old.teardown()
        }
    }

    private static let recycledHostGrace: Duration = .seconds(2)

    /// A parked crash-looping webview (`CrashReloadBudget`) gets one more
    /// reload on every return to the foreground.
    private func reviveParkedWebHosts() {
        transcriptHost?.bridge.reviveIfParked()
        _deckHost?.bridge.reviveIfParked()
        issueHostPool.reviveParked()
    }

    /// The app is leaving the foreground. Every resident conversation's unsent
    /// draft goes to disk NOW rather than on the composer's debounce, because a
    /// suspended process is one the system may never resume — and the user did
    /// not throw the message away, they switched apps.
    func willLeaveForeground() {
        for store in chatStores.values {
            store.flushDraft()
        }
    }

    private func registerPushBestEffort() async {
        do {
            if let deviceId = try await Baybo.client.registerPush() {
                NSLog(
                    "baybo: direct push binding registered — device=%@ env=%@",
                    deviceId,
                    Baybo.apnsEnvironmentName)
            }
        } catch {
            NSLog("baybo: direct push registration failed: %@", bayboErrorText(error))
        }
    }

    private func preconnectRelayBestEffort() {
        guard !relayPreconnectInFlight else { return }
        relayPreconnectInFlight = true
        Task { @MainActor in
            defer { relayPreconnectInFlight = false }
            do {
                try await Baybo.client.relayPreconnect()
                resumePendingSessionMutations()
            } catch {
                NSLog("baybo: relay preconnect: %@", String(describing: error))
            }
        }
    }

    /// Warm the direct device leg so the list receives live `SessionActivity`
    /// while parked on it with no chat open (the direct analogue of relay's
    /// preconnect). Best-effort; the core coalesces a redundant dial.
    private func preconnectDirectBestEffort() {
        guard !directPreconnectInFlight else { return }
        directPreconnectInFlight = true
        Task { @MainActor in
            defer { directPreconnectInFlight = false }
            do {
                try await Baybo.client.directPreconnect()
                resumePendingSessionMutations()
            } catch {
                NSLog("baybo: direct preconnect: %@", String(describing: error))
            }
        }
    }

    // MARK: - Scan-to-pair

    func handleScan(payload: String) {
        scanPresented = false
        guard let target = parsePairQr(text: payload) else {
            status = Lang.shared.t("scan.notBaybo")
            return
        }
        Haptics.success()
        pairBegin(target: target)
    }

    private func pairBegin(target: PairTarget) {
        status = Lang.shared.t("pair.connecting")
        busy = true
        Task {
            defer { busy = false }
            do {
                let challenge = try await Baybo.client.pairBegin(
                    target: target,
                    onAbort: PairAbortHandler(store: self)
                )
                status = nil
                self.challenge = challenge
            } catch {
                status = Lang.shared.t("pair.failed", bayboErrorText(error))
            }
        }
    }

    func confirmPair(accepted: Bool) {
        guard let challenge else { return }
        status = Lang.shared.t(accepted ? "pair.confirming" : "pair.cancelling")
        busy = true
        Task {
            defer { busy = false }
            do {
                _ = try await Baybo.client.pairConfirm(
                    deviceId: challenge.deviceId, accepted: accepted)
                self.challenge = nil
                status = nil
                directBound = false
                await enterHomeBinding()
            } catch {
                self.challenge = nil
                // The decline path errors by design ("pairing cancelled") —
                // render it as the neutral cancelled line, not a failure.
                status = accepted
                    ? Lang.shared.t("pair.failed", bayboErrorText(error))
                    : Lang.shared.t("pair.cancelled")
            }
        }
    }

    /// Gateway-side abort while the confirm screen is up: dismiss it.
    func pairAborted(reason: String) {
        challenge = nil
        status = Lang.shared.t("pair.cancelledReason", reason)
    }

    // MARK: - Direct login

    func directConnect(baseUrl: String, token: String) async -> String? {
        busy = true
        defer { busy = false }
        do {
            _ = try await Baybo.client.directLogin(baseUrl: baseUrl, token: token)
            directBound = true
            await registerPushBestEffort()
            await enterHomeBinding()
            return nil
        } catch let error as BayboError {
            if case .InvalidToken = error {
                return Lang.shared.t("direct.invalidToken")
            }
            return Lang.shared.t("direct.failed", bayboErrorText(error))
        } catch {
            return Lang.shared.t("direct.failed", bayboErrorText(error))
        }
    }

    // MARK: - Chat navigation

    func chatStore(for sessionId: String) -> ChatStore {
        noteStoreUsed(sessionId)
        if let store = chatStores[sessionId] {
            return store
        }
        let store = ChatStore(sessionId: sessionId)
        chatStores[sessionId] = store
        return store
    }

    /// Promote a session to most-recently-used in the LRU ordering.
    private func noteStoreUsed(_ sessionId: String) {
        chatStoreLRU.removeAll { $0 == sessionId }
        chatStoreLRU.append(sessionId)
    }

    func transcriptHost(for sessionId: String) -> TranscriptHost {
        if let host = transcriptHost {
            return host
        }
        let host = TranscriptHost(store: chatStore(for: sessionId))
        transcriptHost = host
        return host
    }

    /// The deck shell webview, kept warm for the binding's lifetime and torn
    /// down in `resetChatStores`.
    func deckHost() -> DeckHost {
        if let host = _deckHost {
            return host
        }
        let host = DeckHost(store: deckStore)
        _deckHost = host
        return host
    }

    func issueVisit(for route: ProjectIssueRoute) -> IssueVisit {
        if let visit = issueVisits[route.id] { return visit }
        let visit = IssueVisit(
            id: route.id,
            projectId: route.projectId,
            number: route.number,
            pool: issueHostPool,
            seed: projectsStore.issueSeed(projectId: route.projectId, number: route.number))
        issueVisits[route.id] = visit
        return visit
    }

    /// Open an existing session from the list.
    func openSession(_ sessionId: String) {
        Task {
            await activateSession(sessionId, ensureListed: true)
        }
    }

    /// Open a session from the archived screen: append, so the pop chain runs
    /// chat → archived → list.
    func openArchivedSession(_ sessionId: String) {
        Task {
            await activateSession(sessionId, ensureListed: true, appendToPath: true)
        }
    }

    /// The Chats header's ☰ menu entry: push the archived list. Guarded so a
    /// stray double-tap can't stack two copies.
    func openArchived() {
        guard !chatPath.contains(.archived) else { return }
        chatPath.append(.archived)
    }

    func openProjectBoard(_ projectId: String) {
        let route = AppStore.ChatRoute.projectBoard(projectId)
        guard chatPath.last != route else { return }
        projectsStore.recordOpened(projectId)
        chatPath.append(route)
        Task { await projectsStore.refreshBoard(projectId) }
    }

    func openProjectIssue(project: String, number: Int64) {
        if case .projectIssue(let current) = chatPath.last,
            current.projectId == project, current.number == number
        {
            return
        }
        let issue = ProjectIssueRoute(projectId: project, number: number)
        _ = issueVisit(for: issue)
        chatPath.append(.projectIssue(issue))
    }

    /// File a card on a board, opening in the column the board was showing.
    func openNewIssue(project: String, status: IssueStatus) {
        let route = AppStore.ChatRoute.newIssue(project: project, status: status)
        guard chatPath.last != route else { return }
        chatPath.append(route)
    }

    func openNewProject() {
        guard !chatPath.contains(.newProject) else { return }
        chatPath.append(.newProject)
    }

    /// Open a conversation from a search result, parking it on the matched
    /// message.
    ///
    /// `keepTab` is what makes the results survive the round trip. The push
    /// lands on the OUTER NavigationStack, which WRAPS the whole TabView, so the
    /// conversation covers the shell and the tab selection is simply preserved
    /// underneath it — popping returns to the Search tab with its query and
    /// results still there. Forcing `.chats` (which every other open does, and
    /// rightly: a conversation belongs to Chats) would strand them.
    ///
    /// The ordinal rides in `pendingJump` rather than on the route: `ChatRoute`
    /// is `Hashable` and several places compare `.session(id)` for equality, so
    /// a payload would make the same conversation two different routes and let
    /// it stack. `ChatScreen` consumes the entry when it appears — re-issuing on
    /// appear, rather than calling the bridge here, is also what survives the
    /// `TranscriptHost` being rebuilt between this call and the screen mounting.
    ///
    /// `ordinal == nil` is a title match: the conversation opens where it
    /// normally would, with no jump. It CLEARS any entry rather than leaving it,
    /// so a jump left unconsumed for this session cannot fire in its place.
    func openSearchResult(sessionId: String, ordinal: Int64?) {
        if let ordinal {
            pendingJump[sessionId] = ordinal
        } else {
            pendingJump.removeValue(forKey: sessionId)
        }
        Task {
            await activateSession(
                sessionId, ensureListed: true, appendToPath: true, keepTab: true)
        }
    }

    /// The ☰ menu's second entry: push the live scheduled jobs. Guarded like
    /// `openArchived`.
    func openCronJobs() {
        guard !chatPath.contains(.cronJobs) else { return }
        chatPath.append(.cronJobs)
    }

    /// The Deck header's ☰ menu entry: push the card recycle bin. Guarded like
    /// `openArchived`.
    func openDeckRecycle() {
        guard !chatPath.contains(.deckRecycle) else { return }
        chatPath.append(.deckRecycle)
    }

    /// Tapping a cron group row: push that job's fires. Guarded like `openArchived`.
    func openCronGroup(_ jobId: String) {
        guard !chatPath.contains(.cronGroup(jobId)) else { return }
        chatPath.append(.cronGroup(jobId))
    }

    /// Open a fire from inside its group: a normal push over the fire list, so it
    /// slides in like any conversation and backs out the archived-screen way —
    /// chat → fire list → main list.
    ///
    /// An earlier version dropped the fire list from the back stack once the push
    /// settled, so Back would skip straight to the main list (a fire is an
    /// ordinary conversation the group merely *collects*). But `NavigationStack`
    /// keys its path POSITIONALLY, so collapsing `[.cronGroup, .session]` →
    /// `[.session]` doesn't "remove the middle" — it rebuilds the `.session`
    /// destination at its new depth (0), tearing down and remounting the whole
    /// `ChatScreen`. That surfaced first as a pop animation, then — once the pop
    /// was suppressed — as a one-frame page flash the slide had been masking. No
    /// path trim can avoid it, so the drill-in stays a plain push.
    func openCronGroupSession(_ sessionId: String) {
        Task {
            await activateSession(sessionId, ensureListed: true, appendToPath: true)
        }
    }

    var canEditCronPreflight: Bool {
        #if DEBUG
            return !demoHomeMode
        #else
            return true
        #endif
    }

    /// Fetch the owner's live scheduled jobs for `CronJobsScreen`.
    ///
    /// Deliberately a plain async read that throws, not an optimistic mutation
    /// through `SessionIndex`: there is nothing local to reconcile. The screen is
    /// the only reader, it owns the result, and it renders the failure itself —
    /// so this neither caches nor writes a `sessionNotice` (which belongs to the
    /// chat list's own mutations and would surface a cron error on a screen the
    /// user already left).
    @discardableResult
    func loadCronJobs() async throws -> [CronJobSummary] {
        #if DEBUG
            if demoHomeMode {
                let demo = Self.demoCronJobs()
                rememberCronJobTitles(demo)
                cronJobs = demo
                return demo
            }
        #endif
        let jobs = try await Baybo.client.chatListCronJobs()
        rememberCronJobTitles(jobs)
        cronJobs = jobs
        return jobs
    }

    /// Pause or resume a job: flip the row now, send, and take the list back from
    /// the gateway on success.
    ///
    /// That refetch is not belt-and-braces. Resuming recomputes the next trigger
    /// **server-side** (from now — a job paused over a weekend must not fire five
    /// times on Monday), and only the scheduler can say when that is. The
    /// optimistic row therefore carries no next trigger at all until the refetch
    /// lands, rather than a stale one it has no way to recompute.
    func requestCronPaused(_ jobId: String, paused: Bool) {
        cronJobNotice = nil
        let rollback = cronJobs
        applyCronPause(jobId, paused: paused)
        #if DEBUG
            if demoHomeMode { return }
        #endif
        Task { @MainActor in
            do {
                try await Baybo.client.chatSetCronPaused(jobId: jobId, paused: paused)
                // Already applied; a failure to REFETCH leaves the optimistic row
                // standing (it is right about the status) and the next appear
                // reconciles the trigger.
                _ = try? await loadCronJobs()
            } catch {
                cronJobs = rollback
                cronJobNotice = Lang.shared.t(
                    paused ? "cronJobs.pauseFailed" : "cronJobs.resumeFailed")
            }
        }
    }

    /// Raise the delete confirm for a swiped job.
    func promptDeleteCronJob(_ jobId: String, name: String) {
        withAnimation(ConfirmDialog.enterMotion) {
            confirmDeleteCronJob = PendingCronJobDelete(jobId: jobId, name: name)
        }
    }

    /// Delete a scheduled job, after the confirm: drop the row and send.
    ///
    /// The job stops firing and goes to the gateway's recycle bin. Its execution
    /// records are untouched — they are ordinary conversations, and the chat list
    /// keeps showing them under the title each fire snapshotted. (The mirror
    /// gesture, deleting the GROUP, clears those records and leaves the job
    /// running: `requestDeleteGroup`.)
    func requestDeleteCronJob(_ jobId: String) {
        cronJobNotice = nil
        let rollback = cronJobs
        cronJobs?.removeAll { $0.id == jobId }
        #if DEBUG
            if demoHomeMode { return }
        #endif
        Task { @MainActor in
            do {
                try await Baybo.client.chatDeleteCronJob(jobId: jobId)
            } catch {
                cronJobs = rollback
                cronJobNotice = Lang.shared.t("cronJobs.deleteFailed")
            }
        }
    }

    /// Both directions drop the next trigger: pausing because the gateway does,
    /// and resuming because the new one is the scheduler's to compute.
    ///
    /// So a paused row reads "Paused" at once, while a resumed one shows an empty
    /// meta column for the round trip it takes the refetch to land. That blank is
    /// deliberate: the honest answer to "when does this next run" is not yet
    /// known here, and the alternatives are inventing a time or showing the stale
    /// one the job had before it was ever paused.
    private func applyCronPause(_ jobId: String, paused: Bool) {
        guard let index = cronJobs?.firstIndex(where: { $0.id == jobId }) else { return }
        cronJobs?[index] = cronJobs![index].with(
            status: paused ? .disabled : .enabled, nextTriggerAt: nil)
    }

    /// A job's name, kept so `CronGroupScreen` can title itself for a job whose
    /// fires cannot: a group is a view over its fires, so a job that has never
    /// fired has no members to read a title from, and the screen would otherwise
    /// head a specific job's page with the generic "Scheduled task".
    ///
    /// A cache with no staleness problem, because it cannot be consulted while
    /// wrong: a fire-less group is reachable ONLY from the jobs list — the chat
    /// list's group row exists only where fires do — so the one path that needs
    /// this always fills it moments earlier. Once fires exist they carry the
    /// live title themselves and win.
    private func rememberCronJobTitles(_ jobs: [CronJobSummary]) {
        for job in jobs where !job.title.isEmpty {
            cronJobTitles[job.id] = job.title
        }
    }

    #if DEBUG
        /// `-baybo-open-home`'s cron job fixture: a live job, a paused one, and a
        /// titleless one (the prompt fallback) — so the screen is screenshot- and
        /// XCUITest-verifiable with no gateway.
        ///
        /// All recurring, because the list is: a one-shot is dropped in
        /// `list_cron_jobs` and could never reach a real screen, so seeding one
        /// would be a fixture for a state production cannot produce.
        ///
        /// The live one is keyed to the seeded cron GROUP (`demo-job`), so tapping
        /// it opens that job's two demo fires: the list → job → its history path
        /// is the whole point of the tap, and this is what makes it drivable.
        private static func demoCronJobs() -> [CronJobSummary] {
            let iso = ISO8601DateFormatter()
            let now = Date()
            return [
                CronJobSummary(
                    preflight: nil,
                    id: "demo-job",
                    title: "Morning brief",
                    prompt: "Summarize overnight CI and the open PRs",
                    expr: "0 9 * * *",
                    timezone: "Asia/Shanghai",
                    status: .enabled,
                    nextTriggerAt: iso.string(from: now.addingTimeInterval(3 * 3600)),
                    lastTriggeredAt: iso.string(from: now.addingTimeInterval(-21 * 3600)),
                    builtin: false),
                CronJobSummary(
                    preflight: nil,
                    id: "demo-job-paused",
                    title: "Weekly digest",
                    prompt: "Round up the week",
                    expr: "0 18 * * FRI",
                    timezone: "UTC",
                    status: .disabled,
                    nextTriggerAt: nil,
                    lastTriggeredAt: nil,
                    builtin: false),
                CronJobSummary(
                    preflight: nil,
                    id: "demo-job-nameless",
                    title: "",
                    prompt: "Remind me to renew the TLS certificate",
                    expr: "*/30 * * * *",
                    timezone: "UTC",
                    status: .enabled,
                    nextTriggerAt: iso.string(from: now.addingTimeInterval(12 * 60)),
                    lastTriggeredAt: nil,
                    builtin: false),
            ]
        }
    #endif

    /// Clear a cron group's badge in ONE round-trip: the gateway resolves each
    /// session's own tail ordinal, which the list does not have.
    ///
    /// Without this the feature is cosmetic — a `*/30` job becomes one row
    /// wearing a `48` badge that the user has no way to clear. `sessionIds` are
    /// the group's **visible** members; a fire that escaped (pinned, archived)
    /// clears itself where it lives.
    func requestMarkGroupRead(_ sessionIds: [String]) {
        guard !sessionIds.isEmpty else { return }
        Task {
            do {
                try await SessionIndex.shared.markingRead(sessionIds) {
                    try await Baybo.client.chatMarkManyRead(sessionIds: sessionIds)
                }
            } catch {
                // The optimistic clear stands: the next list merge reconciles the
                // badge to server truth either way, so a failure costs one stale
                // refresh, not a wrong number.
                NSLog("baybo: mark group read: %@", bayboErrorText(error))
            }
        }
    }

    /// Compose: mint or reuse a local draft id. The durable gateway row is
    /// created on first send, so abandoned drafts do not pollute the session list.
    ///
    /// A new chat left UNSENT with something in its composer is re-opened rather
    /// than replaced. It has to be: a draft session has no registry row and no
    /// gateway row, so its uuid is the only handle that exists anywhere, and
    /// minting a fresh one would strand what the user wrote in a conversation
    /// nothing on the device can ever name again. Emptying the composer retires
    /// the draft (`DraftStore.write` deletes an empty one), and the next compose
    /// mints exactly as before — which is also why at most one can ever be
    /// waiting.
    func startNewChat() async -> String? {
        let sessionId: String
        if let unsent = unsentDraftSessionId() {
            sessionId = unsent
        } else {
            sessionId = prewarmedDraftId ?? newChatSessionId()
            prewarmedDraftId = nil
        }
        await activateSession(sessionId, ensureListed: false)
        return nil
    }

    private func unsentDraftSessionId() -> String? {
        Self.unsentDraftSessionId(in: SessionIndex.supportDirectory()) {
            SessionIndex.shared.contains(sessionId: $0)
        }
    }

    /// The new-chat draft waiting to be resumed, if there is one: a session with
    /// a draft on disk that has never been SENT from. Newest wins, for the case
    /// a previous build (or a crash mid-compose) left more than one behind.
    ///
    /// "Never sent from" takes two proofs, not one. A registry row is the
    /// ordinary one — a row means the conversation exists, and it is reachable
    /// from the list, where its own draft comes back on the tap. But the row is
    /// written by `ChatStore.dispatchSend` only AFTER `ensureRemoteSession()`
    /// succeeds, so a first send made OFFLINE leaves the conversation row-less
    /// with a message queued in its outbox; type one more line into it and
    /// compose would re-open the conversation you just sent to, believing it new.
    /// A persisted outbox is that second proof, and it is exactly as durable as
    /// the draft it is being compared against.
    ///
    /// Not `private`, and takes its inputs rather than reading the singletons:
    /// `startNewChat` is its only production caller, but `AppStore.init` refuses
    /// to boot under test (`runningUnderTest`), so a test drives the decision
    /// directly against a temp support root.
    static func unsentDraftSessionId(
        in supportDirectory: URL, isListed: (String) -> Bool
    ) -> String? {
        let sent = Set(OutboxStore.pendingSessionIds(in: supportDirectory))
        return DraftStore.sessionIds(in: supportDirectory)
            .filter { !isListed($0) && !sent.contains($0) }
            .max {
                DraftStore.modified(sessionId: $0, in: supportDirectory)
                    < DraftStore.modified(sessionId: $1, in: supportDirectory)
            }
    }

    /// The Deck empty-board CTA. First tap: open a fresh chat on the Chats
    /// tab and auto-send an ordinary-language card request (seed the store BEFORE
    /// activating so `ComposerView` sends it on appear), tracking the session
    /// as the in-flight setup. A re-tap while it's still running (no card
    /// yet) returns to THAT chat instead of spawning a duplicate — the
    /// tracked session clears once a card lands (`DeckStore.refreshNow`).
    func startCardDraft(prompt: String) {
        if let existing = deckStore.setupSessionId {
            Task { await activateSession(existing, ensureListed: false) }
            return
        }
        let sessionId = prewarmedDraftId ?? newChatSessionId()
        prewarmedDraftId = nil
        chatStore(for: sessionId).initialDraft = prompt
        deckStore.setSetupSession(sessionId)
        Task { await activateSession(sessionId, ensureListed: false) }
    }

    private func prewarmTranscriptHost() {
        guard route == .home, transcriptHost == nil else { return }
        let sessionId = newChatSessionId()
        prewarmedDraftId = sessionId
        _ = transcriptHost(for: sessionId)
    }

    private func prewarmDeckHost() {
        guard route == .home, _deckHost == nil else { return }
        _ = deckHost()
    }

    private func prewarmIssueHosts() {
        guard route == .home else { return }
        issueHostPool.prewarm()
    }

    /// The door for a notification tap, from the UIKit callbacks that sit
    /// outside the SwiftUI environment. A tap that launched the process reaches
    /// the scene before this store exists; it waits for `restoreOnLaunch`.
    static func routeFromNotification(_ sessionId: String) {
        if let shared {
            shared.routeToSession(sessionId)
        } else {
            launchPushSession = sessionId
        }
    }

    /// A push-notification tap targeting `sessionId`: route straight into that
    /// conversation. An unbound app has no conversation to open.
    ///
    /// The path is written in THIS turn and without animation. A tap arrives
    /// from outside the app, so there is no screen of ours to slide away from:
    /// a deferred, animated write showed the chat list first and then pushed
    /// the conversation over it.
    func routeToSession(_ sessionId: String) {
        guard route == .home else { return }
        var transaction = Transaction()
        transaction.disablesAnimations = true
        withTransaction(transaction) {
            openSession(sessionId, ensureListed: true)
        }
        Task { await evictIdleStores() }
    }

    /// Select the foreground session. The FFI transport keeps one global chat
    /// leg per binding; each opened session subscribes on that leg and keeps its
    /// sink registered for offscreen buffering. Push-tap routing deliberately
    /// keeps the reset path even for an archived session — backing out lands on
    /// the main list, and the row stays reachable via the ☰ menu.
    private func activateSession(
        _ sessionId: String, ensureListed: Bool, appendToPath: Bool = false,
        keepTab: Bool = false
    ) async {
        openSession(
            sessionId, ensureListed: ensureListed, appendToPath: appendToPath, keepTab: keepTab)
        await evictIdleStores()
    }

    private func openSession(
        _ sessionId: String, ensureListed: Bool, appendToPath: Bool = false,
        keepTab: Bool = false
    ) {
        if ensureListed {
            SessionIndex.shared.touch(sessionId: sessionId)
        }
        _ = transcriptHost(for: sessionId)
        // A conversation always belongs to the Chats section — backing out of it
        // must land on the list, whatever tab launched the compose/push.
        //
        // `keepTab` is the one exception: a SEARCH hit's conversation should back
        // out to the results that found it, and since this push covers the whole
        // TabView, leaving the selection alone is all that takes.
        //
        // The split view docks every conversation in the Chats tab instead, so
        // there is no push to back out of and the tab follows it (`splitView`).
        if !keepTab || splitView { homeTab = .chats }
        if appendToPath && !splitView {
            if chatPath.last != .session(sessionId) {
                chatPath.append(.session(sessionId))
            }
        } else {
            chatPath = [.session(sessionId)]
        }
    }

    // MARK: - Archive / delete (optimistic, serialized per session)

    /// Raise the delete confirm (`ConfirmDialog` in `RootView`) for a swiped row.
    func promptDeleteSession(_ sessionId: String) {
        withAnimation(ConfirmDialog.enterMotion) {
            confirmDeleteSession = sessionId
        }
    }

    /// Raise the cancel confirm for a card selected from the board list.
    func promptCancelIssue(projectId: String, number: Int64) {
        withAnimation(ConfirmDialog.enterMotion) {
            confirmCancelIssue = PendingIssueCancel(projectId: projectId, number: number)
        }
    }

    /// Raise the delete confirm for a swiped **cron group**, snapshotting the
    /// members it will delete (see `PendingCronGroupDelete`). A group with no
    /// visible member cannot be swiped — it has no row — so the guard is only a
    /// belt against a racing merge emptying it mid-gesture.
    func promptDeleteCronGroup(jobId: String, memberIds: [String]) {
        guard !memberIds.isEmpty else { return }
        withAnimation(ConfirmDialog.enterMotion) {
            confirmDeleteCronGroup = PendingCronGroupDelete(jobId: jobId, memberIds: memberIds)
        }
    }

    /// Rebuild one conversation's transcript from the gateway — the per-session
    /// escape hatch ([docs/transcript.md]). Nothing here is a server call: it
    /// discards this device's local rendering and lets the cold path re-derive
    /// it, so the store it materialises is the one the next visit would have
    /// opened anyway.
    ///
    /// Committed straight off the menu row, with no confirm in front of it. It
    /// takes nothing away that the gateway cannot hand back — the row, the
    /// outbox and the server's copy are all untouched — so the honest cost of
    /// tapping it by accident is one refetch, which is not a decision worth
    /// stopping the user for.
    func requestResync(_ sessionId: String) {
        Haptics.tap()
        chatStore(for: sessionId).resync(transcript: transcriptHost?.bridge)
    }

    /// Raise the rename editor for a long-pressed row, seeded with what the row
    /// currently shows. No row, nothing to rename.
    func promptRename(_ sessionId: String) {
        guard let row = SessionIndex.shared.rows.first(where: { $0.id == sessionId })
        else { return }
        withAnimation(ConfirmDialog.enterMotion) {
            renameSession = PendingRename(
                sessionId: sessionId,
                seed: RenameTitle.seed(title: row.title, userText: row.userText))
        }
    }

    /// Rename, optimistically: the row's first line changes at once and the PUT
    /// follows. `title` is already `RenameTitle.normalized`, so it is exactly
    /// what the gateway will store — the patch it broadcasts back changes
    /// nothing on this device, and every peer converges on the same string.
    func requestRename(_ sessionId: String, title: String) {
        sessionNotice = nil
        SessionIndex.shared.beginRename(sessionId, title: title)
        pumpRename(sessionId)
    }

    /// Archive or unarchive, optimistically: the row moves lists at once and
    /// the PUT follows. Also the undo path (the toast's 撤销 re-sends `false`).
    func requestArchive(_ sessionId: String, archived: Bool) {
        sessionNotice = nil
        SessionIndex.shared.beginArchive(sessionId, archived: archived)
        pumpSessionMutationNow(sessionId)
    }

    /// Pin or unpin, optimistically: the row re-sorts to the pinned block at
    /// once and the PUT follows. The re-sort is not animated — see the list's
    /// `swipeDismissal` for why a glide was never reachable from the swipe.
    func requestPin(_ sessionId: String, pinned: Bool) {
        sessionNotice = nil
        SessionIndex.shared.beginPin(sessionId, pinned: pinned)
        pumpSessionMutation(sessionId)
    }

    /// Pin/unpin a **cron group** — every fire of one scheduled job, collapsed
    /// into a single list row. Keyed by the JOB: the group is a view over its
    /// fires, so the job is the only object that can hold the bit
    /// (`PUT /v1/cron/{id}/pin`, `chat_set_cron_pinned` over the active leg).
    ///
    /// Deliberately simpler than `pumpSessionMutation`: there is no
    /// archive/delete/pin interleaving to serialize on a job — pin is the ONLY
    /// mutation a cron job has — so one flip, one send, roll back on failure.
    func requestCronPin(jobId: String, pinned: Bool) {
        sessionNotice = nil
        SessionIndex.shared.beginCronPin(jobId: jobId, pinned: pinned)
        #if DEBUG
            // `-baybo-open-home` has no gateway to call; the demo asserts on the
            // optimistic flip staying put (mirrors the archive/delete demo mode).
            if demoHomeMode {
                SessionIndex.shared.finishCronPin(jobId: jobId)
                return
            }
        #endif
        Task {
            do {
                try await Baybo.client.chatSetCronPinned(jobId: jobId, pinned: pinned)
                SessionIndex.shared.finishCronPin(jobId: jobId)
            } catch {
                SessionIndex.shared.rollBackCronPin(jobId: jobId)
                sessionNotice = Lang.shared.t("list.pinFailed")
            }
        }
    }

    /// Delete (server-side soft-hide), after the confirm dialog: drop the row +
    /// mirror optimistically, evict any resident store so a dangling
    /// subscription doesn't keep buffering frames, and send the DELETE.
    func requestDelete(_ sessionId: String) {
        sessionNotice = nil
        if let store = chatStores[sessionId], isEvictable(sessionId, store) {
            Task { await evictStore(sessionId, store) }
        }
        // Also drops the conversation's unsent composer draft — including the
        // resident store's in-memory copy, over `onSessionsRemoved`, which the
        // eviction above would otherwise flush back to disk.
        SessionIndex.shared.beginHide(sessionId)
        pumpSessionMutationNow(sessionId)
    }

    /// Delete a **cron group**, after the confirm dialog: soft-hide every member
    /// the dialog counted, in one round-trip. That is the entire delete — a group
    /// is a view over its fires (`docs/cron-groups.md`), so clearing the
    /// execution records is the only object-less thing "delete the folder" can
    /// mean. The cron JOB is untouched and keeps firing; the group returns with
    /// its next fire, empty of the history just cleared.
    ///
    /// Deliberately outside `pumpSessionMutation`: that serializes ONE request
    /// per session, and this is one request for N. Nothing can re-pump the staged
    /// intents behind its back — every pump site is a swipe on a row, and these
    /// rows are gone the moment the batch is staged.
    func requestDeleteGroup(_ memberIds: [String]) {
        guard !memberIds.isEmpty else { return }
        sessionNotice = nil
        for sessionId in memberIds {
            guard let store = chatStores[sessionId], isEvictable(sessionId, store) else { continue }
            Task { await evictStore(sessionId, store) }
        }
        SessionIndex.shared.beginHideMany(memberIds)
        for sessionId in memberIds {
            cancelSessionMutationRetry(sessionId, resetAttempts: true)
        }
        #if DEBUG
            if demoHomeMode {
                SessionIndex.shared.finishHideMany(memberIds)
                return
            }
        #endif
        let generation = sessionMutationGeneration
        Task { @MainActor in
            do {
                try await Baybo.client.chatHideMany(sessionIds: memberIds)
                guard generation == sessionMutationGeneration else { return }
                SessionIndex.shared.finishHideMany(memberIds)
                for sessionId in memberIds {
                    cancelSessionMutationRetry(sessionId, resetAttempts: true)
                }
            } catch {
                guard generation == sessionMutationGeneration else { return }
                NSLog("baybo: batch session hide queued for retry: %@", bayboErrorText(error))
                for sessionId in memberIds {
                    scheduleSessionMutationRetry(sessionId)
                }
            }
        }
    }

    /// One in-flight request per session; `SessionIndex.pendingMutation` holds
    /// the latest desired state. On a stale ack (the user flipped again while
    /// the request flew — archive→undo inside the 3s toast window is the common
    /// case) the newer intent is sent instead of resolving; on failure the
    /// still-current pin rolls back with a notice. Archive and hide are durable
    /// outbox intents: a transport failure leaves the optimistic state standing
    /// and schedules an idempotent retry; a superseded request yields to the
    /// newer desired value immediately.
    private func pumpSessionMutation(_ sessionId: String) {
        guard !sessionMutationsInFlight.contains(sessionId),
            let desired = SessionIndex.shared.pendingMutation(for: sessionId)
        else { return }
        #if DEBUG
            if demoHomeMode {
                SessionIndex.shared.finishMutation(sessionId)
                return
            }
        #endif
        sessionMutationsInFlight.insert(sessionId)
        let generation = sessionMutationGeneration
        Task { @MainActor in
            do {
                switch desired {
                case .archived(let archived):
                    try await Baybo.client.chatSetArchived(
                        sessionId: sessionId, archived: archived)
                case .pinned(let pinned):
                    try await Baybo.client.chatSetPinned(
                        sessionId: sessionId, pinned: pinned)
                case .hidden:
                    try await Baybo.client.chatHideSession(sessionId: sessionId)
                }
                guard generation == sessionMutationGeneration else { return }
                sessionMutationsInFlight.remove(sessionId)
                if SessionIndex.shared.pendingMutation(for: sessionId) == desired {
                    SessionIndex.shared.finishMutation(sessionId)
                    cancelSessionMutationRetry(sessionId, resetAttempts: true)
                } else {
                    pumpSessionMutation(sessionId)
                }
            } catch {
                guard generation == sessionMutationGeneration else { return }
                sessionMutationsInFlight.remove(sessionId)
                NSLog("baybo: session mutation: %@", bayboErrorText(error))
                guard SessionIndex.shared.pendingMutation(for: sessionId) == desired else {
                    pumpSessionMutation(sessionId)
                    return
                }
                switch desired {
                case .archived:
                    scheduleSessionMutationRetry(sessionId)
                case .pinned:
                    SessionIndex.shared.rollBackPin(sessionId)
                    sessionNotice = Lang.shared.t("list.pinFailed")
                case .hidden:
                    scheduleSessionMutationRetry(sessionId)
                }
            }
        }
    }

    private func pumpSessionMutationNow(_ sessionId: String) {
        cancelSessionMutationRetry(sessionId, resetAttempts: true)
        pumpSessionMutation(sessionId)
    }

    /// Re-drive every mutation restored from disk. A foreground or successful
    /// preconnect wakes it immediately instead of waiting for the current
    /// backoff slot.
    private func resumePendingSessionMutations() {
        for sessionId in SessionIndex.shared.durableMutationSessionIds {
            cancelSessionMutationRetry(sessionId, resetAttempts: false)
            pumpSessionMutation(sessionId)
        }
    }

    private func scheduleSessionMutationRetry(_ sessionId: String) {
        guard sessionMutationRetryTasks[sessionId] == nil,
            SessionIndex.shared.durableMutationSessionIds.contains(sessionId)
        else { return }
        let attempt = sessionMutationRetryAttempts[sessionId, default: 0]
        let delay = Self.sessionMutationRetryDelays[
            min(attempt, Self.sessionMutationRetryDelays.count - 1)]
        sessionMutationRetryAttempts[sessionId] = attempt + 1
        let generation = sessionMutationGeneration
        sessionMutationRetryTasks[sessionId] = Task { @MainActor [weak self] in
            do {
                try await Task.sleep(for: delay)
            } catch {
                return
            }
            guard let self, generation == self.sessionMutationGeneration else { return }
            self.sessionMutationRetryTasks.removeValue(forKey: sessionId)
            self.pumpSessionMutation(sessionId)
        }
    }

    private func cancelSessionMutationRetry(_ sessionId: String, resetAttempts: Bool) {
        sessionMutationRetryTasks.removeValue(forKey: sessionId)?.cancel()
        if resetAttempts {
            sessionMutationRetryAttempts.removeValue(forKey: sessionId)
        }
    }

    /// One in-flight rename per session, with `SessionIndex.pendingTitle`
    /// holding the latest wanted name — `pumpSessionMutation`'s contract, for
    /// the title.
    ///
    /// It needs the same serialization for a different failure: two renames of
    /// one conversation racing can land out of order, and the loser there is not
    /// a bit that self-corrects on the next flip but a name the user retyped,
    /// left standing on the server while this device shows the newer one.
    private func pumpRename(_ sessionId: String) {
        guard !renamesInFlight.contains(sessionId),
            let desired = SessionIndex.shared.pendingTitle(for: sessionId)
        else { return }
        #if DEBUG
            // `-baybo-open-home` has no gateway to call; the demo asserts on the
            // optimistic title staying put (mirrors the archive/pin demo mode).
            if demoHomeMode {
                SessionIndex.shared.finishRename(sessionId)
                return
            }
        #endif
        renamesInFlight.insert(sessionId)
        Task { @MainActor in
            do {
                try await Baybo.client.chatSetTitle(sessionId: sessionId, title: desired)
                renamesInFlight.remove(sessionId)
                if SessionIndex.shared.pendingTitle(for: sessionId) == desired {
                    SessionIndex.shared.finishRename(sessionId)
                } else {
                    pumpRename(sessionId)
                }
            } catch {
                renamesInFlight.remove(sessionId)
                NSLog("baybo: rename session: %@", bayboErrorText(error))
                guard SessionIndex.shared.pendingTitle(for: sessionId) == desired else {
                    pumpRename(sessionId)
                    return
                }
                SessionIndex.shared.rollBackRename(sessionId)
                sessionNotice = Lang.shared.t("list.renameFailed")
            }
        }
    }

    /// Bound the resident `chatStores` working set: evict the least-recently-used
    /// stores beyond `maxResidentStores` that are safe to drop — offscreen (no
    /// attached bridge) and not the pushed session. Runs after each activation,
    /// where the set has just grown.
    private func evictIdleStores() async {
        guard chatStores.count > Self.maxResidentStores else { return }
        var overflow = chatStores.count - Self.maxResidentStores
        // Least→most recently used: evict from the front (Array iterates a value
        // snapshot, so removing inside the loop is safe).
        for sessionId in chatStoreLRU where overflow > 0 {
            guard let store = chatStores[sessionId], !store.needsLiveQueue,
                  isEvictable(sessionId, store) else { continue }
            await evictStore(sessionId, store)
            overflow -= 1
        }
    }

    /// Drop every idle store regardless of the working-set cap — the
    /// memory-warning response. Keeps only the pushed session.
    func evictAllIdleStores() async {
        for sessionId in chatStoreLRU {
            guard let store = chatStores[sessionId], isEvictable(sessionId, store) else { continue }
            await evictStore(sessionId, store)
        }
        issueHostPool.discardIfIdle()
    }

    /// Any conversation in the path is held, not just the top one: a docked
    /// conversation stays mounted under whatever the stack pushes over it.
    private func isEvictable(_ sessionId: String, _: ChatStore) -> Bool {
        !Self.sessionIds(chatPath).contains(sessionId)
    }

    private func evictStore(_ sessionId: String, _ store: ChatStore) async {
        chatStores.removeValue(forKey: sessionId)
        chatStoreLRU.removeAll { $0 == sessionId }
        await store.evict()
    }

    private func resetChatStores() async {
        sessionMutationGeneration += 1
        for task in sessionMutationRetryTasks.values { task.cancel() }
        sessionMutationRetryTasks.removeAll()
        sessionMutationRetryAttempts.removeAll()
        sessionMutationsInFlight.removeAll()
        let stores = Array(chatStores.values)
        chatStores.removeAll()
        chatStoreLRU.removeAll()
        // A track from the departing binding must not keep playing (or hold
        // the Now Playing entry) into the landing screen / next binding.
        AudioPlayerCenter.shared.stop()
        // The next binding's sessions are a different world; a seeded sheet
        // must not paint the previous one's children for a frame.
        SubagentCache.shared.clear()
        transcriptHost?.teardown()
        transcriptHost = nil
        prewarmedDraftId = nil
        // The deck belongs to the departing gateway too.
        _deckHost?.teardown()
        _deckHost = nil
        issueVisits.removeAll()
        issueHostPool.teardown()
        // Blob ids are binding-local; never show the departed gateway's faces.
        AgentAvatars.shared.reset()
        ModelCatalog.shared.unload()
        for store in stores {
            await store.disconnect()
        }
    }

    /// Activate the durable namespace owned by the newly-bound gateway. A
    /// same-server rebind reloads its cached rows; a different server starts
    /// from that server's own directory.
    private func enterHomeBinding() async {
        await resetChatStores()
        let supportDirectory = SessionIndex.supportDirectory()
        SessionIndex.shared.activate(supportDirectory: supportDirectory)
        resumePendingSessionMutations()
        deckStore = DeckStore(supportDirectory: supportDirectory)
        projectsStore = ProjectsStore(supportDirectory: supportDirectory)
        ModelCatalog.shared.activate(directory: supportDirectory)
        if let blobDirectory = ServerCache.blobDirectory(in: supportDirectory) {
            Baybo.client.setBlobCacheDir(directory: blobDirectory)
        }
        chatPath = []
        route = .home
        if !directBound {
            preconnectRelayBestEffort()
        }
        prewarmDeckHost()
        prewarmIssueHosts()
    }

    /// Log out: tear down the live leg and wipe credentials, while retaining
    /// this gateway's local namespace for a later rebind.
    func logout() async {
        guard !busy else { return }
        busy = true
        chatPath = []
        directBound = false
        landingView = .menu
        status = nil
        route = .landing
        defer { busy = false }
        await resetChatStores()
        do {
            try await Baybo.client.logout()
        } catch {
            // Teardown is best-effort by design; surface nothing fatal.
            NSLog("baybo: logout: %@", bayboErrorText(error))
        }
        SessionIndex.shared.unload()
    }
}

/// Bridges the core's pairing-abort callback (arbitrary thread) onto the store.
/// `@unchecked Sendable`: the only mutable state is the auto-nilling weak ref.
private final class PairAbortHandler: PairAbortListener, @unchecked Sendable {
    private weak var store: AppStore?

    init(store: AppStore) {
        self.store = store
    }

    func onAbort(reason: String) {
        Task { @MainActor [store] in
            store?.pairAborted(reason: reason)
        }
    }
}

/// The user-facing text of a thrown core error: the stable variants map to
/// localized strings; prose rides through verbatim. Main-actor because it
/// resolves through the live language override.
@MainActor
func bayboErrorText(_ error: Error) -> String {
    switch error {
    case BayboError.InvalidToken:
        return Lang.shared.t("direct.invalidToken")
    case let BayboError.Other(message):
        return message
    case BayboError.NotBound:
        return Lang.shared.t("landing.subtitle")
    case BayboError.NotConnected:
        return Lang.shared.t("chat.legLost")
    default:
        return error.localizedDescription
    }
}
