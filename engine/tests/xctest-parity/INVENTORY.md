# Apple simulator testing features: parity inventory

Every testing feature Xcode 27.2 ships for the Simulator, from Apple's own sources (`xcodebuild -help`, `xcrun simctl
help`, `xcresulttool help`, `xccov help`, `xctrace help`, XCTest / XCUIAutomation / Testing / StoreKitTest
interfaces in the Xcode 27.2 SDK), one row per feature, and how the parity suite (`parity.py`) checks it against
Apple's simulator. Status:

- **covered**: a scenario runs it on both sides and the comparison passes (field by field, see `golden/`)
- **differs**: a scenario runs it; the comparison fails (the report names the fields), work open
- **tolerated**: covered, with an allowlist entry (`allowlist.py`) tied to docs/TESTING.md "Differences from Xcode"
- **gap**: not checked yet (reason)
- **n/a**: Apple's simulator does not do it (evidence)

The `id` column is the scenarios' `covers` tag (`parity.py --list`).

## xcodebuild (test actions and options)

| id | feature | scenarios | status |
|----|---------|-----------|--------|
| test-action | `xcodebuild test` (build + run) | demo-test-build | |
| (twb) | `test-without-building -scheme` | every demo-/probe- scenario | |
| xctestrun | `build-for-testing`: `.xctestrun` names, format 1 / 2, keys; one per test plan | demo-unit, probe-unit (products) | |
| (xctestrun-run) | `test-without-building -xctestrun F` | gap: scenario to add | |
| (test-products) | `-testProductsPath` (`.xctestproducts`) | gap | |
| sel-forms | `-only-testing` / `-skip-testing`: target, class, method, Swift Testing ids | demo-sel-forms, probe-sel-swt | |
| sel-skip | `-skip-testing:Target` | demo-sel-skip-target | |
| sel-exit70 | `-only-testing` of no target: exit 70, its bundle | demo-sel-notarget | |
| sel-swt | Swift Testing selections (suites, nested suites, parameterized functions, free functions) | multi-sel-swt, probe-sel-swt | |
| sel-response-file | `-only-testing @file` (response file) | probe-sel-response | |
| enumerate | `-enumerate-tests` text/json, flat/hierarchical, `-test-enumeration-output-path` | demo-enum-*, probe-enum-* | |
| enumerate-swt | enumeration of Swift Testing tests | probe-enum-json, probe-enum-flat | |
| repetitions | `-test-iterations`, `-retry-tests-on-failure`, `-run-tests-until-failure` | demo-rep-*, probe-flaky-retry | |
| relaunch | `-test-repetition-relaunch-enabled YES` | demo-relaunch, probe-flaky-relaunch | |
| parallel | `-parallel-testing-enabled`, `-parallel-testing-worker-count`, `-maximum-parallel-testing-workers` | demo-parallel-logic, probe-parallel-max | |
| hang-allowance | `-test-timeouts-enabled`, `-default/-maximum-test-execution-time-allowance` | probe-hang | |
| language | `-testLanguage` / `-testRegion` | demo-lang | |
| diagnostics | `-collect-test-diagnostics on-failure/never` | demo-diag-never, every failing run | |
| coverage | `-enableCodeCoverage YES` | demo-coverage | |
| build-log | the test action's build log in the bundle | demo-test-build | |
| build-failure | a failing test build: console, exit 65, bundle | demo-build-fail | |
| two-actions | `build-for-testing test-without-building` on one command line (CI scripts: Nimble's), passing and with a failing build | demo-bft-twb, demo-bft-twb-fail | |
| showdestinations | `-showdestinations` | demo-showdest | |
| showtestplans | `-showTestPlans` | probe-showtestplans | |
| destination-nomatch | a destination no device matches: exit 70 | demo-dest-nomatch | |
| result-stream | `-resultStreamPath` | probe-result-stream | |
| perf-diagnostics | `-enablePerformanceTestsDiagnostics YES` | probe-perf-diag | |
| package-tests | `xcodebuild test` in a Swift package directory | multi-* | |
| test-runner-env | `TEST_RUNNER_<VAR>` environment to the test process | probe-unit (EnvironmentTests), probe-crash | |
| (sanitizers) | `-enableAddressSanitizer` / `-enableThreadSanitizer` / `-enableUndefinedBehaviorSanitizer` | gap: ASan/TSan refused here (docs) | |
| (multi-dest) | several `-destination`s, `-maximum-concurrent-test-simulator-destinations`, `-disable-concurrent-destination-testing` | gap: one phone limit | |
| (dest-timeout) | `-destination-timeout` | gap | |
| (result-bundle-version) | `-resultBundleVersion 3` | gap | |
| (only-test-config) | `-only-test-configuration` / `-skip-test-configuration` | probe-plan-configs-only / -skip | |

## XCTest

| id | feature | scenarios | status |
|----|---------|-----------|--------|
| hosted | unit tests hosted in an app | demo-unit, probe-unit | |
| logic | logic tests (xctest tool) | demo-unit, probe-logic | |
| xct-assert | every XCTAssert* (pass, and each failure's message) | probe-unit AssertionTests | |
| xct-unwrap | XCTUnwrap | probe-unit | |
| throw-line | a test that throws: the line it threw from | demo-unit, probe-unit | |
| xct-skip | XCTSkip / XCTSkipIf / XCTSkipUnless, skip in setUp, skip after a failure | probe-unit SkipTests | |
| xct-expect-failure | XCTExpectFailure: plain, block, strict / non-strict, issueMatcher, disabled, thrown | probe-unit, multi-swt | |
| xct-expectation | XCTestExpectation: fulfil, timeout, inverted, count, over-fulfil, enforceOrder, XCTWaiter results, fulfillment(of:) async, notification / predicate / KVO / Darwin expectations | probe-unit ExpectationTests | |
| xct-lifecycle | class/instance setUp/tearDown (throwing, async), addTeardownBlock, a failure in a teardown block | probe-unit LifecycleTests | |
| xct-issue | XCTIssue record (types, source context, attachments, associated error) | probe-unit IssueTests | |
| xct-activity | XCTContext.runActivity (nested, attachments) | probe-unit | |
| xct-attachment | XCTAttachment: string, data + UTI, plist, file, image, userInfo, lifetimes | probe-unit | |
| xct-observation | XCTestObservation observers | probe-unit ObserverTests | |
| xct-measure | measure / measure(metrics:options:), XCTMeasureOptions (iterations, manual start/stop), measureMetrics, XCTClock/CPU/Memory/Storage/OSSignpost metrics | probe-unit PerformanceTests | |
| xct-async | async tests, @MainActor tests | probe-unit AsyncTests | |
| crash-relaunch | a crashing test (signal, fatalError): failure, restart, crash log | probe-crash, probe-fatal | |
| early-exit | the host app ends before any test | probe-early-exit | |
| (uncaught-exception) | uncaught Objective-C exception in a test | probe-unit testUncaughtObjCException | |
| (baselines) | performance baselines (xcbaselines) | gap: baselines are per machine (docs) | |

## Swift Testing

| id | feature | scenarios | status |
|----|---------|-----------|--------|
| swt-hosted | Swift Testing hosted in an app, after XCTest | demo-unit | |
| swt-suites | suites, nested suites, same names in suites | multi-swt | |
| swt-traits | .disabled, .enabled(if:), .bug, .tags, .timeLimit, display names | probe-unit BasicsSuite | |
| swt-params | parameterized: one collection, enums, two collections, zip | probe-unit Parameterized, multi-swt | |
| swt-expect | #expect (values, subexpressions), #expect(throws:) forms | probe-unit, multi-swt | |
| swt-expect-values | #expect values in the bundle | multi-swt | |
| swt-require | #require (optional, Bool) | probe-unit | |
| swt-confirmation | confirmation (count, under, over) | probe-unit | |
| swt-known-issue | withKnownIssue (plain, thrown, intermittent, not recorded, matching) | probe-unit, multi-swt | |
| swt-issue-record | Issue.record (message, error) | probe-unit | |
| swt-attachment | Attachment.record | probe-unit | |
| swt-scoping | custom TestTrait / SuiteTrait with TestScoping | probe-unit Scoped | |
| swt-serialized | .serialized suites | probe-unit Serialized | |
| (exit-tests) | #expect(processExitsWith:) | n/a: Testing's simulator interfaces mark it `@available(*, unavailable, message: "Exit tests are not available on this platform.")` | n/a |

## XCUITest

| id | feature | scenarios | status |
|----|---------|-----------|--------|
| ui | UI test runner, app under test | demo-ui | |
| ui-launch | launch / terminate / activate, state, launchArguments / launchEnvironment, relaunch | probe-ui UILaunchTests | |
| ui-other-apps | other apps by bundle id (SpringBoard, Settings) | probe-ui | |
| ui-query | queries (descendants, matching identifier / predicate, firstMatch, element(boundBy:), containing), element properties | probe-ui-core, probe-ui | |
| ui-errors | failed queries' messages ("No matches found", "Multiple matching elements") | probe-ui-core | |
| ui-wait | waitForExistence, wait(for:toEqual:), XCTNSPredicateExpectation on elements, waitForNonExistence | probe-ui-core | |
| ui-tap | tap, doubleTap, press(forDuration:) | probe-ui-core | |
| ui-gesture | swipes, press-and-drag, coordinates, pinch, rotate | probe-ui | |
| ui-type | typeText, delete key, secure fields | probe-ui-core | |
| ui-controls | switches, sliders (adjust), steppers | probe-ui | |
| ui-picker | picker wheels (adjust(toPickerWheelValue:)) | probe-ui | |
| ui-scroll | scrolling a list | probe-ui | |
| ui-alert | alerts, sheets, confirmation dialogs | probe-ui | |
| ui-interruption | addUIInterruptionMonitor + a permission prompt, resetAuthorizationStatus | probe-ui | |
| ui-webview | web views' elements | probe-ui | |
| ui-navigation | navigation bars, tab bars | probe-ui | |
| ui-device | XCUIDevice: orientation, home button, appearance, location | probe-ui | |
| ui-screenshot | XCUIScreen / element screenshots as attachments | probe-ui | |
| ui-a11y-audit | performAccessibilityAudit | probe-ui | |
| ui-launch-metric | XCTApplicationLaunchMetric | probe-ui | |
| ui-activities | XCUITest's automatic activities | demo-ui, probe-ui | |
| screen-recording | per-test screen recording policy | demo-ui | |
| ui-failure-snapshot | failure UI snapshot / screenshot policy | demo-ui | |
| (ui-tv-remote) | XCUIRemote (tvOS) | probe-ui on tvOS | |
| (ui-watch-crown) | Digital Crown (watchOS) | probe-ui on watchOS | |

## Test plans

| id | feature | scenarios | status |
|----|---------|-----------|--------|
| plan-configs | configurations | probe-plan-configs | |
| plan-env / plan-args | environment / arguments per plan and configuration | probe-plan-configs | |
| plan-language | language / region per configuration | probe-plan-configs | |
| plan-only-config | -only-test-configuration / -skip-test-configuration | probe-plan-configs-only, -skip | |
| plan-tags | selectedTags / skippedTags | probe-plan-tags | |
| plan-random | testExecutionOrdering random | probe-plan-options | |
| plan-repetition | testRepetitionMode / maximumTestRepetitions | probe-plan-options | |
| plan-timeouts | testTimeoutsEnabled / defaultTestExecutionTimeAllowance | probe-plan-options | |
| plan-attachment-lifetime | userAttachmentLifetime / uiTestingScreenshotsLifetime | probe-plan-options | |
| plan-selected-tests / plan-skipped-tests | selectedTests / skippedTests | probe-plan-options | |
| plan-coverage-targets | codeCoverage targets | probe-plan-options | |
| plan-unknown | -testPlan of no plan | probe-plan-unknown | |

## Result bundles and tools

Every scenario with a bundle compares what Apple's own tools read from it: `xcresulttool get test-results summary /
tests / test-details / activities / insights / metrics`, `get build-results`, `get log --type build / action /
console`, `get content-availability`, the legacy object graph (`get object --legacy`, every typed
reference followed), `export attachments` (manifest and files), `export diagnostics` (files), `xccov view --report
--json`, the bundle's Info.plist and file list.

| id | feature | status |
|----|---------|--------|
| (xcresulttool-metadata) | `xcresulttool metadata get` | n/a: crashes on the Mac (SIGTRAP, exit 133) for every bundle, Xcode 27.2: not compared |
| (xcresulttool-merge) | `xcresulttool merge` | gap |
| (xcresulttool-compare) | `xcresulttool compare` | gap |
| (xcresulttool-export-metrics) | `xcresulttool export metrics` | gap |
| (xccov-diff) | `xccov diff` | gap |
| (xctrace) | `xctrace record --device <sim>` | gap |

## Not yet in the suite (by how often projects use them)

| feature | status |
|---------|--------|
| StoreKit Testing (.storekit in scheme / plan, SKTestSession) | gap |
| simctl commands tests rely on (status_bar, privacy, push, location, openurl, addmedia, ui, keychain, pbcopy, io, spawn, launch, get_app_container, listapps, erase, clone, diagnose) | gap |
| `swift test` on a package (macOS host only on Apple: n/a for simulators) | n/a |
| simctl diagnose (and a failing run's `simctl_diagnostics`) | demo-* / probe-* failing runs: Apple's layout, x86Sim's counterpart of each file (five files allowlisted: `diagnose-no-source`) |

## Real-world corpus

Open-source projects at pinned commits, fetched into the scratch dir (never vendored), run with their own CI command
lines; formatter outputs (xcpretty, xcbeautify, their JUnit reports) compared too. Xcode 27.2 refuses two of them at
these pins (their deployment targets are below the SDK's 15.0): the comparison then checks the failure path.

| id | project | pin | command | Apple's result |
|----|---------|-----|---------|----------------|
| corpus-nimble | Quick/Nimble | 727f75d91a0f | `build-for-testing test-without-building -configuration Debug -sdk iphonesimulator OTHER_SWIFT_FLAGS=...` (its `./test ios`) | build fails (IPHONEOS_DEPLOYMENT_TARGET 13.0), tests then fail to load: exit 65 |
| corpus-snapshot | pointfreeco/swift-snapshot-testing | 0c6380dd46cd | `xcodebuild test -scheme swift-snapshot-testing-Package` (its `make test-ios`) | 96 tests, 80 passed, 2 failed, 14 expected failures: exit 65 |
| corpus-swiftyjson | SwiftyJSON/SwiftyJSON | 3d2544101a03 | `xcodebuild test -scheme "SwiftyJSON iOS"` | build fails (IPHONEOS_DEPLOYMENT_TARGET 9.0): exit 65 |

## Components: Apple's binary or x86Sim's

What runs the tests is Apple's own code wherever it can run in the phone; x86Sim's code is glue (the device, the
host side Xcode and CoreSimulator do on a Mac, files written off the phone). README.md's map has the evidence per row.

| component | whose | why |
|-----------|-------|-----|
| XCTest, XCTestCore, XCUIAutomation, XCTAutomationSupport, Testing, libXCTestBundleInject | Apple (Xcode.xip) | as is |
| XCTRunner.app (UI test runners) | Apple (Xcode.xip, the SDK setup) | as is |
| xctest agent (logic tests) | Apple (Xcode.xip, `x86sim ctl xcrt setup`) | as is (it was the runtime's /Developer/usr/bin/xctest before) |
| testmanagerd, launchd_sim, accessibility, the app's frameworks | Apple (the simulator runtime) | as is |
| xcresulttool | Apple (Xcode.xip, `x86sim ctl xcrt setup`), run in a phone | retargeted Mach-O (platform load command, install names, one flat import): the suite's reader and `xcrun xcresulttool` |
| xcodebuild's test scheduler, console and result bundle writer | ours (the stand-in, `x86sim test`, core `xctest/`) | Xcode's IDE frameworks link AppKit, DiskArbitration and 65 macOS libraries the iOS runtime lacks: needs a macOS userland in the phone (work item) |
| the IDE session (results, activities, attachments, Swift Testing events) | ours (libsimshim, libsimswt) | testmanagerd's DTX link to the IDE is not played yet (work item: would replace them) |
| xccov | ours (llvm-profdata / llvm-cov) | Xcode's xccov needs DVTFoundation, IDEFoundation, XCTHarness (macOS frameworks) |
| simctl / CoreSimulator, simctl diagnose | glue | host side on a Mac too |
| the build | glue (Swift Build via sweetpad, SwiftPM) | builds what Apple's test tools run |
