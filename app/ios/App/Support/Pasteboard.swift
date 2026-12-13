import UIKit
import UniformTypeIdentifiers

/// One image taken off the clipboard, as staging takes it: the ENCODED bytes,
/// plus whatever flavour the clipboard called them.
///
/// Never a `UIImage`. The mime the gateway stores and the provider is handed is
/// sniffed from these bytes (`StagedAttachment.photoMime`), so decoding here
/// would re-encode every paste into a format bigger than the HEIC or JPEG the
/// user copied. Only two re-encodes happen: a TIFF-only item becomes PNG here
/// (`SystemPasteboard.image(at:)`), and a HEIC becomes JPEG in staging
/// (`StagedAttachment.uploadablePhoto`) — each naming the bytes it produced.
struct PastedImage {
    let data: Data
    /// What the clipboard flavour claims. A HINT only: `photoMime` sniffs the
    /// bytes first and reaches for this just for bytes the sniff can't name.
    let mime: String?
}

/// The system clipboard, as the composer reads it.
///
/// A seam rather than a bare `UIPasteboard.general` call, for two reasons that
/// are the same reason — the board is process-global. Tests cannot write it
/// (swift-testing runs suites in parallel, which is why `TempSupportDir`
/// exists), and the split below is what keeps the PRESENCE probe away from the
/// byte pull:
/// * `imageItemIndices()` reads `types(forItemSet:)`, which Apple documents as
///   NOT notifying the user. It is therefore safe to call just to decide whether
///   the Paste row is worth offering.
/// * `image(at:)` pulls bytes. For content copied in another app that raises the
///   system "Allow Paste?" alert, and the read blocks the thread it is on until
///   the user answers — so it must never run on the main actor.
protocol PasteboardReading: Sendable {
    /// Which clipboard items declare an image flavour. Presence only, no bytes.
    func imageItemIndices() -> [Int]
    /// The image in ONE item, or `nil` if nothing in it decodes as one.
    func image(at index: Int) -> PastedImage?
}

@MainActor
final class ComposerImagePaste: NSObject, UITextPasteDelegate {
    weak var staging: ComposerStaging?

    func configure(_ input: UITextPasteConfigurationSupporting) {
        // iOS 27 checks rich content support before sending a keyboard image
        // suggestion to the paste delegate, even with an explicit image type.
        (input as? UITextView)?.allowsEditingTextAttributes = true
        let config = UIPasteConfiguration(forAccepting: NSString.self)
        config.addAcceptableTypeIdentifiers([UTType.url.identifier, UTType.image.identifier])
        input.pasteDelegate = self
        input.pasteConfiguration = config
    }

    func textPasteConfigurationSupporting(
        _ supporting: UITextPasteConfigurationSupporting, transform item: UITextPasteItem
    ) {
        let provider = item.itemProvider
        guard let staging, provider.hasItemConformingToTypeIdentifier(UTType.image.identifier) else {
            item.setDefaultResult()
            return
        }
        staging.stageImage(provider)
        item.setNoResult()
    }
}

/// Fallback for Paste commands that the focused field declines.
@MainActor
final class ComposerPasteTarget {
    static let shared = ComposerPasteTarget()

    /// Weak: the strip belongs to the session registry, and a chat that is torn
    /// down while still registered must not be kept alive by this.
    private weak var staging: ComposerStaging?

    func attach(_ staging: ComposerStaging) {
        self.staging = staging
    }

    /// Only the registrant can clear the slot. SwiftUI does not promise that a
    /// leaving screen's `onDisappear` runs before the arriving screen's
    /// `onAppear`, and unconditionally clearing on the way out would then blank
    /// a target the next chat had already claimed.
    func detach(_ staging: ComposerStaging) {
        guard self.staging === staging else { return }
        self.staging = nil
    }

    /// Whether the chain should claim `paste:` at all. False with no composer on
    /// screen and false for a clipboard holding no image — which is what keeps
    /// this from swallowing an ordinary text paste that the field declined for
    /// some other reason.
    var canPaste: Bool { staging?.pasteReady == true }

    func paste() {
        // The system's own Paste command IS the user intent iOS looks for, so
        // the read that follows is authorised and silent.
        staging?.stagePasteboard(authorized: true)
    }
}

