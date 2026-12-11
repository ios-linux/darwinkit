// x86Sim XCTest parity suite: XCUITest's API against Probe.app, call by call: launching and app state, queries and
// element properties, failed queries' messages, waits, taps and gestures, typing, controls, pickers, scrolling,
// alerts, sheets, a permission prompt through an interruption monitor, a web view, navigation, the device (orientation,
// appearance, home button), other apps, screenshots, an accessibility audit, launch performance. Some fail on purpose
// (their messages are what is compared). Platform-specific ones (tvOS remote, watchOS crown) at the end.
import XCTest
#if canImport(CoreLocation)
import CoreLocation
#endif

class ProbeUITestCase: XCTestCase {
    var app: XCUIApplication!
    override func setUpWithError() throws {
        app = XCUIApplication()
    }
    func launched(_ env: [String: String] = [:]) -> XCUIApplication {
        app.launchEnvironment = env
        app.launch()
        return app
    }
}

final class UILaunchTests: ProbeUITestCase {
    func testLaunchStateTerminate() {
        app.launchArguments = ["-ProbeArg", "yes"]
        app.launchEnvironment = ["PROBE_PRINT": "from-ui-test"]
        XCTAssertEqual(app.state, .notRunning)
        app.launch()
        XCTAssertEqual(app.state, .runningForeground)
        XCTAssertTrue(app.staticTexts["countLabel"].waitForExistence(timeout: 30))
        app.terminate()
        XCTAssertEqual(app.state, .notRunning)
        app.activate()
        XCTAssertEqual(app.state, .runningForeground)
    }

    #if !os(tvOS)
    func testRelaunchKeepsNothing() {
        let a = launched()
        a.buttons["addButton"].tap()
        XCTAssertEqual(a.staticTexts["countLabel"].label, "Count: 1")
        a.launch()
        XCTAssertEqual(a.staticTexts["countLabel"].label, "Count: 0")
    }
    #endif

    func testOtherApps() {
        let springboard = XCUIApplication(bundleIdentifier: "com.apple.springboard")
        print("springboard state \(springboard.state.rawValue)")
        #if os(iOS)
        let settings = XCUIApplication(bundleIdentifier: "com.apple.Preferences")
        settings.launch()
        XCTAssertEqual(settings.state, .runningForeground)
        settings.terminate()
        #endif
        let a = launched()
        XCTAssertEqual(a.state, .runningForeground)
    }

    func testLaunchPerformance() {
        let o = XCTMeasureOptions()
        o.iterationCount = 2
        measure(metrics: [XCTApplicationLaunchMetric()], options: o) {
            XCUIApplication().launch()
        }
    }
}

final class UIQueryTests: ProbeUITestCase {
    func testQueriesAndProperties() {
        let a = launched()
        let add = a.buttons["addButton"]
        XCTAssertTrue(add.waitForExistence(timeout: 30))
        print("add: identifier=\(add.identifier) label=\(add.label) enabled=\(add.isEnabled) hittable=\(add.isHittable) selected=\(add.isSelected) type=\(add.elementType.rawValue)")
        print("add frame \(add.frame)")
        let disabled = a.buttons["disabledButton"]
        print("disabled: enabled=\(disabled.isEnabled)")
        let field = a.textFields["nameField"]
        print("field: placeholder=\(field.placeholderValue ?? "nil") value=\(String(describing: field.value))")
        print("buttons matching Reset: \(a.buttons.matching(identifier: "resetButton").count)")
        print("predicate match: \(a.staticTexts.matching(NSPredicate(format: "label BEGINSWITH 'Count'")).count)")
        print("first button label: \(a.buttons.firstMatch.label)")
        print("descendants exist: \(a.descendants(matching: .staticText).firstMatch.exists)")
        print("element(boundBy: 0) exists: \(a.staticTexts.element(boundBy: 0).exists)")
        print("containing: \(a.otherElements.containing(.button, identifier: "addButton").firstMatch.exists)")
        XCTAssertEqual(a.staticTexts["countLabel"].label, "Count: 0")
    }

    func testDebugDescription() {
        let a = launched()
        XCTAssertTrue(a.buttons["addButton"].waitForExistence(timeout: 30))
        print(a.buttons["addButton"].debugDescription)
    }

    #if !os(tvOS)
    func testNoMatchFails() {
        let a = launched()
        // (the app's elements complete first: right after launch, Apple's own list races SwiftUI's lazily made ones)
        XCTAssertTrue(a.buttons["addButton"].waitForExistence(timeout: 30))
        a.buttons["noSuchButton"].tap()
    }
    #endif

    func testMultipleMatchesFails() {
        let a = launched()
        _ = a.buttons.element.label
    }

