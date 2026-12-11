// x86Sim (issue #113): the reporter's steps. Tap the field, type, drag the scroll view down (interactive dismissal),
// then wait up to 5 s for the keyboard to be gone. A `kbd:` line reports what XCUITest sees (keyboards, keys, frame).
import XCTest

final class KeyboardDismissUITests: XCTestCase {
    override func setUp() { continueAfterFailure = false }

    func testDragDismissesKeyboard() {
        let app = XCUIApplication()
        app.launch()
        let field = app.textFields["composer"]
        XCTAssertTrue(field.waitForExistence(timeout: 30))
        field.tap()
        field.typeText("hello")
        let kb = app.keyboards.firstMatch
        print("kbd: after typing: keyboards \(app.keyboards.count), keys \(app.keyboards.keys.count), frame \(kb.exists ? NSCoder.string(for: kb.frame) : "-")")
        let feed = app.scrollViews["feed"]
        feed.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.4))
            .press(forDuration: 0.05, thenDragTo: app.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.97)))
        let gone = XCTNSPredicateExpectation(predicate: NSPredicate(format: "exists == false"), object: kb)
        let r = XCTWaiter().wait(for: [gone], timeout: 5)
        print("kbd: after the drag: keyboards \(app.keyboards.count)")
        XCTAssertEqual(r, .completed, "the keyboard is away")
    }
}