/// Which clipboard the app runs against. `SystemPasteboard` everywhere but a
/// headless UI run: the real board cannot be seeded from a UI test, and the
/// Paste row does not even appear unless one holds an image, so the whole
/// affordance would be undrivable without the swap.
enum Pasteboards {
    static func launch() -> any PasteboardReading {
        #if DEBUG
            if ProcessInfo.processInfo.arguments.contains(demoPasteArg) {
                return DemoPasteboard()
            }
        #endif
        return SystemPasteboard()
    }

    #if DEBUG
        static let demoPasteArg = "-baybo-demo-paste"
    #endif
}

#if DEBUG
    /// `-baybo-demo-paste`: a clipboard holding exactly one image. Stateless on
    /// purpose — a second tap on the Paste row reads it again and stages a second
    /// tile, which is what proves the row is not one-shot.
    struct DemoPasteboard: PasteboardReading {
        func imageItemIndices() -> [Int] { [0] }

        func image(at index: Int) -> PastedImage? {
            guard index == 0 else { return nil }
            let format = UIGraphicsImageRendererFormat.default()
            format.scale = 1
            let data = UIGraphicsImageRenderer(size: CGSize(width: 64, height: 64), format: format)
                .pngData { ctx in
                    UIColor(white: 0.55, alpha: 1).setFill()
                    ctx.fill(CGRect(x: 0, y: 0, width: 64, height: 64))
                }
            return PastedImage(data: data, mime: "image/png")
        }
    }
#endif

struct SystemPasteboard: PasteboardReading {
    /// Flavours whose bytes `StagedAttachment.sniffMime` already names, best
    /// first. Handing the ORIGINAL bytes over is the rule: staging decides what
    /// leaves the phone (a HEIC goes as JPEG), and nothing here ever inflates a
    /// 12 MP HEIC into a far larger PNG.
    private static let encoded: [(type: UTType, mime: String)] = [
        (.png, "image/png"),
        (.jpeg, "image/jpeg"),
        (.heic, "image/heic"),
        (.heif, "image/heic"),
        (.gif, "image/gif"),
        (.webP, "image/webp"),
    ]

    func imageItemIndices() -> [Int] {
        guard let perItem = UIPasteboard.general.types(forItemSet: nil) else { return [] }
        return perItem.enumerated().compactMap { index, types in
            types.contains(where: Self.isImage) ? index : nil
        }
    }

    func image(at index: Int) -> PastedImage? {
        let board = UIPasteboard.general
        let items: IndexSet = [index]
        // Read the item's declared flavours first — that read is free — and then
        // ask only for ones it actually has. Every `data(forPasteboardType:)` is
        // a pasteboard ACCESS, so probing types blindly is extra work on the
        // path that can be sitting behind a modal alert.
        guard let declared = board.types(forItemSet: items)?.first else { return nil }
        for type in Self.imageTypes(declared) {
            guard let data = board.data(forPasteboardType: type, inItemSet: items)?.first else {
                continue
            }
            if let image = Self.image(data, type: type) { return image }
        }
        return nil
    }

    static func image(from provider: NSItemProvider) async -> PastedImage? {
        for type in imageTypes(provider.registeredTypeIdentifiers) {
            let data: Data? = await withCheckedContinuation { continuation in
                provider.loadDataRepresentation(forTypeIdentifier: type) { data, _ in
                    continuation.resume(returning: data)
                }
            }
            if let data, let image = image(data, type: type) { return image }
        }
        return nil
    }

    private static func imageTypes(_ declared: [String]) -> [String] {
        let preferred = encoded.map { $0.type.identifier }.filter(declared.contains)
        return preferred + declared.filter { isImage($0) && !preferred.contains($0) }
    }

    private static func image(_ data: Data, type: String) -> PastedImage? {
        if let entry = encoded.first(where: { $0.type.identifier == type }) {
            return PastedImage(data: data, mime: entry.mime)
        }
        // TIFF from macOS needs a portable encoding for the gateway.
        guard let png = UIImage(data: data)?.pngData() else { return nil }
        return PastedImage(data: png, mime: "image/png")
    }

    private static func isImage(_ identifier: String) -> Bool {
        UTType(identifier)?.conforms(to: .image) == true
    }
}