    func testWaits() {
        let a = launched()
        XCTAssertFalse(a.buttons["neverThere"].waitForExistence(timeout: 1))
        let label = a.staticTexts["countLabel"]
        #if !os(tvOS)
        a.buttons["addButton"].tap()
        XCTAssertTrue(label.wait(for: \.label, toEqual: "Count: 1", timeout: 5))
        #endif
        let exists = XCTNSPredicateExpectation(predicate: NSPredicate(format: "exists == true"), object: label)
        wait(for: [exists], timeout: 5)
        XCTAssertTrue(a.buttons["neverThere"].waitForNonExistence(timeout: 1))
    }

    func testWaitFails() {
        let a = launched()
        XCTAssertTrue(a.staticTexts["neverThere"].waitForExistence(timeout: 1), "element never shows")
    }
}

#if os(iOS) || os(visionOS)
final class UIInteractionTests: ProbeUITestCase {
    func testTapsAndGestures() {
        let a = launched()
        a.buttons["addButton"].tap()
        a.buttons["addButton"].tap()
        XCTAssertEqual(a.staticTexts["countLabel"].label, "Count: 2")
        a.staticTexts["doubleTapTarget"].doubleTap()
        a.staticTexts["holdTarget"].press(forDuration: 1.2)
        XCTAssertEqual(a.staticTexts["eventLog"].label, "add,add,double,hold")
        a.buttons["resetButton"].tap()
        XCTAssertEqual(a.staticTexts["countLabel"].label, "Count: 0")
    }

    func testTyping() {
        let a = launched()
        let field = a.textFields["nameField"]
        field.tap()
        field.typeText("Ada")
        XCTAssertEqual(a.staticTexts["greetingLabel"].label, "Hello, Ada!")
        field.typeText(String(repeating: XCUIKeyboardKey.delete.rawValue, count: 3))
        XCTAssertEqual(a.staticTexts["greetingLabel"].label, "Hello!")
        let secret = a.secureTextFields["passwordField"]
        secret.tap()
        secret.typeText("hunter2")
        print("secure value: \(String(describing: secret.value))")
    }

    func testControls() {
        let a = launched()
        a.switches["enabledToggle"].tap()
        XCTAssertEqual(a.staticTexts["toggleState"].label, "On")
        print("switch value: \(String(describing: a.switches["enabledToggle"].value))")
        a.sliders["levelSlider"].adjust(toNormalizedSliderPosition: 0.9)
        print("slider value: \(String(describing: a.sliders["levelSlider"].value))")
        a.steppers["stepper"].buttons.element(boundBy: 1).tap()
        print("stepper: \(a.staticTexts.matching(NSPredicate(format: "label BEGINSWITH 'Steps'")).firstMatch.label)")
    }

    #if os(iOS)
    func testPickerWheel() {
        let a = launched()
        let wheel = a.pickerWheels.firstMatch
        XCTAssertTrue(wheel.waitForExistence(timeout: 30))
        wheel.adjust(toPickerWheelValue: "Mint")
        XCTAssertEqual(a.staticTexts["flavorLabel"].label, "Flavor: Mint")
    }
    #endif

