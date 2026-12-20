import Foundation
import Testing

@testable import Baybo

@Suite @MainActor
struct ToolCallDetailTests {
    private let client = FakeBayboClient()
    private let temp = TempSupportDir()
    private let body: [String: Any] = [
        "sessionId": "s", "callId": "c", "messageOrdinal": NSNumber(value: 0),
        "resultOrdinal": NSNumber(value: 4),
    ]

    @Test func aRunUsesTheNativeAttemptAndRejectsAnotherSession() async throws {
        let store = ProjectRunReadStore(
            projectId: "p", number: 3, attempt: 2, sessionId: "s", status: .done, client: client, supportDirectory: temp.url)
        let bridge = TranscriptBridge(store: store, hasComposer: false)
        client.stubToolCallJson = #"{"call_id":"c","tool":"Read","input":{},"result":{"output":"ok"}}"#
        var stale = body
        stale["sessionId"] = "other"
        let rejected = await bridge.toolCallDetail(stale)
        #expect(rejected == nil)
        #expect(client.toolCallRequests.isEmpty)
        let json = await bridge.toolCallDetail(body)
        #expect(json == client.stubToolCallJson)
        let (source, call, message, result) = try #require(client.toolCallRequests.first)
        guard case .projectRun("p", 3, 2) = source else {
            Issue.record("Expected the card and attempt that own the transcript")
            return
        }
        #expect(call == "c")
        #expect(message == 0)
        #expect(result == 4)
    }

    @Test func aChatCanRequestInputOnly() async throws {
        let store = ChatStore(
            sessionId: "s", client: client, index: temp.makeIndex(),
            outbox: temp.makeOutbox(sessionId: "s"), supportDirectory: temp.url)
        let bridge = TranscriptBridge(store: store)
        var request = body
        request["resultOrdinal"] = NSNull()
        client.stubToolCallJson = #"{"call_id":"c","tool":"Read","input":{}}"#
        let json = await bridge.toolCallDetail(request)
        #expect(json == client.stubToolCallJson)
        let (source, _, _, result) = try #require(client.toolCallRequests.first)
        guard case .chat("s") = source else {
            Issue.record("Expected a chat lookup")
            return
        }
        #expect(result == nil)
    }

    private let complete = #"{"call_id":"c","tool":"Read","input":null,"result":{"output":"ok"}}"#

    private func chat(_ client: FakeBayboClient, in directory: URL, id: String = "s") -> ToolCallLookup {
        ToolCallLookup(client: client, source: .chat(sessionId: id), sessionId: id, supportDirectory: directory)
    }

    @Test func aFreshChatCanReadLargeOutputOffline() async throws {
        let output = String(repeating: "line of output ", count: 150_000)
        let json = #"{"call_id":"c","tool":"Read","input":{},"result":{"output":"\#(output)"}}"#
        client.stubToolCallJson = json
        _ = try await chat(client, in: temp.url).fetch(callId: "c", messageOrdinal: 0, resultOrdinal: 4)
        let offline = FakeBayboClient()
        offline.failProjects = true
        let store = ChatStore(
            sessionId: "s", client: offline, index: temp.makeIndex(),
            outbox: temp.makeOutbox(sessionId: "s"), supportDirectory: temp.url)
        let restored = await TranscriptBridge(store: store).toolCallDetail(body)
        let intact = restored == json
        #expect(intact)
        #expect(offline.toolCallRequests.isEmpty)
    }

    @Test func completionAndDifferentLookupsMissTheInputOnlyEntry() async throws {
        let lookup = chat(client, in: temp.url)
        client.stubToolCallJson = #"{"call_id":"c","tool":"Read","input":{}}"#
        _ = try await lookup.fetch(callId: "c", messageOrdinal: 0, resultOrdinal: nil)
        _ = try await lookup.fetch(callId: "c", messageOrdinal: 0, resultOrdinal: nil)
        #expect(client.toolCallRequests.count == 1)
        client.stubToolCallJson = complete
        let result = try await lookup.fetch(callId: "c", messageOrdinal: 0, resultOrdinal: 4)
        #expect(result == complete)
        #expect(client.toolCallRequests.count == 2)
        _ = try await lookup.fetch(callId: "c", messageOrdinal: 1, resultOrdinal: 4)
        _ = try await lookup.fetch(callId: "c", messageOrdinal: 0, resultOrdinal: 5)
        _ = try await chat(client, in: temp.url, id: "other").fetch(callId: "c", messageOrdinal: 0, resultOrdinal: 4)
        _ = try await chat(client, in: temp.url.appending(path: "other")).fetch(
            callId: "c", messageOrdinal: 0, resultOrdinal: 4)
        #expect(client.toolCallRequests.count == 6)
    }

    @Test func projectDetailsStayWithTheirRun() async throws {
        client.stubToolCallJson = complete
        _ = try await chat(client, in: temp.url).fetch(callId: "c", messageOrdinal: 0, resultOrdinal: 4)
        for attempt: Int64 in [1, 1, 2] {
            let store = ProjectRunReadStore(
                projectId: "p", number: 3, attempt: attempt, sessionId: "s", status: .done,
                client: client, supportDirectory: temp.url)
            let detail = await TranscriptBridge(store: store, hasComposer: false).toolCallDetail(body)
            #expect(detail == complete)
        }
        #expect(client.toolCallRequests.count == 3)
    }

    @Test func invalidResponsesAndCorruptFilesDoNotBlockRetry() async throws {
        let lookup = chat(client, in: temp.url)
        for response in [nil, "bad", #"{"call_id":"c","tool":"Read","input":{}}"#,
            #"{"call_id":"other","tool":"Read","input":{},"result":{"output":"wrong"}}"#]
        {
            client.stubToolCallJson = response
            _ = try? await lookup.fetch(callId: "c", messageOrdinal: 0, resultOrdinal: 4)
        }
        client.stubToolCallJson = complete
        _ = try await lookup.fetch(callId: "c", messageOrdinal: 0, resultOrdinal: 4)
        #expect(client.toolCallRequests.count == 5)
        let folder = try #require(ServerCache.toolDetailDirectory(in: temp.url))
        let files = try FileManager.default.contentsOfDirectory(at: folder, includingPropertiesForKeys: nil)
        let file = try #require(files.first)
        try Data("truncated".utf8).write(to: file)
        let restored = try await lookup.fetch(callId: "c", messageOrdinal: 0, resultOrdinal: 4)
        #expect(restored == complete)
        #expect(client.toolCallRequests.count == 6)
        #expect(try Data(contentsOf: file) == Data(complete.utf8))
    }

    @Test func noSharedCacheWhenUnboundOrStorageFails() async throws {
        let unbound = ServerCache.supportDirectory(for: nil, in: temp.url)
        let blocked = temp.url.appending(path: "file")
        try Data().write(to: blocked)
        client.stubToolCallJson = complete
        for dir in [unbound, blocked] {
            let lookup = chat(client, in: dir)
            for _ in 0..<2 {
                let detail = try await lookup.fetch(callId: "c", messageOrdinal: 0, resultOrdinal: 4)
                #expect(detail == complete)
            }
        }
        #expect(client.toolCallRequests.count == 4)
    }
}
