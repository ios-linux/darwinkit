import Foundation
import XCTest

final class RunnerFailureTests: XCTestCase {
    func testInjectedAssertion() {
        XCTFail("QUALIFICATION_XCTEST_ASSERTION_NEGATIVE")
    }

    func testFixtureCrashes() {
        FileHandle.standardError.write(Data("QUALIFICATION_XCTEST_CRASH_STARTED\n".utf8))
        fatalError("Intentional qualification fixture crash")
    }

    func testFixtureExceedsAllowance() {
        FileHandle.standardError.write(Data("QUALIFICATION_XCTEST_TIMEOUT_STARTED\n".utf8))
        Thread.sleep(forTimeInterval: 180)
        XCTFail("The test was allowed to exceed the configured deadline")
    }
}