    func testCoordinatesAndDrag() {
        let a = launched()
        let add = a.buttons["addButton"]
        add.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5)).tap()
        XCTAssertEqual(a.staticTexts["countLabel"].label, "Count: 1")
        let start = a.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.7))
        start.press(forDuration: 0.2, thenDragTo: start.withOffset(CGVector(dx: 0, dy: -200)))
        a.swipeUp()
        a.swipeDown()
    }

    func testScrollList() {
        let a = launched()
        a.tabBars.buttons["List"].tap()
        let row = a.staticTexts["row40"]
        var n = 0
        while !row.isHittable && n < 10 { a.swipeUp(); n += 1 }
        XCTAssertTrue(row.isHittable)
        print("cells: \(a.cells.count > 0)")
    }

    func testAlertsAndSheets() {
        let a = launched()
        a.tabBars.buttons["Alerts"].tap()
        a.buttons["alertButton"].tap()
        let alert = a.alerts["Probe Alert"]
        XCTAssertTrue(alert.waitForExistence(timeout: 10))
        print("alert buttons: \(alert.buttons.allElementsBoundByIndex.map(\.label))")
        alert.buttons["OK"].tap()
        XCTAssertEqual(a.staticTexts["answerLabel"].label, "Answer: ok")
        a.buttons["sheetButton"].tap()
        XCTAssertTrue(a.staticTexts["sheetText"].waitForExistence(timeout: 10))
        a.buttons["Close"].tap()
        a.buttons["dialogButton"].tap()
        a.buttons["Second"].tap()
        XCTAssertEqual(a.staticTexts["answerLabel"].label, "Answer: second")
    }

    func testPermissionPrompt() {
        app.resetAuthorizationStatus(for: .location)
        let a = launched()
        let monitor = addUIInterruptionMonitor(withDescription: "Location") { alert in
            print("interruption: \(alert.label)")
            let allow = alert.buttons["Allow While Using App"]
            if allow.exists { allow.tap(); return true }
            return false
        }
        a.tabBars.buttons["Alerts"].tap()
        a.buttons["locationButton"].tap()
        a.tap()
        a.buttons["alertButton"].tap()
        removeUIInterruptionMonitor(monitor)
    }

    func testWebView() {
        let a = launched()
        a.tabBars.buttons["Web"].tap()
        let link = a.webViews.links["A link"]
        XCTAssertTrue(link.waitForExistence(timeout: 30))
        print("web heading: \(a.webViews.staticTexts["Probe Web"].exists) field placeholder: \(a.webViews.textFields.firstMatch.placeholderValue ?? "nil")")
    }

    func testNavigation() {
        let a = launched()
        a.buttons["detailsLink"].tap()
        XCTAssertTrue(a.staticTexts["detailText"].waitForExistence(timeout: 10))
        print("nav bar: \(a.navigationBars.firstMatch.identifier)")
        a.navigationBars.buttons.element(boundBy: 0).tap()
        XCTAssertTrue(a.buttons["addButton"].waitForExistence(timeout: 10))
    }

    #if os(iOS)
    func testPinchAndRotate() {
        let a = launched()
        a.tabBars.buttons["List"].tap()
        let list = a.collectionViews.firstMatch
        list.pinch(withScale: 1.5, velocity: 1)
        list.rotate(0.5, withVelocity: 1)
    }
    #endif

    func testActivitiesAroundActions() {
        let a = launched()
        XCTContext.runActivity(named: "Add twice") { _ in
            a.buttons["addButton"].tap()
            a.buttons["addButton"].tap()
        }
        XCTContext.runActivity(named: "Check") { act in
            act.add(XCTAttachment(string: a.staticTexts["countLabel"].label))
            XCTAssertEqual(a.staticTexts["countLabel"].label, "Count: 3", "deliberate UI failure in an activity")
        }
    }
}
#endif

final class UIDeviceTests: ProbeUITestCase {
    func testScreenshots() {
        let a = launched()
        XCTAssertTrue(a.buttons["addButton"].waitForExistence(timeout: 30))
        let s = XCTAttachment(screenshot: XCUIScreen.main.screenshot())
        s.name = "screen"
        s.lifetime = .keepAlways
        add(s)
        let e = XCTAttachment(screenshot: a.buttons["addButton"].screenshot())
        e.name = "button"
        e.lifetime = .keepAlways
        add(e)
        print("screens: \(XCUIScreen.screens.count)")
    }

    #if os(iOS)
    func testOrientationAndHome() {
        let a = launched()
        XCUIDevice.shared.orientation = .landscapeLeft
        print("orientation \(XCUIDevice.shared.orientation.rawValue)")
        XCUIDevice.shared.orientation = .portrait
        XCUIDevice.shared.press(.home)
        XCTAssertEqual(a.state, .runningBackground)
        a.activate()
        XCTAssertEqual(a.state, .runningForeground)
    }

    func testAppearanceAndLocation() {
        let a = launched()
        XCUIDevice.shared.appearance = .dark
        print("appearance \(XCUIDevice.shared.appearance.rawValue)")
        XCUIDevice.shared.appearance = .light
        XCUIDevice.shared.location = XCUILocation(location: CLLocation(latitude: 51.5, longitude: -0.12))
        print("location set: \(XCUIDevice.shared.location != nil)")
        XCTAssertTrue(a.exists)
    }
    #endif

    func testAccessibilityAudit() throws {
        let a = launched()
        XCTAssertTrue(a.buttons["addButton"].waitForExistence(timeout: 30))
        try a.performAccessibilityAudit()
    }
}

#if os(tvOS)
final class UITVTests: ProbeUITestCase {
    func testRemote() {
        let a = launched()
        XCUIRemote.shared.press(.down)
        XCUIRemote.shared.press(.up)
        XCUIRemote.shared.press(.select)
        print("focused: \(a.buttons.element(matching: NSPredicate(format: "hasFocus == true")).identifier)")
        XCUIRemote.shared.press(.menu)
    }
}
#endif

#if os(watchOS)
final class UIWatchTests: ProbeUITestCase {
    func testCrown() {
        let a = launched()
        XCUIDevice.shared.rotateDigitalCrown(delta: 0.5)
        XCTAssertTrue(a.exists)
    }
}
#endif
