// x86Sim XCTest parity suite: XCTest's API, hosted in Probe.app. Many tests fail ON PURPOSE: what matters is that
// every message, line, skip, expected failure, attachment and activity is Apple's. Nothing here depends on timing
// beyond a few short waits. Tests in GatedTests do something drastic only when PROBE_MODE asks (xcodebuild's
// TEST_RUNNER_PROBE_MODE): the default run leaves them passing.
import XCTest
@testable import Probe

struct ProbeError: Error, CustomStringConvertible {
    let code: Int
    var description: String { "ProbeError(code: \(code))" }
}

final class AssertionTests: XCTestCase {
    func testAllPass() throws {
        XCTAssert(true)
        XCTAssertTrue(1 < 2)
        XCTAssertFalse(1 > 2)
        XCTAssertNil(Optional<Int>.none)
        XCTAssertNotNil(Optional(1))
        XCTAssertEqual(ProbeLogic.add(2, 3), 5)
        XCTAssertEqual(0.1 + 0.2, 0.3, accuracy: 0.0001)
        XCTAssertNotEqual(1, 2)
        XCTAssertGreaterThan(2, 1)
        XCTAssertGreaterThanOrEqual(2, 2)
        XCTAssertLessThan(1, 2)
        XCTAssertLessThanOrEqual(2, 2)
        XCTAssertThrowsError(try { throw ProbeError(code: 1) }()) { XCTAssertTrue($0 is ProbeError) }
        XCTAssertNoThrow(try { }())
        let x: Int = try XCTUnwrap(Optional(3))
        XCTAssertEqual(x, 3)
        let a = NSObject()
        XCTAssertIdentical(a, a)
        XCTAssertNotIdentical(a, NSObject())
    }

    // every assertion's failure text, one after another (continueAfterFailure is on)
    func testFailureMessages() throws {
        XCTAssert(false)
        XCTAssert(false, "plain assert with message")
        XCTAssertTrue(false, "true expected")
        XCTAssertFalse(true)
        XCTAssertNil(Optional(7))
        XCTAssertNil(Optional("seven"), "nil expected")
        XCTAssertNotNil(Optional<Int>.none)
        XCTAssertEqual(ProbeLogic.add(2, 2), 5)
        XCTAssertEqual("abc", "abd", "strings")
        XCTAssertEqual([1, 2, 3], [1, 2, 4])
        XCTAssertEqual(0.1 + 0.2, 0.4, accuracy: 0.0001)
        XCTAssertNotEqual(3, 3)
        XCTAssertNotEqual(1.0, 1.05, accuracy: 0.1)
        XCTAssertGreaterThan(1, 2)
        XCTAssertGreaterThanOrEqual(1, 2)
        XCTAssertLessThan(2, 1)
        XCTAssertLessThanOrEqual(2, 1)
        XCTAssertThrowsError(try { }())
        XCTAssertNoThrow(try { throw ProbeError(code: 2) }())
        let a = NSObject(), b = NSObject()
        XCTAssertIdentical(a, b)
        XCTAssertNotIdentical(a, a)
        XCTFail()
        XCTFail("explicit failure ✓ ünïcödé")
        XCTAssertEqual(Optional<Int>.none, 1)
        _ = try XCTUnwrap(Optional<String>.none, "unwrap message")
    }

    func testThrows() throws {
        throw ProbeError(code: 42)
    }

    func testThrowsNSError() throws {
        throw NSError(domain: "ProbeDomain", code: 7, userInfo: [NSLocalizedDescriptionKey: "a described NSError"])
    }

    func testStopsAfterFirstFailure() {
        continueAfterFailure = false
        XCTAssertEqual(1, 2, "first")
        XCTAssertEqual(3, 4, "never reached")
    }

    func testUncaughtObjCException() {
        NSException(name: .invalidArgumentException, reason: "probe exception reason", userInfo: nil).raise()
    }
}

final class SkipTests: XCTestCase {
    func testSkip() throws { throw XCTSkip("plain skip") }
    func testSkipNoMessage() throws { throw XCTSkip() }
    func testSkipIf() throws { try XCTSkipIf(true, "skip if true") }
    func testSkipIfFalse() throws { try XCTSkipIf(false, "not skipped") }
    func testSkipUnless() throws { try XCTSkipUnless(1 > 2, "skip unless") }
    func testSkipAfterFailure() throws {
        XCTFail("failed before skipping")
        throw XCTSkip("skipped after a failure")
    }
}

final class SkipInSetUpTests: XCTestCase {
    override func setUpWithError() throws { throw XCTSkip("skipped in setUp") }
    func testOne() {}
    func testTwo() {}
}

