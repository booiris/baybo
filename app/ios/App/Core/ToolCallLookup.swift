import CryptoKit
import Foundation

struct ToolCallLookup: Sendable {
    let client: any BayboClientProtocol
    let source: ToolCallSource
    let sessionId: String
    let supportDirectory: URL

    func fetch(callId: String, messageOrdinal: Int64, resultOrdinal: Int64?) async throws -> String {
        let file = cacheFile(callId: callId, messageOrdinal: messageOrdinal, resultOrdinal: resultOrdinal)
        if let file, let data = try? Data(contentsOf: file, options: .mappedIfSafe),
            valid(data, callId: callId, needsOutput: resultOrdinal != nil),
            let json = String(data: data, encoding: .utf8)
        {
            return json
        }

        let json = try await client.toolCallDetail(
            source: source, callId: callId, messageOrdinal: messageOrdinal, resultOrdinal: resultOrdinal)
        guard let file else { return json }
        let data = Data(json.utf8)
        guard valid(data, callId: callId, needsOutput: resultOrdinal != nil) else { return json }
        do {
            try ServerCache.prepareCacheDirectory(file.deletingLastPathComponent())
            try data.write(to: file, options: [.atomic, .completeFileProtection])
        } catch {
            // A storage failure must never turn a successful lookup into a failed one.
            NSLog("baybo: unable to save tool detail (%ld)", (error as NSError).code)
        }
        return json
    }

    private func cacheFile(callId: String, messageOrdinal: Int64, resultOrdinal: Int64?) -> URL? {
        guard let directory = ServerCache.toolDetailDirectory(in: supportDirectory) else { return nil }
        let scope: [String]
        switch source {
        case .chat(let id):
            scope = ["chat", id]
        case .projectRun(let projectId, let number, let attempt):
            scope = ["run", projectId, String(number), String(attempt), sessionId]
        }
        // The same call can be opened before it has a result, then again after completion.
        let key = scope + [callId, String(messageOrdinal), resultOrdinal.map(String.init) ?? "pending"]
        guard let bytes = try? JSONEncoder().encode(key) else { return nil }
        let digest = SHA256.hash(data: bytes).map { String(format: "%02x", $0) }.joined()
        return directory.appendingPathComponent(digest + ".json")
    }

    private func valid(_ data: Data, callId: String, needsOutput: Bool) -> Bool {
        guard let detail = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
            detail["call_id"] as? String == callId, detail["tool"] is String,
            detail["input"] != nil
        else { return false }
        return !needsOutput || (detail["result"] as? [String: Any])?["output"] is String
    }
}
