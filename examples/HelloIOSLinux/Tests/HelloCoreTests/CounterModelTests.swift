import XCTest
@testable import HelloCore

final class CounterModelTests: XCTestCase {
    func testIncrementAndReset() {
        var model = CounterModel()
        XCTAssertEqual(model.count, 0)
        XCTAssertEqual(model.statusLine, "Count: 0 (ready)")

        model.increment()
        model.increment()
        XCTAssertEqual(model.count, 2)
        XCTAssertEqual(model.statusLine, "Count: 2 (increment:2)")

        model.reset()
        XCTAssertEqual(model.count, 0)
        XCTAssertEqual(model.statusLine, "Count: 0 (reset)")
    }
}
