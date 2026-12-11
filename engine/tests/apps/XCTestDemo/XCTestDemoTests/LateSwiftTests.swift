// x86Sim: Swift Testing tests hosted in XCTestDemo.app, which XCTest runs after its own classes. One fails on
// purpose 25 s after XCTest's run ended (issue #99: x86sim test once stopped the app 20 s after XCTest's end, left
// that test "running" and passed the target).
import Testing

@Suite struct LateSwiftTests {
    @Test func completesQuickly() {
        #expect(1 + 1 == 2)
    }

    @Test func failsAfterTwentyFiveSeconds() async throws {
        try await Task.sleep(for: .seconds(25))
        Issue.record("intentional late failure")
    }
}
