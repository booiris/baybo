import Foundation
import Testing

@testable import Baybo

@Suite @MainActor
struct InterjectionQueueTests {
    private let temp: TempSupportDir
    private let client = FakeBayboClient()
    private let store: ChatStore
    private let outbox: OutboxStore
    private var queue: InterjectionQueue { store.interjections }

    init() {
        let temp = TempSupportDir()
        self.temp = temp
        let index = temp.makeIndex()
        index.touch(sessionId: "one")
        outbox = temp.makeOutbox(sessionId: "one")
        store = ChatStore(sessionId: "one", client: client, index: index,
                          outbox: outbox, supportDirectory: temp.url)
    }

    private func start() async throws {
        store.connect()
        try #require(await waitUntil { store.connState == .connected })
        frame(#"{"kind":"turn_state","active":true}"#)
    }

    private func frame(_ json: String) {
        store.pushDemoFrame(json)
    }

    private func finish() {
        frame(#"{"kind":"message","role":"assistant","content":"done"}"#)
    }

    private func enqueue(_ text: String) {
        store.send(text: text, attachments: [])
    }

    private func remove(_ id: String) {
        queue.pendingRemoval = id
        queue.confirmRemoval(id)
    }

    @Test func removalRequiresMatchingConfirmationAndKeepsOtherRowsLive() {
        for text in ["one", "same", "same"] { queue.append(text: text, attachments: []) }
        let ids = queue.items.map(\.id)
        queue.confirmRemoval(ids[0])
        queue.pendingRemoval = ids[1]
        let reopened = InterjectionQueue(outbox: temp.makeOutbox(sessionId: "one"))
        #expect(reopened.items.map(\.id) == ids)
        #expect(reopened.pendingRemoval == nil)
        #expect(queue.complete().map(\.id) == [ids[0]])
        queue.pendingRemoval = ids[2]
        queue.confirmRemoval(ids[1])
        #expect(queue.items.map(\.id) == [ids[1], ids[2]])
        queue.confirmRemoval(ids[2])
        #expect(queue.pendingRemoval == nil)
        #expect(InterjectionQueue(outbox: temp.makeOutbox(sessionId: "one")).items.map(\.id) == [ids[1]])
    }

    @Test func confirmingHeadHoldsAutomaticAndManualSendsUntilKeptOrRemoved() {
        queue.append(text: "one", attachments: [])
        let id = queue.items[0].id
        queue.pendingRemoval = id
        #expect(queue.complete().isEmpty)
        #expect(queue.paused)
        #expect(queue.fire(id, streaming: false, resume: true).isEmpty)
        #expect(queue.paused)
        queue.pendingRemoval = nil
        #expect(queue.fire(id, streaming: false, resume: true).map(\.id) == [id])
        #expect(!queue.paused)
    }

    @Test(arguments: [true, false])
    func removingLastRowAcrossReplyRestoresSend(confirmBeforeReply: Bool) async throws {
        try await start()
        frame(#"{"kind":"answer_delta","text":"partial"}"#)
        enqueue("remove me")
        let id = try #require(queue.items.first?.id)
        queue.pendingRemoval = id
        if confirmBeforeReply {
            queue.confirmRemoval(id)
            #expect(store.composerShowsStop(hasDraft: false))
        }
        finish()
        if !confirmBeforeReply { queue.confirmRemoval(id) }
        frame(#"{"kind":"turn_state","active":false}"#)
        frame(#"{"kind":"status","phase":"compacted"}"#)
        #expect(!store.composerShowsStop(hasDraft: false))
        #expect(!store.queuesComposerMessages)
        enqueue("next")
        #expect(await waitUntil { client.sentMessages.map(\.text) == ["next"] })
    }

    @Test func deletingFollowingRowDuringAutomaticSendKeepsOnlyTheLiveTurnStoppable() async throws {
        try await start()
        enqueue("automatic")
        enqueue("delete")
        let id = try #require(queue.items.last?.id)
        queue.pendingRemoval = id
        finish()
        queue.confirmRemoval(id)
        frame(#"{"kind":"turn_state","active":false}"#)
        #expect(store.composerShowsStop(hasDraft: false))
        #expect(await waitUntil { client.sentMessages.map(\.text) == ["automatic"] })
        frame(#"{"kind":"turn_state","active":true,"started_at":"2026-11-09T01:02:03Z"}"#)
        frame(#"{"kind":"turn_state","active":false}"#)
        finish()
        frame(#"{"kind":"subscribe_state","turn":{"active":true,"started_at":"2026-11-09T01:02:03Z"}}"#)
        #expect(!store.composerShowsStop(hasDraft: false))
        #expect(!store.queuesComposerMessages)
        enqueue("next")
        #expect(await waitUntil { client.sentMessages.map(\.text) == ["automatic", "next"] })
    }

    @Test func previewDragDisplacesOnlyCrossedRowsAndStopsAtTheVisibleEdge() {
        let ids = ["one", "two", "three"]
        var drag = QueuePreviewDrag(ids: ids, source: 0, translation: 0)
        let height = QueuePreviewDrag.rowHeight
        drag.translation = height * 0.4
        #expect(drag.target == 0)
        drag.translation = height * 0.6
        #expect(ids.indices.map { drag.position(of: $0) } == [1, 0, 2])
        drag.translation = height * 8
        #expect(drag.offset(for: 0) == 2 * height)
        #expect(ids.indices.map { drag.position(of: $0) } == [2, 0, 1])
        drag = QueuePreviewDrag(ids: ids, source: 2, translation: -height * 8)
        #expect(ids.indices.map { drag.position(of: $0) } == [1, 2, 0])
    }

    @Test func fullListMovesUseRenderedIDsAndPersistTheNextSend() {
        for text in ["a", "b", "c", "d"] { queue.append(text: text, attachments: []) }
        let original = queue.items
        queue.move(from: IndexSet(integer: 0), to: 4, in: original)
        #expect(queue.items.map(\.text) == ["b", "c", "d", "a"])
        let displayed = queue.items
        remove(displayed[0].id)
        queue.move(from: IndexSet(integer: 3), to: 1, in: displayed)
        #expect(queue.items.map(\.text) == ["a", "c", "d"])
        queue.move(from: IndexSet(integer: 0), to: 3, in: displayed)
        let restored = InterjectionQueue(outbox: temp.makeOutbox(sessionId: "one"))
        #expect(restored.complete().map(\.text) == ["a"])
        #expect(restored.items.map(\.text) == ["c", "d"])
    }

    @Test func queueIsPerSessionAndLongEditsSurviveReorderAndReload() async throws {
        try await start()
        #expect(store.composerShowsStop(hasDraft: false))
        #expect(!store.composerShowsStop(hasDraft: true))
        enqueue("first")
        enqueue("second")
        let second = try #require(queue.items.last)
        queue.edit(second.id, text: "  ")
        #expect(queue.items.last?.text == "second")
        let long = String(repeating: "一段很长的消息\n", count: 500)
        queue.edit(second.id, text: long)
        queue.move(second.id, to: 0)
        enqueue("cancel me")
        let cancelled = try #require(queue.items.last)
        remove(cancelled.id)
        let other = InterjectionQueue(outbox: temp.makeOutbox(sessionId: "two"))
        #expect(other.count == 0)
        let restored = InterjectionQueue(outbox: temp.makeOutbox(sessionId: "one"))
        #expect(restored.items.map(\.text) == [String(long.dropLast()), "first"])
        #expect(outbox.entries().allSatisfy { !$0.state.canReconcile })
        #expect(client.transmissions.isEmpty)
    }

    @Test func onlyOneReleasePerLiveReplyAndNoReplayOnIdle() async throws {
        try await start()
        enqueue("a")
        enqueue("b")
        let id = queue.items[0].id
        finish()
        finish()
        frame(#"{"kind":"turn_state","active":false}"#)
        #expect(queue.items.map(\.text) == ["b"])
        #expect(await waitUntil { client.sentMessages.map(\.msgId) == [id] })
        #expect(outbox.entries().first { $0.id == id }?.transmissions == 1)
        frame(#"{"kind":"turn_state","active":true}"#)
        finish()
        #expect(await waitUntil { client.sentMessages.map(\.text) == ["a", "b"] })
        #expect(queue.count == 0)
    }

    @Test func inactiveBeforeFinalReplyStillReleasesOneBatch() async throws {
        try await start()
        frame(#"{"kind":"answer_delta","text":"hello"}"#)
        for text in ["a", "b", "c"] { enqueue(text) }
        store.fireQueued(queue.items[1].id)
        store.fireQueued(queue.items[1].id)
        frame(#"{"kind":"turn_state","active":false}"#)
        frame(#"{"kind":"turn_state","active":false}"#)
        #expect(!store.agentRunning)
        #expect(client.sentBatches.isEmpty)
        finish()
        finish()
        try #require(await waitUntil { client.sentBatches.count == 1 })
        #expect(client.sentBatches[0].map(\.text) == ["b", "c"])
        #expect(queue.items.map(\.text) == ["a"])
        #expect(client.transmissions.isEmpty)
    }

    @Test func gapResubscribesAndAnIdleSnapshotOffersResumeWithoutSending() async throws {
        try await start()
        enqueue("first")
        frame(#"{"kind":"gap","session_id":"one"}"#)
        #expect(await waitUntil { client.connectedSessions.count == 2 })
        frame(#"{"kind":"subscribe_state","turn":{"active":false}}"#)
        #expect(!store.agentRunning)
        #expect(store.canResumeQueue)
        finish()
        #expect(queue.items.map(\.text) == ["first"])
        #expect(client.transmissions.isEmpty)
        store.fireQueued(queue.items[0].id, resume: true)
        #expect(await waitUntil { client.sentMessages.map(\.text) == ["first"] })
    }

    @Test func aFailedStopLeavesTheSameTurnStoppable() async throws {
        try await start()
        let active = #"{"kind":"subscribe_state","turn":{"active":true,"started_at":"2026-11-09T01:02:03Z"}}"#
        frame(active)
        enqueue("next")
        client.failPlainSend(with: BayboError.NotConnected)
        store.stopAgent()
        #expect(await waitUntil { store.connState == .connecting })
        store.connect()
        #expect(await waitUntil { store.connState == .connected })
        frame(active)
        #expect(store.composerShowsStop(hasDraft: false))
        #expect(queue.paused)
    }

    @Test func manualDeferredSendSurvivesPauseWithoutReleasingWaitingRows() async throws {
        try await start()
        for text in ["a", "b", "c"] { enqueue(text) }
        queue.pause()
        frame(#"{"kind":"turn_state","active":false}"#)
        store.fireQueued(queue.items[0].id)
        frame(#"{"kind":"answer_delta","text":"working"}"#)
        store.fireQueued(queue.items[0].id)
        finish()
        #expect(await waitUntil { client.sentMessages.map(\.text) == ["a", "b"] })
        #expect(queue.paused)
        #expect(queue.items.map(\.text) == ["c"])
    }

    @Test func editedStopNeverEntersTheOutboxAsASend() {
        queue.append(text: "original", attachments: [])
        let id = queue.items[0].id
        for command in ["/stop", " /STOP@Baybo ", "/stop now"] { queue.edit(id, text: command) }
        #expect(queue.items[0].text == "original")
        #expect(queue.complete().map(\.text) == ["original"])
    }

    @Test func hidingHoldsTheQueueAndDoesNotAdoptItAsAStrandedSend() async throws {
        try await start()
        enqueue("kept")
        #expect(store.needsLiveQueue)
        outbox.beginSend(platformMsgId: "unconfirmed", text: "in flight", attachments: [])
        #expect(OutboxStore.recoverableSessionIds(in: temp.url) == ["one"])
        store.sessionWasHidden()
        finish()
        #expect(!store.needsLiveQueue)
        #expect(client.transmissions.isEmpty)
        #expect(OutboxStore.recoverableSessionIds(in: temp.url).isEmpty)
        let restored = InterjectionQueue(outbox: temp.makeOutbox(sessionId: "one"))
        #expect(restored.paused)
        #expect(restored.items.map(\.text) == ["kept"])
    }

    @Test func onlyAutomaticSendsPreserveTheReadingPosition() async throws {
        try await start()
        let bridge = TranscriptBridge(store: store)
        defer { bridge.detachCurrent(store) }
        enqueue("in place")
        enqueue("manual")
        store.fireQueued(queue.items[1].id)
        finish()
        let sends = bridge.pending.filter { $0.contains("baybo.userSent(") }
        try #require(sends.count == 2)
        #expect(sends[0].contains("\"automatic\":false"))
        #expect(sends[1].contains("\"automatic\":true"))
    }

    @Test(arguments: [true, false])
    func replyAndAutomaticSendsShareOneWebKitEvaluation(deferred: Bool) async throws {
        try await start()
        let bridge = TranscriptBridge(store: store)
        defer { bridge.detachCurrent(store) }
        enqueue("first")
        if deferred {
            frame(#"{"kind":"answer_delta","text":"partial"}"#)
            enqueue("second")
            for item in queue.items { store.fireQueued(item.id) }
        }
        let before = bridge.pending.count
        finish()
        let scripts = bridge.pending.dropFirst(before)
        try #require(scripts.count == 1)
        let script = try #require(scripts.first)
        let reply = try #require(script.range(of: "baybo.pushFrame("))
        let send = try #require(script.range(of: "baybo.userSent("))
        #expect(reply.upperBound < send.lowerBound)
        #expect(!script.contains("chat_deferred"))
        #expect(script.components(separatedBy: "baybo.userSent(").count - 1 == (deferred ? 2 : 1))
    }

    @Test(arguments: [false, true])
    func leaveImmediatelyAfterSteeringDuringBash(overflow: Bool) async throws {
        try await start()
        let bridge = TranscriptBridge(store: store)
        frame(#"{"kind":"tool_started","call_id":"a","tool":"Bash","message_ordinal":1}"#)
        enqueue("again")
        enqueue("again")
        enqueue("next")
        let ids = queue.items.map(\.id)
        store.fireQueued(ids[0])
        store.fireQueued(ids[1])
        store.leaveChat()
        bridge.detachCurrent(store)
        try #require(await waitUntil { client.sentMessages.count == 2 })
        #expect(client.sentMessages.map(\.msgId) == Array(ids.prefix(2)))
        for id in ids.prefix(2) {
            frame(#"{"kind":"message","role":"user","platform_msg_id":"\#(id)","content":"again"}"#)
        }
        if overflow {
            for _ in 0...ChatStore.maxBufferedFrames {
                frame(#"{"kind":"reasoning","text":"working"}"#)
            }
        }
        frame(#"{"kind":"tool_completed","call_id":"a","status":"ok","result_ordinal":2}"#)
        frame(#"{"kind":"turn_state","active":false}"#)
        #expect(queue.items.map(\.id) == [ids[2]])
        let reply = #"{"kind":"message","role":"assistant","content":"done","ordinal":5}"#
        frame(reply)
        frame(reply)
        bridge.retarget(to: store)
        try #require(await waitUntil { client.sentMessages.count == 3 })
        #expect(client.sentMessages.map(\.msgId) == ids)
        #expect(queue.count == 0)
        #expect(bridge.pending.contains { $0.contains("baybo.requestSync(") } == overflow)
        let surface = FakeTranscriptSurface()
        store.replayUnconfirmedSends(to: surface)
        #expect(surface.seeded.map(\.msgId) == ids)
    }

    @Test func manualInterjectionKeepsTheTurnAndAttachments() async throws {
        try await start()
        enqueue("first")
        let ref = AttachmentRef(kind: .image, blobId: "blob", mimeType: "image/png", size: 10, filename: "a.png")
        store.send(text: "caption", attachments: [ref])
        let id = queue.items[1].id
        queue.edit(id, text: "")
        store.fireQueued(id)
        #expect(await waitUntil { client.sentMessages.first?.attachments == [ref] })
        #expect(client.sentMessages.first?.text == "")
        finish()
        #expect(await waitUntil { client.sentMessages.last?.text == "first" })
    }

    @Test func deferredMessagesGoTogetherBeforeParkedRows() async throws {
        try await start()
        frame(#"{"kind":"answer_delta","text":"hello"}"#)
        for text in ["a", "b", "c"] { enqueue(text) }
        for item in queue.items.suffix(2) { store.fireQueued(item.id) }
        #expect(queue.deferred.map(\.text) == ["b", "c"])
        #expect(client.transmissions.isEmpty)
        finish()
        #expect(await waitUntil { client.sentBatches.first?.map(\.text) == ["b", "c"] })
        #expect(queue.items.map(\.text) == ["a"])
        #expect(queue.deferred.isEmpty)
    }

    @Test func stopRestoresDeferredAndDoesNotDrainSalvagedReply() async throws {
        try await start()
        enqueue("one")
        enqueue("two")
        frame(#"{"kind":"answer_delta","text":"partial"}"#)
        store.fireQueued(queue.items[0].id)
        enqueue("/stop")
        finish()
        #expect(queue.paused)
        #expect(queue.items.map(\.text) == ["one", "two"])
        #expect(InterjectionQueue(outbox: temp.makeOutbox(sessionId: "one")).paused)
        #expect(await waitUntil { client.sentMessages.map(\.text) == ["/stop"] })
        store.fireQueued(queue.items[0].id, resume: true)
        #expect(!queue.paused)
        #expect(await waitUntil { client.sentMessages.last?.text == "one" })
    }

    @Test func editingHeadAndTerminalFailurePauseButProgressDoesNot() async throws {
        try await start()
        enqueue("old")
        let id = queue.items[0].id
        frame(#"{"kind":"notice","mid_turn":true,"level":"error","text":"aside"}"#)
        #expect(!queue.paused)
        queue.editing = id
        finish()
        #expect(queue.paused)
        #expect(client.transmissions.isEmpty)
        queue.edit(id, text: "new")
        queue.editing = nil
        store.fireQueued(id, resume: true)
        #expect(await waitUntil { client.sentMessages.first?.text == "new" })
        enqueue("pending")
        frame(#"{"kind":"notice","mid_turn":false,"level":"error","text":"failed"}"#)
        #expect(queue.paused)
        remove(queue.items[0].id)
        #expect(!queue.paused)
        #expect(!store.queuesComposerMessages)
    }

    @Test func reconnectAndRepeatedReplyCannotReleaseAnotherMessage() async throws {
        try await start()
        frame(#"{"kind":"turn_state","active":true,"started_at":"2026-11-09T01:02:03Z"}"#)
        enqueue("first")
        enqueue("second")
        let reply = #"{"kind":"message","role":"assistant","ordinal":41,"content":"done"}"#
        frame(reply)
        frame(#"{"kind":"turn_state","active":false}"#)
        #expect(store.composerShowsStop(hasDraft: false))
        #expect(store.queuesComposerMessages)
        frame(#"{"kind":"subscribe_state","turn":{"active":true,"started_at":"2026-11-09T01:02:03Z"}}"#)
        finish()
        #expect(queue.items.map(\.text) == ["second"])
        frame(#"{"kind":"turn_state","active":true}"#)
        frame(reply)
        #expect(queue.items.map(\.text) == ["second"])
        frame(#"{"kind":"message","role":"assistant","ordinal":42,"content":"done"}"#)
        #expect(queue.items.isEmpty)
        #expect(await waitUntil { client.sentMessages.count == 2 })
        #expect(client.sentMessages.map(\.text) == ["first", "second"])
    }

    @Test func consecutiveManualInterjectionsReachTheClientInTapOrder() async throws {
        try await start()
        let texts = (0..<12).map(String.init)
        for text in texts { enqueue(text) }
        for entry in queue.items.reversed() { store.fireQueued(entry.id) }
        #expect(await waitUntil { client.sentMessages.count == texts.count })
        #expect(client.sentMessages.map(\.text) == Array(texts.reversed()))
    }

    @Test func disconnectedQueueAndInterruptedStreamKeepTheirOrder() async throws {
        queue.append(text: "parked", attachments: [])
        let id = try #require(queue.items.first?.id)
        store.fireQueued(id)
        #expect(queue.items.first?.id == id)
        try await start()
        enqueue("deferred")
        frame(#"{"kind":"answer_delta","text":"partial"}"#)
        store.fireQueued(queue.items[1].id)
        #expect(InterjectionQueue(outbox: outbox).deferred.first?.text == "deferred")
        frame(#"{"kind":"subscribe_state","turn":{"active":false}}"#)
        #expect(queue.deferred.isEmpty)
        #expect(queue.items.map(\.text) == ["deferred", "parked"])
        finish()
        #expect(client.transmissions.isEmpty)
        #expect(store.canResumeQueue)
        enqueue("later")
        #expect(queue.items.map(\.text) == ["deferred", "parked", "later"])
    }

    @Test func burstParksImmediatelyAndStopBypassesIt() async throws {
        store.connect()
        try #require(await waitUntil { store.connState == .connected })
        enqueue("start")
        for index in 0..<50 { enqueue(String(index)) }
        #expect(queue.items.count == 50)
        #expect(await waitUntil { client.sentMessages.map(\.text) == ["start"] })
        #expect(InterjectionQueue(outbox: outbox).items.map(\.text) == (0..<50).map(String.init))
        enqueue("  /STOP@Baybo  ")
        #expect(queue.paused)
        #expect(await waitUntil { client.sentMessages.last?.text == "/stop" })
        #expect(queue.items.count == 50)
    }
}
