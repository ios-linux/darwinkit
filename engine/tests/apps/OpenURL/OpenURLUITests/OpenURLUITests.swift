// x86Sim (issue #162): the reporter's steps. XCUIApplication.open(_:) on the app under test, after a launch with
// arguments (the app running: the URL reaches it, no relaunch) and with the app not running (it is launched with its
// launch arguments and gets the URL). An `openurl:` line reports what XCUITest sees. Apple's simulator (Xcode 27.2,
// mac.sh): iOS and visionOS pass both; tvOS passes the first and fails the second at its own terminate ("Failed to
// terminate"); watchOS gives the URL without the launch arguments and fails the second ("does not have a process ID").
import XCTest

final class OpenURLUITests: XCTestCase {
    override func setUp() { continueAfterFailure = false }

    func testOpenURLWhileRunning() {
        let app = XCUIApplication()
        app.launchArguments = ["-someArg"]
        app.launch()
        XCTAssertTrue(app.staticTexts["url"].waitForExistence(timeout: 30))
        let pid = app.staticTexts["pid"].label
        app.open(URL(string: "x86simopenurl://talk")!)
        let got = app.staticTexts["url: x86simopenurl://talk"]
        XCTAssertTrue(got.waitForExistence(timeout: 30))
        print("openurl: running: before \(pid), after \(app.staticTexts["pid"].label) | \(app.staticTexts["args"].label) | \(app.staticTexts["url"].label) | state \(app.state.rawValue)")
        XCTAssertEqual(app.state, .runningForeground)
        #if !os(watchOS)   // (watchOS: the app gets no launch arguments with the URL, on Apple's simulator too)
        XCTAssertTrue(app.staticTexts["args"].label.contains("-someArg"))
        #endif
    }

    func testOpenURLNotRunning() {
        let app = XCUIApplication()
        app.launchArguments = ["-otherArg"]
        app.terminate()
        app.open(URL(string: "x86simopenurl://cold")!)
        let got = app.staticTexts["url: x86simopenurl://cold"]
        XCTAssertTrue(got.waitForExistence(timeout: 60))
        print("openurl: cold: \(app.staticTexts["args"].label) | \(app.staticTexts["url"].label) | state \(app.state.rawValue)")
        XCTAssertEqual(app.state, .runningForeground)
        #if !os(watchOS)
        XCTAssertTrue(app.staticTexts["args"].label.contains("-otherArg"))
        #endif
    }
}
