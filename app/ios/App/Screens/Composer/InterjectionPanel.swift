import SwiftUI

struct InterjectionPanel: View {
    @ObservedObject var store: ChatStore
    @ObservedObject var queue: InterjectionQueue
    @ObservedObject private var lang = Lang.shared
    let compact: Bool
    @State private var collapsed = false
    @State private var showAll = false
    @State private var search = ""
    @State private var editor: OutboxEntry?
    @State private var pausedBeforeEdit = false
    @State private var reorder: OutboxEntry?
    @State private var drag: QueuePreviewDrag?

    private var fullListPresented: Binding<Bool> {
        Binding(get: { showAll }, set: { presented in
            if !presented {
                editor = nil
                reorder = nil
                finishEdit()
            }
            dismissRemoval()
            showAll = presented
        })
    }

    private var editorInPanel: Binding<OutboxEntry?> {
        Binding(get: { showAll ? nil : editor }, set: { editor = $0 })
    }
    private var reorderInPanel: Binding<OutboxEntry?> {
        Binding(get: { showAll ? nil : reorder }, set: { reorder = $0 })
    }
    private static let rowGutter: CGFloat = 6
    private var previewLimit: Int { compact ? 1 : 3 }
    private var title: String {
        let key = queue.paused ? "queue.paused" : "queue.waiting"
        return String(format: lang.t(key), queue.items.count)
    }

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 4) {
                Button {
                    dismissRemoval()
                    withAnimation(.easeOut(duration: 0.18)) { collapsed.toggle() }
                } label: {
                    HStack(spacing: 0) {
                        Image(systemName: queue.paused ? "pause.circle" : "square.stack")
                            .frame(width: QueueRow.handleWidth)
                        Text(verbatim: title).lineLimit(1).minimumScaleFactor(0.75)
                        Image(systemName: collapsed ? "chevron.up" : "chevron.down")
                            .font(.system(size: 10, weight: .semibold))
                            .padding(.leading, 6)
                    }
                    .frame(maxWidth: .infinity, minHeight: 44, alignment: .leading)
                    .contentShape(Rectangle())
                }
                if queue.items.count > previewLimit {
                    Button(lang.t("queue.all")) {
                        search = ""
                        fullListPresented.wrappedValue = true
                    }
                    .frame(minHeight: 44)
                    .font(.system(size: 13, weight: .medium))
                    .accessibilityIdentifier("queue.all")
                }
                if store.canResumeQueue, let first = queue.items.first {
                    Button {
                        store.fireQueued(first.id, resume: true)
                    } label: {
                        Image(systemName: "play.fill")
                            .font(.system(size: 13))
                            .frame(width: 32, height: 32)
                            .background(Theme.ink, in: Circle())
                            .foregroundStyle(Theme.paper)
                            .frame(width: 44, height: 44)
                            .contentShape(Rectangle())
                    }
                    .disabled(store.connState != .connected || queue.pendingRemoval == first.id)
                    .accessibilityLabel(lang.t("queue.resume"))
                }
            }
            .font(.system(size: 14, weight: .medium))
            .foregroundStyle(queue.paused ? Theme.ink : Theme.inkSoft)
            .padding(.leading, Self.rowGutter)
            .padding(.trailing, 16)
            if !collapsed {
                preview
            }
        }
        .buttonStyle(.plain)
        .foregroundStyle(Theme.ink)
        .sheet(isPresented: fullListPresented) { fullList }
        .sheet(item: editorInPanel, onDismiss: finishEdit) { entry in editSheet(entry) }
        .sheet(item: reorderInPanel) { entry in positions(entry) }
        .onChange(of: compact) { dismissRemoval() }
        .onDisappear {
            dismissRemoval()
            finishEdit()
        }
    }

    private var preview: some View {
        let entries = Array(queue.items.prefix(previewLimit).enumerated())
        let ids = entries.map(\.element.id)
        return List {
            ForEach(entries, id: \.element.id) { index, item in
                row(item, index: index, full: false)
                    .frame(height: QueuePreviewDrag.rowHeight)
                    .gesture(QueuePan(enabled: entries.count > 1) { state, translation in
                        updateDrag(state, translation: translation, index: index, ids: ids)
                    })
                    .listRowInsets(rowInsets)
                    .listRowBackground(Color.clear)
                    .listRowSeparator(.hidden)
            }
        }
        .listStyle(.plain)
        .environment(\.defaultMinListRowHeight, 0)
        .listRowSpacing(0)
        .scrollContentBackground(.hidden)
        .scrollDisabled(true)
        .frame(height: CGFloat(entries.count) * QueuePreviewDrag.rowHeight)
        .overlay {
            // List clips each cell independently. Keep the gesture on the original
            // cell and move the preview above it until the finger lifts.
            if let drag, ids == drag.ids {
                VStack(spacing: 0) {
                    ForEach(entries, id: \.element.id) { index, item in
                        let lifted = index == drag.source
                        row(item, index: drag.position(of: index), full: false)
                            .frame(height: QueuePreviewDrag.rowHeight)
                            .background(Theme.paper, in: .rect(cornerRadius: Theme.radius))
                            .shadow(color: Theme.ink.opacity(lifted ? 0.12 : 0), radius: 8, y: 3)
                            .offset(y: drag.offset(for: index))
                            .animation(lifted ? nil : .easeOut(duration: 0.14), value: drag.target)
                            .zIndex(lifted ? 1 : 0)
                    }
                }
                .padding(.horizontal, Self.rowGutter)
                .background(Theme.paper)
                .allowsHitTesting(false)
                .accessibilityHidden(true)
            }
        }
        .onChange(of: ids) { drag = nil }
        .onDisappear { drag = nil }
    }

    private func updateDrag(
        _ state: UIGestureRecognizer.State, translation: CGFloat, index: Int, ids: [String]
    ) {
        switch state {
        case .began:
            dismissRemoval()
            drag = QueuePreviewDrag(ids: ids, source: index, translation: translation)
        case .changed:
            let previous = drag?.target
            drag?.translation = translation
            if drag?.target != previous { Haptics.tap() }
        case .ended:
            defer { drag = nil }
            guard var current = drag, current.ids == queue.items.prefix(previewLimit).map(\.id) else { return }
            current.translation = translation
            queue.move(current.ids[current.source], to: current.target)
        default:
            drag = nil
        }
    }

    private var results: [(offset: Int, element: OutboxEntry)] {
        queue.items.enumerated().filter { _, item in
            search.isEmpty || item.text.localizedCaseInsensitiveContains(search) ||
                item.attachments.contains { ($0.filename ?? "").localizedCaseInsensitiveContains(search) }
        }
    }

    private var fullList: some View {
        let displayed = results
        return NavigationStack {
            List {
                ForEach(displayed, id: \.element.id) { index, item in
                    row(item, index: index, full: true)
                        .listRowInsets(rowInsets)
                        .listRowSeparator(.hidden)
                        .moveDisabled(!search.isEmpty)
                }
                .onMove { offsets, gap in
                    guard search.isEmpty else { return }
                    dismissRemoval()
                    queue.move(from: offsets, to: gap, in: displayed.map(\.element))
                }
            }
            .listStyle(.plain)
            .buttonStyle(.plain)
            .searchable(text: $search, prompt: lang.t("queue.search"))
            .onChange(of: search) { dismissRemoval() }
            .overlay {
                if displayed.isEmpty && !search.isEmpty { ContentUnavailableView.search(text: search) }
            }
            .navigationTitle(title)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(lang.t("queue.close"), systemImage: "xmark") { fullListPresented.wrappedValue = false }
                }
            }
            .sheet(item: $editor, onDismiss: finishEdit) { entry in editSheet(entry) }
            .sheet(item: $reorder) { entry in positions(entry) }
        }
        .tint(Theme.ink)
    }

    private func positions(_ entry: OutboxEntry) -> some View {
        NavigationStack {
            List {
                Button(lang.t("queue.first")) { move(entry, to: 0) }
                    .accessibilityIdentifier("queue.first")
                Button(lang.t("queue.last")) { move(entry, to: queue.items.count - 1) }
                    .accessibilityIdentifier("queue.last")
                ForEach(Array(queue.items.enumerated()), id: \.element.id) { index, item in
                    Button {
                        move(entry, to: index)
                    } label: {
                        HStack {
                            Text(verbatim: String(index + 1)).font(Theme.mono(13))
                            Text(verbatim: item.text.isEmpty ? item.fileNames : item.text).lineLimit(1)
                            Spacer()
                            if entry.id == item.id { Image(systemName: "checkmark") }
                        }
                    }
                }
            }
            .navigationTitle(lang.t("queue.reorder"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(lang.t("queue.close"), systemImage: "xmark") { reorder = nil }
                }
            }
        }
        .tint(Theme.ink)
        .presentationDetents([.medium, .large])
    }

    private func move(_ entry: OutboxEntry, to index: Int) {
        withAnimation(.easeOut(duration: 0.18)) { queue.move(entry.id, to: index) }
        reorder = nil
    }

    private func beginEdit(_ item: OutboxEntry) {
        dismissRemoval()
        pausedBeforeEdit = queue.paused
        queue.editing = item.id
        editor = item
    }

    private func finishEdit() {
        queue.editing = nil
    }

    private func editSheet(_ entry: OutboxEntry) -> some View {
        QueueEditor(entry: entry, queue: queue, pausedBeforeEdit: pausedBeforeEdit) { text in
            queue.edit(entry.id, text: text)
        }
    }

    private var rowInsets: EdgeInsets {
        EdgeInsets(top: 0, leading: Self.rowGutter, bottom: 0, trailing: Self.rowGutter)
    }

    private func row(_ item: OutboxEntry, index: Int, full: Bool) -> some View {
        QueueRow(store: store, queue: queue, item: item, index: index, full: full,
                 edit: { beginEdit(item) }, reorder: {
                     dismissRemoval()
                     reorder = item
                 }, dismissRemoval: dismissRemoval)
    }

    private func dismissRemoval() {
        if queue.pendingRemoval != nil { queue.pendingRemoval = nil }
    }
}

