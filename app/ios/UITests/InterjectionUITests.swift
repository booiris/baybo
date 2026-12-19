import XCTest

final class InterjectionUITests: BayboUITestCase {
    func testDragPreviewAndChoosePositionFromNumber() {
        let app = launch(["-baybo-open-chat", "-baybo-demo-queue"])
        let first = app.buttons["Visit Arashiyama"]
        let third = app.buttons["Avoid the busiest hours"]
        XCTAssertTrue(first.waitForExistence(timeout: 10))
        XCTAssertLessThan(first.frame.midY, third.frame.midY)
        first.press(forDuration: 0.12, thenDragTo: third)
        XCTAssertTrue(app.buttons["queue.all"].waitForExistence(timeout: 3))
        XCTAssertGreaterThan(first.frame.midY, third.frame.midY)
        XCTAssertFalse(app.textViews["queue.editor"].exists)
        let numbers = app.buttons.matching(identifier: "queue.reorder")
        numbers.element(boundBy: 2).tap()
        let top = app.buttons["queue.first"]
        XCTAssertTrue(top.waitForExistence(timeout: 3))
        top.tap()
        XCTAssertTrue(top.waitForNonExistence(timeout: 3))
        XCTAssertLessThan(first.frame.midY, app.buttons["Include a tea shop"].frame.midY)
    }

    func testRemovingLastMessageKeepsComposerDraftAndFocus() {
        let app = launch(
            ["-baybo-open-chat", "-baybo-demo-queue"],
            environment: ["BAYBO_DEMO_QUEUE_SINGLE": "Visit Arashiyama"])
        let cancel = app.buttons["queue.cancel"]
        XCTAssertTrue(cancel.waitForExistence(timeout: 10))
        let field = app.descendants(matching: .any)["composer.field"].firstMatch
        field.tap()
        field.typeText("draft")
        cancel.tap()
        let confirm = app.buttons["queue.confirmRemoval"]
        XCTAssertTrue(confirm.waitForExistence(timeout: 3))
        XCTAssertTrue(app.buttons["Visit Arashiyama"].exists)
        confirm.tap()
        XCTAssertTrue(confirm.waitForNonExistence(timeout: 5))
        XCTAssertFalse(app.buttons["Visit Arashiyama"].exists)
        field.typeText(" stays")
        XCTAssertEqual(field.value as? String, "draft stays")
    }

    func testThreeRowPreviewEditCancelAndFindLongMessage() {
        let app = launch(["-baybo-open-chat", "-baybo-demo-queue"])
        let edit = app.buttons.matching(identifier: "queue.edit").firstMatch
        XCTAssertTrue(edit.waitForExistence(timeout: 10))
        XCTAssertTrue(app.buttons.matching(identifier: "queue.interject").firstMatch.exists)
        let edits = app.buttons.matching(identifier: "queue.edit").allElementsBoundByIndex
        XCTAssertEqual(edits.count, 3)
        for button in edits {
            XCTAssertEqual(button.frame.height, 44, accuracy: 1)
        }
        for (upper, lower) in zip(edits, edits.dropFirst()) {
            XCTAssertEqual(lower.frame.midY - upper.frame.midY, 44, accuracy: 1)
        }
        attachScreenshot(app, name: "interjection-queue")
        edit.tap()
        let field = app.textViews["queue.editor"]
        XCTAssertTrue(field.waitForExistence(timeout: 5))
        field.tap()
        field.typeText(" on Saturday")
        app.buttons["queue.save"].tap()
        XCTAssertTrue(field.waitForNonExistence(timeout: 5))
        let changed = app.buttons.matching(NSPredicate(format: "label CONTAINS 'Saturday'")).firstMatch
        XCTAssertTrue(changed.waitForExistence(timeout: 5))
        app.buttons.matching(identifier: "queue.cancel").firstMatch.tap()
        let confirm = app.buttons["queue.confirmRemoval"]
        XCTAssertTrue(confirm.waitForExistence(timeout: 3))
        XCTAssertTrue(changed.exists)
        XCTAssertEqual(confirm.frame.midY, changed.frame.midY, accuracy: 2)
        attachScreenshot(app, name: "interjection-confirm-removal")
        app.buttons["queue.keep"].tap()
        XCTAssertTrue(confirm.waitForNonExistence(timeout: 3))
        XCTAssertTrue(changed.exists)
        app.buttons.matching(identifier: "queue.cancel").firstMatch.tap()
        confirm.tap()
        XCTAssertTrue(changed.waitForNonExistence(timeout: 5))
        XCTAssertFalse(app.buttons["queue.undo"].exists)
        XCTAssertFalse(app.staticTexts["Removed from queue"].exists)
        app.buttons["queue.all"].tap()
        let search = app.searchFields.firstMatch
        XCTAssertTrue(search.waitForExistence(timeout: 5))
        XCTAssertFalse(app.buttons["queue.sort"].exists)
        let listCancel = app.buttons.matching(identifier: "list.queue.cancel").firstMatch
        XCTAssertTrue(listCancel.waitForExistence(timeout: 5))
        let rowY = listCancel.frame.midY
        listCancel.tap()
        let listConfirm = app.buttons["list.queue.confirmRemoval"]
        XCTAssertTrue(listConfirm.waitForExistence(timeout: 5))
        XCTAssertEqual(listConfirm.frame.midY, rowY, accuracy: 2)
        app.buttons["list.queue.keep"].tap()
        XCTAssertTrue(listConfirm.waitForNonExistence(timeout: 5))
        search.tap()
        search.typeText("Long")
        let long = app.buttons.matching(NSPredicate(format: "label BEGINSWITH 'Long message'")).firstMatch
        XCTAssertTrue(long.waitForExistence(timeout: 5))
        long.tap()
        let longEditor = app.textViews["queue.editor"]
        XCTAssertTrue(longEditor.waitForExistence(timeout: 5))
        XCTAssertGreaterThan((longEditor.value as? String)?.count ?? 0, 900)
    }
}
