import SwiftUI
import Testing
import UIKit
import UniformTypeIdentifiers

@testable import Baybo

/// Serialized because the first responder and key window are process-global.
@Suite(.serialized) @MainActor
struct FocusedTextInputTests {
    private func focused(_ text: String, caret: Int) -> (UIWindow, UITextView) {
        let scene = UIApplication.shared.connectedScenes.first as? UIWindowScene
        let window = scene.map { UIWindow(windowScene: $0) } ?? UIWindow()
        window.frame = CGRect(x: 0, y: 0, width: 320, height: 120)
        let field = UITextView(frame: window.bounds)
        window.addSubview(field)
        window.makeKeyAndVisible()
        #expect(field.becomeFirstResponder(), "the test's own field never took focus")
        field.text = text
        field.selectedRange = NSRange(location: caret, length: 0)
        return (window, field)
    }

    private func close(_ window: UIWindow) {
        window.endEditing(true)
        window.isHidden = true
        (UIApplication.shared.connectedScenes.first as? UIWindowScene)?
            .windows.first { $0 !== window }?.makeKeyAndVisible()
    }

    @Test func keyboardPasteUsesDeliveredImagesAndLeavesTextToUIKit() async throws {
        let fixture = ComposerFixture()
        let scene = try #require(UIApplication.shared.connectedScenes.first as? UIWindowScene)
        let window = UIWindow(windowScene: scene)
        let composer = ComposerView(
            store: fixture.store, attach: AttachMenu(), availableHeight: 600, aboveKeyboard: false)
        window.rootViewController = UIHostingController(rootView: composer)
        window.makeKeyAndVisible()
        defer { close(window) }

        func editor(in view: UIView) -> UITextView? {
            if let field = view as? UITextView { return field }
            for child in view.subviews {
                if let field = editor(in: child) { return field }
            }
            return nil
        }
        #expect(await waitUntil { editor(in: window) != nil })
        let field = try #require(editor(in: window))
        #expect(field.becomeFirstResponder())
        #expect(await waitUntil { field.pasteDelegate is ComposerImagePaste })
        #expect(field.allowsEditingTextAttributes)

        let png = UIGraphicsImageRenderer(size: CGSize(width: 8, height: 8)).pngData { _ in }
        let images = (0..<2).map { _ in
            NSItemProvider(item: png as NSData, typeIdentifier: UTType.png.identifier)
        }
        let link = try #require(NSURL(string: "https://example.org/"))
        images[0].registerObject(link, visibility: .all)
        #expect(field.canPaste(images))
        field.paste(itemProviders: images)
        #expect(await waitUntil { fixture.client.blobUploadCalls.count == 2 })
        #expect(fixture.staging.staged.count == 2)
        #expect(field.text.isEmpty)
        let path = try #require(fixture.spoolPath())
        #expect(try Data(contentsOf: URL(fileURLWithPath: path)) == png)

        let text = [NSItemProvider(object: "你好" as NSString)]
        #expect(field.canPaste(text))
        field.paste(itemProviders: text)
        #expect(await waitUntil { fixture.staging.text == "你好" })

        let links = [NSItemProvider(object: link)]
        #expect(field.canPaste(links))
        field.paste(itemProviders: links)
        #expect(await waitUntil { fixture.staging.text.contains("https://example.org/") })
        #expect(fixture.staging.staged.count == 2)
    }

    @Test func theCaretIsReadAsAUtf16Offset() {
        let (window, _) = focused("🙂 @de", caret: 6)
        defer { close(window) }

        #expect(FocusedTextInput.caretOffset == 6)
    }

    @Test func aSelectionReadsAsItsRightEdge() {
        let (window, field) = focused("@dev-1 and more", caret: 0)
        defer { close(window) }
        field.selectedRange = NSRange(location: 1, length: 5)

        #expect(FocusedTextInput.caretOffset == 6)
    }

    @Test func replacingLeavesTheTailAndTheCaretBehindTheInsert() {
        let (window, field) = focused("@de tail", caret: 3)
        defer { close(window) }

        #expect(FocusedTextInput.replace(0..<4, with: "@dev-1 "))
        #expect(field.text == "@dev-1 tail")
        #expect(FocusedTextInput.caretOffset == 7)
    }

    @Test func aLiveCompositionIsCommittedBeforeTheWrite() {
        let (window, field) = focused("@", caret: 1)
        defer { close(window) }
        field.setMarkedText("d", selectedRange: NSRange(location: 1, length: 0))
        #expect(field.markedTextRange != nil, "the harness failed to open a composition")

        #expect(FocusedTextInput.replace(0..<2, with: "@dev-1 "))
        #expect(field.text == "@dev-1 ")
        #expect(field.markedTextRange == nil, "a composition left open re-commits after the write")
    }

    @Test func nothingFocusedIsSaidRatherThanGuessed() {
        #expect(FocusedTextInput.caretOffset == nil)
        #expect(FocusedTextInput.replace(0..<1, with: "x") == false)
    }
}