private struct QueueRow: View {
    static let handleWidth: CGFloat = 36
    @ObservedObject var store: ChatStore
    @ObservedObject var queue: InterjectionQueue
    @ObservedObject private var lang = Lang.shared
    let item: OutboxEntry
    let index: Int
    let full: Bool
    let edit: () -> Void
    let reorder: () -> Void
    let dismissRemoval: () -> Void

    var body: some View {
        HStack(spacing: 0) {
            if queue.items.count > 1 {
                Button(action: reorder) {
                    Text(verbatim: String(index + 1))
                        .font(.system(size: 14, weight: .medium).monospacedDigit())
                        .lineLimit(1)
                        .minimumScaleFactor(0.7)
                        .foregroundStyle(Theme.inkSoft)
                        .frame(width: Self.handleWidth, height: QueuePreviewDrag.rowHeight)
                        .contentShape(Rectangle())
                }
                .accessibilityLabel(lang.t("queue.reorder"))
                .accessibilityValue(Text(verbatim: String(index + 1)))
                .accessibilityIdentifier("queue.reorder")
            } else {
                Color.clear.frame(width: Self.handleWidth, height: 1).accessibilityHidden(true)
            }
            Button(action: edit) {
                VStack(alignment: .leading, spacing: 3) {
                    if !item.text.isEmpty {
                        Text(verbatim: item.text)
                            .font(.system(size: 16))
                            .lineLimit(full ? 3 : item.attachments.isEmpty ? 2 : 1)
                    }
                    if !item.attachments.isEmpty {
                        Label(item.fileNames, systemImage: "paperclip")
                            .font(.system(size: 13))
                            .foregroundStyle(Theme.inkSoft)
                            .lineLimit(1)
                    }
                }
                .frame(maxWidth: .infinity, minHeight: QueuePreviewDrag.rowHeight, alignment: .leading)
                .multilineTextAlignment(.leading)
                .contentShape(Rectangle())
            }
            rowActions
        }
        .buttonStyle(.plain)
        .swipeActions(allowsFullSwipe: false) {
            if queue.pendingRemoval != item.id {
                Button { queue.pendingRemoval = item.id } label: {
                    Label(lang.t("queue.cancel"), systemImage: "xmark")
                }
                .tint(Theme.err)
            }
        }
    }

