import XCTest

/// Long-press-to-copy's confirmation pill, sampled as PIXELS.
///
/// The pill is the transcript's one piece of chrome that deliberately paints
/// OUTSIDE its own row — it hangs in the gap above the bubble. That makes it the
/// one thing a row-level containment change can erase with nothing noticing:
/// `content-visibility: auto` on `.msg-group` carries paint containment even
/// while the row is on screen, and it cut the pill to zero visible pixels on
/// every text-only send. The node was in the DOM, its rect was right, and every
/// assertion an existence or hittability check can make still passed. Only the
/// raster was gone. So this reads ink out of the band the pill occupies, before
/// and after the press — the "before" reading is what stops a neighbour's ink
/// from passing the test on the pill's behalf.
final class CopyPillUITests: BayboUITestCase {
    private static let chatArguments = ["-baybo-open-chat", "-baybo-demo-index", "-baybo-hold-copy-pill"]
    /// The fixture's LAST user send (`DemoFrames.demoIndexTurns`). The thread
    /// opens pinned to its newest edge, so this bubble sits far from the header
    /// — where the pill takes its DEFAULT placement, above the bubble.
    private static let lastSend = "Draft the PR body for it"
    /// The pill's band, offset from the frame WebKit publishes for the send —
    /// which is the text box, ~12pt inside the bubble's border box, so the pill
    /// (~19pt tall, riding ~6pt above that border box) lands around -38...-24.
    /// The window is widened at both ends and still clears the previous row,
    /// which ends a full `--chat-row-gap` (24pt) above the bubble.
    private static let bandTopOffset: CGFloat = -40
    private static let bandBottomOffset: CGFloat = -20
    /// Sampled about the send's horizontal centre, which is where the pill is
    /// centred — narrow enough to stay well inside its ~72pt width.
    private static let bandWidth: CGFloat = 40
    /// The pill is solid ink under a white label, so a band holding it reads far
    /// darker than this and an empty band far lighter. The GAP between the two
    /// readings is the assertion; the thresholds only have to sit inside it.
    private static let emptyMaxInk: CGFloat = 0.05
    private static let pillMinInk: CGFloat = 0.3

    func testLongPressPaintsTheCopiedPill() throws {
        let app = launch(Self.chatArguments)

        let bubble = app.staticTexts[Self.lastSend]
        XCTAssertTrue(
            bubble.waitForExistence(timeout: Self.webviewTimeout),
            "the demo thread's last user send never rendered")

        // WebKit can publish the bubble's frame before the initial scroll settles.
        // Capture the band only once the screenshot and accessibility tree agree.
        let deadline = Date().addingTimeInterval(Self.webviewTimeout)
        var band: CGRect
        var before: CGFloat
        repeat {
            let frame = bubble.frame
            band = CGRect(
                x: frame.midX - Self.bandWidth / 2,
                y: frame.minY + Self.bandTopOffset,
                width: Self.bandWidth,
                height: Self.bandBottomOffset - Self.bandTopOffset)
            let pixels = try XCTUnwrap(screenPixels(), "no screenshot")
            before = pixels.inkCoverage(in: band)
            if app.frame.contains(band), before < Self.emptyMaxInk, bubble.frame == frame { break }
            if Date() >= deadline {
                attachScreenshot(app, name: "copy-pill-baseline")
                XCTFail("No stable blank band above the bubble (ink: \(before), band: \(band))")
                return
            }
            RunLoop.current.run(until: Date().addingTimeInterval(0.1))
        } while true

        bubble.press(forDuration: 0.7)

        let paintDeadline = Date().addingTimeInterval(10)
        var shot: XCUIScreenshot
        var after: CGFloat
        repeat {
            shot = XCUIScreen.main.screenshot()
            after = try XCTUnwrap(ScreenshotPixels(shot.image)).inkCoverage(in: band)
            if after > Self.pillMinInk { break }
            RunLoop.current.run(until: Date().addingTimeInterval(0.1))
        } while Date() < paintDeadline
        let attachment = XCTAttachment(screenshot: shot)
        attachment.name = "copy-pill"
        attachment.lifetime = .keepAlways
        add(attachment)
        XCTAssertGreaterThan(after, Self.pillMinInk, "No copy confirmation painted above the bubble")
    }
}
