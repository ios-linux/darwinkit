// x86Sim XCTest parity suite: a logic test bundle (no host app: the xctest tool runs it). Prints what a test plan's
// configuration hands the process (language, region, environment, arguments), and one test fails on purpose.
import XCTest

final class LogicProbe: XCTestCase {
    func testPasses() { XCTAssertEqual([3, 1, 2].sorted(), [1, 2, 3]) }
    func testFails() { XCTAssertEqual("a", "b", "logic failure") }
    func testConfiguration() {
        let env = ProcessInfo.processInfo.environment
        print("logic locale \(Locale.current.identifier) language \(Locale.preferredLanguages.first ?? "-")")
        print("logic PROBE_CONFIG=\(env["PROBE_CONFIG"] ?? "unset") PROBE_PLAN=\(env["PROBE_PLAN"] ?? "unset")")
        print("logic arguments \(ProcessInfo.processInfo.arguments.dropFirst().filter { $0.hasPrefix("-Probe") || $0.hasPrefix("-Apple") })")
    }
    func testSlowish() throws { Thread.sleep(forTimeInterval: 0.2) }
}

final class LogicSecond: XCTestCase {
    func testOne() {}
    func testTwo() {}
    func testThree() {}
}