final class ExpectFailureTests: XCTestCase {
    func testExpectFailure() {
        XCTExpectFailure("known bug 123")
        XCTAssertEqual(1, 2)
    }
    func testExpectFailureBlock() {
        XCTExpectFailure("block form") {
            XCTAssertTrue(false, "inside the block")
        }
        XCTAssertTrue(true)
    }
    func testExpectFailureNonStrictNone() {
        XCTExpectFailure("non-strict, none happens", strict: false)
    }
    func testExpectFailureStrictNone() {
        XCTExpectFailure("strict, none happens")
    }
    func testExpectFailureMatcher() {
        let options = XCTExpectedFailure.Options()
        options.issueMatcher = { $0.compactDescription.contains("matched") }
        XCTExpectFailure("only matched issues", options: options)
        XCTFail("this one is matched")
        XCTFail("this one is not")
    }
    func testExpectFailureDisabled() {
        let options = XCTExpectedFailure.Options()
        options.isEnabled = false
        XCTExpectFailure("disabled", options: options)
        XCTFail("still a failure")
    }
    func testExpectFailureThrown() throws {
        XCTExpectFailure("thrown error expected")
        throw ProbeError(code: 3)
    }
}

final class ExpectationTests: XCTestCase {
    func testFulfilled() {
        let e = expectation(description: "fulfilled")
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.05) { e.fulfill() }
        wait(for: [e], timeout: 5)
    }
    func testTimesOut() {
        let e = expectation(description: "never fulfilled")
        wait(for: [e], timeout: 0.2)
    }
    func testTwoTimeOut() {
        let a = expectation(description: "first never")
        let b = expectation(description: "second never")
        wait(for: [a, b], timeout: 0.2)
    }
    func testInvertedPasses() {
        let e = expectation(description: "must not happen")
        e.isInverted = true
        wait(for: [e], timeout: 0.1)
    }
    func testInvertedFails() {
        let e = expectation(description: "inverted but fulfilled")
        e.isInverted = true
        e.fulfill()
        wait(for: [e], timeout: 0.1)
    }
    func testFulfillmentCount() {
        let e = expectation(description: "three times")
        e.expectedFulfillmentCount = 3
        e.fulfill(); e.fulfill()
        wait(for: [e], timeout: 0.2)
    }
    func testOverFulfill() {
        let e = expectation(description: "over fulfilled")
        e.assertForOverFulfill = true
        e.fulfill()
        e.fulfill()
        wait(for: [e], timeout: 0.1)
    }
    func testEnforceOrder() {
        let a = expectation(description: "A"), b = expectation(description: "B")
        b.fulfill(); a.fulfill()
        wait(for: [a, b], timeout: 0.2, enforceOrder: true)
    }
    func testWaiterResults() {
        let e = expectation(description: "waiter")
        let r = XCTWaiter.wait(for: [e], timeout: 0.1)
        print("XCTWaiter result: \(r.rawValue)")
        XCTAssertEqual(r, .timedOut)
        let f = XCTestExpectation(description: "done")
        f.fulfill()
        XCTAssertEqual(XCTWaiter().wait(for: [f], timeout: 1), .completed)
    }
    func testAsyncFulfillment() async {
        let e = XCTestExpectation(description: "async")
        Task { e.fulfill() }
        await fulfillment(of: [e], timeout: 5)
    }
    func testAsyncFulfillmentTimesOut() async {
        let e = XCTestExpectation(description: "async never")
        await fulfillment(of: [e], timeout: 0.2)
    }
    func testNotification() {
        let name = Notification.Name("ProbeNote")
        let e = expectation(forNotification: name, object: nil)
        NotificationCenter.default.post(name: name, object: nil)
        wait(for: [e], timeout: 1)
        let never = XCTNSNotificationExpectation(name: Notification.Name("ProbeNever"))
        wait(for: [never], timeout: 0.1)
    }
    func testPredicate() {
        let box = NSMutableArray()
        box.add(1)
        let e = expectation(for: NSPredicate(format: "count == 1"), evaluatedWith: box)
        wait(for: [e], timeout: 2)
        let never = XCTNSPredicateExpectation(predicate: NSPredicate(format: "count == 5"), object: box)
        wait(for: [never], timeout: 0.1)
    }
    @objc dynamic var kvoValue = 0
    func testKVO() {
        let e = keyValueObservingExpectation(for: self, keyPath: "kvoValue", expectedValue: 2)
        kvoValue = 2
        wait(for: [e], timeout: 1)
        let never = XCTKVOExpectation(keyPath: "kvoValue", object: self, expectedValue: 9)
        wait(for: [never], timeout: 0.1)
    }
    func testDarwinNotification() {
        let e = XCTDarwinNotificationExpectation(notificationName: "com.x86sim.probe.never")
        wait(for: [e], timeout: 0.1)
    }
}

