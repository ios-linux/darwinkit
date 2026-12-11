import Foundation
import QualificationLogic
import Testing
import XCTest

final class XCTestCounter: XCTestCase {
    func testCounterAdvancesWithXCTest() {
        var counter = Counter(startingAt: 41)
        counter.increment()
        XCTAssertEqual(counter.value, 42)
        #if os(iOS) && targetEnvironment(simulator)
        XCTAssertEqual(ProcessInfo.processInfo.operatingSystemVersion.majorVersion, 27)
        #else
        XCTFail("Expected the test to execute on the iOS simulator")
        #endif
    }
}

struct SwiftTestingCounter {
    @Test func counterAdvancesWithSwiftTesting() {
        var counter = Counter(startingAt: 41)
        counter.increment()
        #expect(counter.value == 42)
        #if os(iOS) && targetEnvironment(simulator)
        #expect(ProcessInfo.processInfo.operatingSystemVersion.majorVersion == 27)
        #else
        Issue.record("Expected the test to execute on the iOS simulator")
        #endif
    }

    @Test(.disabled("QUALIFICATION_DISABLED_SENTINEL"))
    func disabledCase() {
        Issue.record("The disabled Swift Testing case executed")
    }

    @Test func injectedFailure() {
        var counter = Counter(startingAt: 41)
        counter.increment()
        #expect(counter.value == 43, "QUALIFICATION_SWIFT_TESTING_NEGATIVE")
    }
}
