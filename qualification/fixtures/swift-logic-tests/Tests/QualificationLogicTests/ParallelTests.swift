import Foundation
import QualificationLogic
import XCTest

private func exerciseCounter() {
    // Allow both worker processes to initialize before measuring their test overlap.
    Thread.sleep(forTimeInterval: 15)
    var counter = Counter(startingAt: 41)
    counter.increment()
    XCTAssertEqual(counter.value, 42)
    #if os(iOS) && targetEnvironment(simulator)
    XCTAssertEqual(ProcessInfo.processInfo.operatingSystemVersion.majorVersion, 27)
    #else
    XCTFail("Expected iOS simulator execution")
    #endif
}

final class ParallelCounterA: XCTestCase {
    func testFirstWorker() { exerciseCounter() }
}

final class ParallelCounterB: XCTestCase {
    func testSecondWorker() { exerciseCounter() }
}
