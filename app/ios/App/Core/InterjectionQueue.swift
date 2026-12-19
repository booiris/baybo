import Combine
import Foundation

enum ChatCommand {
    static let stop = "/stop"

    static func isStop(_ text: String) -> Bool {
        let token = text.trimmingCharacters(in: .whitespacesAndNewlines)
            .prefix { !$0.isWhitespace && $0 != "@" }
        return token.lowercased() == stop
    }
}

@MainActor
final class InterjectionQueue: ObservableObject {
    @Published private(set) var items: [OutboxEntry]
    @Published private(set) var deferred: [OutboxEntry]
    @Published private(set) var paused: Bool
    @Published var editing: String?
    @Published var pendingRemoval: String?
    private let outbox: OutboxStore

    init(outbox: OutboxStore) {
        self.outbox = outbox
        let saved = outbox.entries().filter { $0.state == .parked }.sorted {
            let a = $0.queuePosition ?? Int.max
            let b = $1.queuePosition ?? Int.max
            if a != b { return a < b }
            return $0.createdAt < $1.createdAt
        }
        items = saved.filter { $0.deferred != true }
        deferred = saved.filter { $0.deferred == true }
        paused = saved.first?.paused == true
    }

    var count: Int { items.count + deferred.count }

    private func persist(sending: [OutboxEntry] = []) {
        if items.isEmpty && paused { paused = false }
        outbox.updateQueue(items, deferred: deferred, paused: paused, sending: sending)
    }

    func append(text: String, attachments: [OutboxAttachment]) {
        guard !ChatCommand.isStop(text) else { return }
        items.append(OutboxEntry(
            platformMsgId: UUID().uuidString, text: text, attachments: attachments,
            state: .parked, transmissions: 0, createdAt: Date().timeIntervalSince1970, lastSentAt: 0))
        persist()
    }

    func edit(_ id: String, text: String) {
        guard let index = items.firstIndex(where: { $0.id == id }) else { return }
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !ChatCommand.isStop(trimmed), !trimmed.isEmpty || !items[index].attachments.isEmpty else { return }
        items[index].text = trimmed
        persist()
    }

    func move(_ id: String, to position: Int) {
        guard let index = items.firstIndex(where: { $0.id == id }),
            index != position, items.indices.contains(position) else { return }
        var reordered = items
        let item = reordered.remove(at: index)
        reordered.insert(item, at: position)
        items = reordered
        persist()
    }

    // List reports the insertion gap before the source has been removed.
    func move(from offsets: IndexSet, to gap: Int, in displayed: [OutboxEntry]) {
        guard offsets.count == 1, let source = offsets.first,
              displayed.indices.contains(source), (0...displayed.count).contains(gap) else { return }
        let target = gap > source ? gap - 1 : gap
        guard let position = items.firstIndex(where: { $0.id == displayed[target].id }) else { return }
        move(displayed[source].id, to: position)
    }

    func confirmRemoval(_ id: String) {
        guard pendingRemoval == id, let index = items.firstIndex(where: { $0.id == id }) else { return }
        pendingRemoval = nil
        items.remove(at: index)
        persist()
    }

    private func isHeld(_ id: String) -> Bool {
        editing == id || pendingRemoval == id
    }

    func restoreDeferred() {
        guard !deferred.isEmpty else { return }
        items.insert(contentsOf: deferred, at: 0)
        deferred.removeAll()
        persist()
    }

    func sessionWasHidden() {
        outbox.suspendRecovery()
        pause()
    }

    func pause() {
        guard count > 0 else { return }
        paused = true
        if deferred.isEmpty { persist() } else { restoreDeferred() }
    }

    func fire(_ id: String, streaming: Bool, resume: Bool = false) -> [OutboxEntry] {
        guard let index = items.firstIndex(where: { $0.id == id }), !isHeld(id) else { return [] }
        guard !ChatCommand.isStop(items[index].text) else {
            pause()
            return []
        }
        if resume { paused = false }
        let entry = items.remove(at: index)
        if streaming {
            deferred.append(entry)
            persist()
            return []
        }
        persist(sending: [entry])
        return [entry]
    }

    func complete() -> [OutboxEntry] {
        if !deferred.isEmpty {
            guard !deferred.contains(where: { ChatCommand.isStop($0.text) }) else {
                pause()
                return []
            }
            let batch = deferred
            deferred.removeAll()
            persist(sending: batch)
            return batch
        }
        guard !paused, let first = items.first else { return [] }
        guard !isHeld(first.id) else {
            pause()
            return []
        }
        return fire(first.id, streaming: false)
    }
}
