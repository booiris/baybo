import XCTest

final class ConnectionDetailsUITests: BayboUITestCase {
    private func openDiagnostics(withHistory: Bool = false) -> XCUIApplication {
        var arguments = [
            "-baybo-open-home", "-baybo-home-tab", "settings", "-baybo-demo-connection",
        ]
        if withHistory { arguments.append("-baybo-demo-log-history") }
        let app = launch(arguments)
        let connection = app.buttons["settings.connection"]
        XCTAssertTrue(connection.waitForExistence(timeout: 5))
        XCTAssertFalse(app.staticTexts["Last check"].exists)
        connection.tap()
        let toggle = app.switches["connection.diagnostics"]
        XCTAssertTrue(toggle.waitForExistence(timeout: 5))
        XCTAssertFalse(app.staticTexts["Last check"].exists)
        XCTAssertEqual(toggle.value as? String, "0")
        toggle.tap()
        XCTAssertTrue(app.scrollViews["connection.logConsole"].waitForExistence(timeout: 5))
        return app
    }

    func testDetailsOwnProbeAndScopedLiveConsole() {
        let app = openDiagnostics()
        let connection = app.buttons["settings.connection"]
        let toggle = app.switches["connection.diagnostics"]
        let started = app.staticTexts.matching(
            NSPredicate(format: "label CONTAINS %@", "Connection diagnostics started")
        ).firstMatch

        XCTAssertTrue(started.waitForExistence(timeout: 5))
        // A slow simulator can still be showing the app when press(.home) returns.
        let backgrounded = { app.state == .runningBackground || app.state == .runningBackgroundSuspended }
        for _ in 0..<2 {
            XCUIDevice.shared.press(.home)
            if app.wait(for: .runningBackground, timeout: 5) || backgrounded() { break }
        }
        XCTAssertTrue(backgrounded(), "Home did not background Baybo")
        app.activate()
        XCTAssertTrue(app.wait(for: .runningForeground, timeout: 10))
        let background = app.staticTexts.matching(
            NSPredicate(format: "label CONTAINS %@", "App background:")
        ).firstMatch
        XCTAssertTrue(background.waitForExistence(timeout: 10), "Missing carrier suspend event")
        let foreground = app.staticTexts.matching(
            NSPredicate(format: "label CONTAINS %@", "App foreground:")
        ).firstMatch
        XCTAssertTrue(foreground.waitForExistence(timeout: 10), "Missing carrier resume event")
        toggle.tap()
        toggle.tap()
        XCTAssertTrue(foreground.exists)
        app.buttons["Copy"].tap()
        XCTAssertTrue(app.buttons["Copied"].exists)
        app.buttons["Clear"].tap()
        XCTAssertFalse(started.exists)
        app.buttons["connection.back"].tap()
        XCTAssertTrue(connection.waitForExistence(timeout: 5))
        connection.tap()
        XCTAssertTrue(toggle.waitForExistence(timeout: 5))
        XCTAssertEqual(toggle.value as? String, "0")
        XCTAssertFalse(started.exists)
    }

    func testScrollableConsoleFollowsLatest() {
        let app = openDiagnostics(withHistory: true)
        let console = app.scrollViews["connection.logConsole"]
        let initialFrame = console.frame
        console.swipeUp()
        console.swipeDown()
        let follow = app.buttons["connection.followLatest"]
        XCTAssertTrue(follow.waitForExistence(timeout: 5))
        XCTAssertTrue(follow.isHittable)
        XCTAssertEqual(console.frame.height, initialFrame.height, accuracy: 1)
        XCTAssertLessThan(follow.frame.maxY, app.frame.maxY)
        let screenshot = XCTAttachment(screenshot: app.screenshot())
        screenshot.name = "Connection details and live console"
        screenshot.lifetime = .keepAlways
        add(screenshot)
        for _ in 0..<8 {
            if !follow.exists { break }
            console.swipeUp()
        }
        XCTAssertTrue(follow.waitForNonExistence(timeout: 5))
        console.swipeDown()
        XCTAssertTrue(follow.waitForExistence(timeout: 5))
        follow.tap()
        XCTAssertTrue(follow.waitForNonExistence(timeout: 5))
    }
}