final class LifecycleTests: XCTestCase {
    override class func setUp() { print("LifecycleTests class setUp") }
    override class func tearDown() { print("LifecycleTests class tearDown") }
    override func setUpWithError() throws { print("setUpWithError \(name)") }
    override func setUp() async throws { print("async setUp \(name)") }
    override func tearDown() async throws { print("async tearDown \(name)") }
    override func tearDownWithError() throws { print("tearDownWithError \(name)") }
    func testA() {
        addTeardownBlock { print("teardown block 1") }
        addTeardownBlock { print("teardown block 2") }
        print("testA body")
    }
    func testB() async throws {
        try await Task.sleep(nanoseconds: 10_000_000)
        print("testB body")
    }
    func testTeardownBlockFails() {
        addTeardownBlock { XCTFail("failure in a teardown block") }
    }
}

final class IssueTests: XCTestCase {
    func testRecordIssue() {
        var issue = XCTIssue(type: .assertionFailure, compactDescription: "custom issue", detailedDescription: "the long story",
                             sourceCodeContext: XCTSourceCodeContext(location: XCTSourceCodeLocation(filePath: #filePath, lineNumber: 300)),
                             associatedError: ProbeError(code: 9), attachments: [XCTAttachment(string: "issue attachment")])
        issue.add(XCTAttachment(string: "added later"))
        record(issue)
    }
    func testRecordSystemIssue() {
        record(XCTIssue(type: .system, compactDescription: "a system issue"))
    }
    func testRecordThrownErrorIssue() {
        record(XCTIssue(type: .thrownError, compactDescription: "recorded as thrown", associatedError: ProbeError(code: 5)))
    }
}

final class ActivityAttachmentTests: XCTestCase {
    func testActivitiesAndAttachments() throws {
        XCTContext.runActivity(named: "Outer step") { outer in
            outer.add(XCTAttachment(string: "outer text"))
            XCTContext.runActivity(named: "Inner step") { inner in
                let a = XCTAttachment(data: Data([0, 1, 2, 3]), uniformTypeIdentifier: "public.data")
                a.name = "bytes.bin"
                a.lifetime = .keepAlways
                inner.add(a)
            }
        }
        let s = XCTAttachment(string: "kept always ✓")
        s.name = "Kept string"
        s.lifetime = .keepAlways
        add(s)
        let p = XCTAttachment(plistObject: ["k": "v", "n": 1] as NSDictionary)
        p.name = "a plist"
        p.lifetime = .keepAlways
        add(p)
        let url = FileManager.default.temporaryDirectory.appendingPathComponent("probe-file.txt")
        try "file contents\n".write(to: url, atomically: true, encoding: .utf8)
        let f = XCTAttachment(contentsOfFile: url)
        f.lifetime = .keepAlways
        add(f)
        let u = XCTAttachment(string: "with user info")
        u.userInfo = ["key": "value"]
        u.lifetime = .keepAlways
        add(u)
        let d = XCTAttachment(string: "dropped on success (default lifetime)")
        add(d)
        #if os(iOS) || os(tvOS) || os(visionOS)
        let img = UIGraphicsImageRenderer(size: CGSize(width: 4, height: 4)).image { ctx in
            UIColor.red.setFill(); ctx.fill(CGRect(x: 0, y: 0, width: 4, height: 4))
        }
        let i = XCTAttachment(image: img)
        i.name = "red square"
        i.lifetime = .keepAlways
        add(i)
        #endif
    }
    func testAttachmentsOnFailure() {
        add(XCTAttachment(string: "kept because the test fails"))
        XCTContext.runActivity(named: "Failing step") { _ in
            XCTFail("failure inside an activity")
        }
    }
}

final class ObserverTests: XCTestCase {
    final class Observer: NSObject, XCTestObservation {
        func testCaseWillStart(_ testCase: XCTestCase) { print("observer: will start \(testCase.name)") }
        func testCase(_ testCase: XCTestCase, didRecord issue: XCTIssue) { print("observer: issue \(issue.compactDescription)") }
        func testCaseDidFinish(_ testCase: XCTestCase) { print("observer: did finish \(testCase.name)") }
    }
    static let observer = Observer()
    override class func setUp() { XCTestObservationCenter.shared.addTestObserver(observer) }
    override class func tearDown() { XCTestObservationCenter.shared.removeTestObserver(observer) }
    func testObserved() { XCTFail("seen by the observer") }
    func testObservedPass() {}
}

final class PerformanceTests: XCTestCase {
    func testMeasureDefault() {
        measure { _ = (0..<2000).map { $0 * 2 }.reduce(0, +) }
    }
    func testMeasureMetrics() {
        let o = XCTMeasureOptions()
        o.iterationCount = 3
        measure(metrics: [XCTClockMetric(), XCTCPUMetric(), XCTMemoryMetric(), XCTStorageMetric()], options: o) {
            _ = (0..<2000).map { String($0) }.joined()
        }
    }
    func testMeasureManual() {
        let o = XCTMeasureOptions()
        o.iterationCount = 2
        o.invocationOptions = [.manuallyStart, .manuallyStop]
        measure(metrics: [XCTClockMetric()], options: o) {
            startMeasuring()
            _ = (0..<1000).reduce(0, +)
            stopMeasuring()
        }
    }
    func testMeasureMetricsLegacy() {
        measureMetrics([.wallClockTime], automaticallyStartMeasuring: true) {
            _ = (0..<1000).reduce(0, +)
        }
    }
    func testSignpostMetric() {
        let o = XCTMeasureOptions()
        o.iterationCount = 2
        measure(metrics: [XCTOSSignpostMetric.customSignpostMetric], options: o) {
            _ = (0..<500).reduce(0, +)
        }
    }
}

extension XCTOSSignpostMetric {
    static var customSignpostMetric: XCTOSSignpostMetric {
        XCTOSSignpostMetric(subsystem: "com.x86sim.probe", category: "probe", name: "work")
    }
}

final class AsyncTests: XCTestCase {
    func testAsyncPass() async throws {
        let v = await Task { ProbeLogic.add(1, 1) }.value
        XCTAssertEqual(v, 2)
    }
    func testAsyncThrows() async throws {
        try await Task.sleep(nanoseconds: 1_000_000)
        throw ProbeError(code: 11)
    }
    @MainActor func testMainActor() {
        XCTAssertTrue(Thread.isMainThread)
    }
}

final class EnvironmentTests: XCTestCase {
    // what xcodebuild hands the test process: printed, so the console compares it
    func testEnvironment() {
        let env = ProcessInfo.processInfo.environment
        for k in ["PROBE_MODE", "PROBE_PRINT", "XCTestBundlePath", "XCTestSessionIdentifier", "NSUnbufferedIO", "TERM",
                  "OS_ACTIVITY_DT_MODE", "SWIFT_BACKTRACE", "RUN_DESTINATION_DEVICE_NAME", "RUN_DESTINATION_DEVICE_PLATFORM_IDENTIFIER",
                  "SIMULATOR_DEVICE_NAME", "SIMULATOR_MODEL_IDENTIFIER", "SIMULATOR_RUNTIME_VERSION", "SIMULATOR_RUNTIME_BUILD_VERSION",
                  "XCODE_SCHEME_NAME", "XCODE_PRODUCT_BUILD_VERSION", "CA_DEBUG_TRANSACTIONS", "CA_ASSERT_MAIN_THREAD_TRANSACTIONS",
                  "SQLITE_ENABLE_THREAD_ASSERTIONS", "XCInjectBundleInto", "DYLD_INSERT_LIBRARIES", "__XPC_DYLD_LIBRARY_PATH",
                  "LLVM_PROFILE_FILE", "XCTestConfigurationFilePath"] {
            print("env \(k)=\(env[k].map { _ in "set" } ?? "unset")")
        }
        print("env names with TEST_RUNNER: \(env.keys.filter { $0.contains("TEST_RUNNER") }.sorted())")
        for k in ["LLVM_PROFILE_FILE", "__XPC_LLVM_PROFILE_FILE", "XCInjectBundleInto", "OS_ACTIVITY_DT_MODE",
                  "NSUnbufferedIO", "TERM", "SWIFT_BACKTRACE", "NSApplicationQuitWithoutSuddenTermination"] {
            print("value \(k)=\(env[k] ?? "-")")
        }
        print("locale \(Locale.current.identifier) languages \(Locale.preferredLanguages.prefix(1))")
        print("bundle \(Bundle.main.bundleIdentifier ?? "nil") test bundle \(Bundle(for: EnvironmentTests.self).bundleIdentifier ?? "nil")")
    }
}

// drastic only when asked (PROBE_MODE from xcodebuild's TEST_RUNNER_PROBE_MODE)
final class GatedTests: XCTestCase {
    var mode: String { ProcessInfo.processInfo.environment["PROBE_MODE"] ?? "" }
    func testCrash() {
        if mode == "crash" {
            let p = UnsafeMutablePointer<Int>(bitPattern: 0x8)!
            p.pointee = 1
        }
    }
    func testFatalError() {
        if mode == "fatal" { fatalError("probe fatal error") }
    }
    func testHang() {
        if mode == "hang" { Thread.sleep(forTimeInterval: 600) }
    }
    static var runs = 0
    func testFlaky() {
        GatedTests.runs += 1
        if mode == "flaky" && GatedTests.runs == 1 { XCTFail("fails the first time only") }
    }
    func testAfterGated() {}
}
