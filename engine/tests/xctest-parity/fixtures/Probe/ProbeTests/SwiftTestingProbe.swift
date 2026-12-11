// x86Sim XCTest parity suite: Swift Testing's API, hosted in Probe.app next to the XCTest probes. Failures are on
// purpose. Parallel by default (as Apple runs it); the console lines of parallel tests interleave on Apple too, which
// the suite measures (two Apple runs) rather than assumes.
import Testing
import Foundation
@testable import Probe

extension Tag {
    @Tag static var fast: Self
    @Tag static var slow: Self
    @Tag static var network: Self
}

enum Flavor: String, CaseIterable, CustomTestStringConvertible {
    case vanilla, chocolate, mint
    var testDescription: String { "flavor \(rawValue)" }
}

struct Point: Equatable { var x: Int; var y: Int }

@Suite("Basics", .tags(.fast))
struct BasicsSuite {
    @Test func passes() { #expect(ProbeLogic.add(1, 2) == 3) }

    @Test("A display name") func named() { #expect(Bool(true)) }

    @Test func expectFails() {
        let a = 2, b = 3
        #expect(a + b == 6)
        #expect(ProbeLogic.words("a b c").count == 2, "words count")
        #expect(Point(x: 1, y: 2) == Point(x: 1, y: 3))
        #expect([1, 2, 3].contains(4))
        let o: Int? = nil
        #expect(o != nil)
    }

    @Test func requireFails() throws {
        let o: String? = nil
        let v = try #require(o)
        #expect(v.isEmpty)
    }

    @Test func requireBool() throws {
        try #require(1 > 2, "required comparison")
    }

    @Test func expectThrows() {
        #expect(throws: ProbeError.self) { throw ProbeError(code: 1) }
        #expect(throws: (any Error).self) { throw ProbeError(code: 2) }
        #expect(throws: ProbeError.self) { }
        #expect(throws: Never.self) { throw ProbeError(code: 3) }
    }

    @Test func throwsError() throws { throw ProbeError(code: 21) }

    @Test func issueRecord() {
        Issue.record("recorded issue")
        Issue.record(ProbeError(code: 22), "recorded error")
    }

    @Test(.disabled("not today")) func disabled() { Issue.record("must not run") }

    @Test(.enabled(if: false, "condition false")) func conditionallyOff() { Issue.record("must not run") }

    @Test(.enabled(if: true)) func conditionallyOn() {}

    @Test(.bug("https://example.com/issues/1", id: 1, "a tracked bug")) func withBug() {}

    @Test(.timeLimit(.minutes(1))) func withTimeLimit() async throws { try await Task.sleep(nanoseconds: 1_000_000) }

    @Test(.tags(.slow, .network)) func tagged() {}

    @Test func asyncPasses() async { let v = await Task { 5 }.value; #expect(v == 5) }

    @Test func currentTest() { print("Test.current: \(Test.current?.name ?? "nil")") }
}

@Suite struct Parameterized {
    @Test(arguments: [1, 2, 3, 4]) func even(n: Int) { #expect(n % 2 == 0) }

    @Test(arguments: Flavor.allCases) func flavors(f: Flavor) { #expect(f != .mint) }

    @Test(arguments: ["a", "b"], [1, 2]) func cartesian(s: String, n: Int) { #expect(!(s == "b" && n == 2)) }

    @Test(arguments: zip(["x", "y"], [10, 20])) func zipped(s: String, n: Int) { #expect(n == 10) }
}

@Suite struct KnownIssues {
    @Test func known() {
        withKnownIssue("broken for now") { #expect(1 == 2) }
    }
    @Test func knownThrown() {
        withKnownIssue { throw ProbeError(code: 31) }
    }
    @Test func knownIntermittent() {
        withKnownIssue("sometimes", isIntermittent: true) { }
    }
    @Test func knownNotRecorded() {
        withKnownIssue("expected but missing") { }
    }
    @Test func knownMatching() {
        withKnownIssue {
            Issue.record("match me")
            Issue.record("do not match")
        } matching: { issue in
            issue.comments.contains { $0.rawValue.contains("match me") }
        }
    }
}

@Suite struct Confirmations {
    @Test func confirmed() async {
        await confirmation("called twice", expectedCount: 2) { c in c(); c() }
    }
    @Test func underConfirmed() async {
        await confirmation("called once, wanted three", expectedCount: 3) { c in c() }
    }
    @Test func neverConfirmed() async {
        await confirmation("must not happen", expectedCount: 0) { c in c() }
    }
}

@Suite(.serialized) struct Serialized {
    @Test func first() { print("serialized first") }
    @Test func second() { print("serialized second") }
    @Suite struct Nested {
        @Test func inner() { #expect(Bool(true)) }
    }
}

struct LogScope: TestTrait, SuiteTrait, TestScoping {
    func provideScope(for test: Test, testCase: Test.Case?, performing function: @Sendable () async throws -> Void) async throws {
        print("scope begins: \(test.name)")
        try await function()
        print("scope ends: \(test.name)")
    }
}

@Suite(LogScope()) struct Scoped {
    @Test func insideScope() {}
}

@Suite struct Attachments {
    @Test func attachText() {
        Attachment.record("attached text", named: "note.txt")
    }
    @Test func attachAndFail() {
        Attachment.record(Data([1, 2, 3]), named: "bytes.bin")
        Issue.record("fails with an attachment")
    }
}

@Test func freeFunction() { #expect(ProbeLogic.ratio(1, 2) == 0.5) }

@Test func freeFunctionFails() { #expect(ProbeLogic.ratio(1, 0) == 0) }