    private func identifier(_ key: String) -> String {
        full ? "list.\(key)" : key
    }

    private var rowActions: some View {
        let confirming = queue.pendingRemoval == item.id
        let compactActions = store.hasPendingQuestion
        return HStack(spacing: 0) {
            if confirming {
                Button {
                    queue.confirmRemoval(item.id)
                } label: {
                    Group {
                        if compactActions {
                            Image(systemName: "checkmark")
                        } else {
                            Text(verbatim: lang.t("queue.confirmRemoval"))
                                .lineLimit(1)
                                .minimumScaleFactor(0.8)
                        }
                    }
                    .font(.system(size: 14, weight: .semibold))
                    .foregroundStyle(Theme.err)
                    .frame(width: compactActions ? 32 : 80, height: 32)
                    .background(Theme.err.opacity(0.09), in: Capsule())
                    .frame(width: compactActions ? 44 : 88, height: QueuePreviewDrag.rowHeight)
                    .contentShape(Rectangle())
                }
                .accessibilityLabel(lang.t("queue.confirmRemoval"))
                .accessibilityIdentifier(identifier("queue.confirmRemoval"))
                action("arrow.uturn.backward", "queue.keep", perform: dismissRemoval)
            } else {
                action("pencil", "queue.edit", perform: edit)
                action("xmark", "queue.cancel") { queue.pendingRemoval = item.id }
                if !compactActions {
                    action("paperplane", store.agentRunning ? "queue.interject" : "chat.send", color: .blue) {
                        dismissRemoval()
                        store.fireQueued(item.id)
                    }
                    .disabled(store.connState != .connected)
                }
            }
        }
        .animation(.easeOut(duration: 0.15), value: confirming)
    }

