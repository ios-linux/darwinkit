import XCTest

final class QualificationUITests: XCTestCase {
    override func setUp() {
        super.setUp()
        continueAfterFailure = false
    }

    func testNativeAccessibilityAndInteraction() {
        let app = XCUIApplication()
        app.launch()

        let title = app.staticTexts["reference-title"]
        XCTAssertTrue(title.waitForExistence(timeout: 15))
        XCTAssertEqual(title.label, "SwiftUI reference")

        let count = app.staticTexts["reference-count"]
        XCTAssertEqual(count.label, "Count: 0")
        app.buttons["reference-increment"].tap()
        XCTAssertEqual(count.label, "Count: 1")

        let secureField = app.secureTextFields["reference-password"]
        XCTAssertTrue(secureField.exists)
        secureField.tap()
        let syntheticValue = "masked42"
        secureField.typeText(syntheticValue)
        let accessibleValue = secureField.value as? String
        XCTAssertFalse(accessibleValue == syntheticValue)
        XCTAssertFalse(accessibleValue?.contains(syntheticValue) ?? false)
    }

    func testInjectedFailure() throws {
        try XCTSkipUnless(
            ProcessInfo.processInfo.environment["QUALIFICATION_EXPECT_FAILURE"] == "1",
            "Run only when exercising the failure path"
        )
        XCTFail("QUALIFICATION_EXPECTED_FAILURE")
    }

    func testPlanSelectionAndRetry() throws {
        let configuration = ProcessInfo.processInfo.environment["QUALIFICATION_TEST_CONFIGURATION"]
        try XCTSkipUnless(configuration != nil, "Run only from the qualification test plan")
        let documents = try FileManager.default.url(
            for: .documentDirectory, in: .userDomainMask, appropriateFor: nil, create: true
        )
        let pid = String(ProcessInfo.processInfo.processIdentifier)
        let stable = documents.appendingPathComponent("qualification-plan-stable.txt")
        let first = documents.appendingPathComponent("qualification-plan-first.txt")
        let second = documents.appendingPathComponent("qualification-plan-second.txt")

        switch configuration {
        case "stable":
            let app = XCUIApplication()
            app.launch()
            let title = app.staticTexts["reference-title"]
            XCTAssertTrue(title.waitForExistence(timeout: 30))
            XCTAssertEqual(title.label, "SwiftUI reference")
            XCTAssertFalse(FileManager.default.fileExists(atPath: first.path))
            try pid.write(to: stable, atomically: true, encoding: .utf8)
        case "retry":
            XCTAssertTrue(FileManager.default.fileExists(atPath: stable.path))
            if !FileManager.default.fileExists(atPath: first.path) {
                try pid.write(to: first, atomically: true, encoding: .utf8)
                XCTFail("QUALIFICATION_PLAN_FIRST_ATTEMPT")
                return
            }
            XCTAssertFalse(FileManager.default.fileExists(atPath: second.path))
            XCTAssertNotEqual(try String(contentsOf: first, encoding: .utf8), pid)
            try pid.write(to: second, atomically: true, encoding: .utf8)
        default:
            XCTFail("Expected the test plan to supply a named configuration")
        }
    }

    func testFailureScreenshotAttachment() throws {
        try XCTSkipUnless(
            ProcessInfo.processInfo.environment["QUALIFICATION_EXPECT_FAILURE"] == "1",
            "Run only when exercising the failure path"
        )
        let app = XCUIApplication()
        app.launch()
        XCTAssertTrue(app.staticTexts["reference-title"].waitForExistence(timeout: 30))
        XCTAssertEqual(app.staticTexts["reference-count"].label, "Count: 0")
        let attachment = XCTAttachment(data: app.screenshot().pngRepresentation, uniformTypeIdentifier: "public.png")
        attachment.name = "Qualification-failure-screenshot"
        attachment.lifetime = .deleteOnSuccess
        add(attachment)
        XCTFail("QUALIFICATION_SCREENSHOT_EXPECTED_FAILURE")
    }
}