    private func action(
        _ symbol: String, _ key: String, color: Color = Theme.inkSoft, perform: @escaping () -> Void
    ) -> some View {
        Button(action: perform) {
            Image(systemName: symbol)
                .font(.system(size: 15, weight: .medium))
                .foregroundStyle(color)
                .frame(width: 44, height: QueuePreviewDrag.rowHeight)
                .contentShape(Rectangle())
        }
        .accessibilityLabel(lang.t(key))
        .accessibilityIdentifier(identifier(key))
    }
}

struct QueuePreviewDrag {
    static let rowHeight: CGFloat = 44
    let ids: [String]
    let source: Int
    var translation: CGFloat

    var target: Int {
        min(ids.count - 1, max(0, source + Int((translation / Self.rowHeight).rounded())))
    }

    func position(of index: Int) -> Int {
        if index == source { return target }
        if source < index && index <= target { return index - 1 }
        if target <= index && index < source { return index + 1 }
        return index
    }

    func offset(for index: Int) -> CGFloat {
        if index == source {
            return min(CGFloat(ids.count - 1 - source) * Self.rowHeight,
                       max(-CGFloat(source) * Self.rowHeight, translation))
        }
        return CGFloat(position(of: index) - index) * Self.rowHeight
    }
}

private struct QueuePan: UIGestureRecognizerRepresentable {
    let enabled: Bool
    let update: (UIGestureRecognizer.State, CGFloat) -> Void

    final class Coordinator: NSObject, UIGestureRecognizerDelegate {
        func gestureRecognizerShouldBegin(_ gesture: UIGestureRecognizer) -> Bool {
            guard let pan = gesture as? UIPanGestureRecognizer else { return false }
            let velocity = pan.velocity(in: nil)
            return abs(velocity.y) > abs(velocity.x)
        }
    }

    func makeCoordinator(converter: CoordinateSpaceConverter) -> Coordinator { Coordinator() }

    func makeUIGestureRecognizer(context: Context) -> UIPanGestureRecognizer {
        let pan = UIPanGestureRecognizer()
        pan.maximumNumberOfTouches = 1
        pan.delegate = context.coordinator
        pan.isEnabled = enabled
        return pan
    }

    func updateUIGestureRecognizer(_ pan: UIPanGestureRecognizer, context: Context) {
        pan.isEnabled = enabled
    }

    func handleUIGestureRecognizerAction(_ pan: UIPanGestureRecognizer, context: Context) {
        update(pan.state, pan.translation(in: nil).y)
    }
}

private extension OutboxEntry {
    var fileNames: String {
        attachments.map { $0.filename ?? $0.mimeType }.joined(separator: ", ")
    }
}

private struct QueueEditor: View {
    let entry: OutboxEntry
    @ObservedObject var queue: InterjectionQueue
    let pausedBeforeEdit: Bool
    let save: (String) -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var text: String
    @FocusState private var focused: Bool

    init(entry: OutboxEntry, queue: InterjectionQueue, pausedBeforeEdit: Bool, save: @escaping (String) -> Void) {
        self.queue = queue
        self.pausedBeforeEdit = pausedBeforeEdit
        self.entry = entry
        self.save = save
        _text = State(initialValue: entry.text)
    }

    var body: some View {
        NavigationStack {
            VStack(alignment: .leading) {
                if queue.paused && !pausedBeforeEdit {
                    Label(Lang.shared.t("queue.editPaused"), systemImage: "pause.circle")
                        .font(.footnote)
                }
                if ChatCommand.isStop(text) {
                    Text(verbatim: Lang.shared.t("queue.stopCommand"))
                        .font(.footnote)
                        .foregroundStyle(Theme.err)
                }
                TextEditor(text: $text)
                    .focused($focused)
                    .accessibilityIdentifier("queue.editor")
                    .padding(10)
                    .scrollContentBackground(.hidden)
                    .background(Theme.surface, in: .rect(cornerRadius: Theme.radius))
                if !entry.attachments.isEmpty {
                    Label(entry.fileNames, systemImage: "paperclip").lineLimit(2)
                }
                Text(verbatim: String(text.count))
                    .font(Theme.mono(12))
                    .foregroundStyle(Theme.inkSoft)
                    .frame(maxWidth: .infinity, alignment: .trailing)
            }
            .padding()
            .navigationTitle(Lang.shared.t("queue.edit"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(Lang.shared.t("queue.close"), systemImage: "xmark") { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button(Lang.shared.t("queue.save"), systemImage: "checkmark") {
                        save(text)
                        dismiss()
                    }
                    .disabled(ChatCommand.isStop(text) ||
                        (text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && entry.attachments.isEmpty))
                    .accessibilityIdentifier("queue.save")
                }
            }
        }
        .tint(Theme.ink)
        .presentationDetents([.medium, .large])
        .onAppear { focused = true }
    }
}
