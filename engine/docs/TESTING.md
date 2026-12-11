# Testing apps on x86Sim

XCTest and XCUITest runs, and the Accessibility Inspector (inspection, audit, actions). For driving an app as an
agent does (snapshots, `expect`, `batch`), see [AGENT-TOOLS.md](AGENT-TOOLS.md).

## Tests (XCTest, XCUITest)

`x86sim test` runs test bundles on a phone as `xcodebuild test-without-building` does in Apple's simulator, and the
MCP tool `xctest_run` does the same for agents (with `result_bundle`, `test_iterations`, `retry_tests_on_failure`,
`run_tests_until_failure`, `only_test_configuration`, `parallel_testing` / `parallel_workers` / `parallel_clones_only`,
`record_baselines`, `enumerate_tests`, `test_language` / `test_region` and `collect_test_diagnostics`):

```sh
x86sim test qa --xctestrun Products/MyApp_iphonesimulator27.2-arm64.xctestrun   # what build-for-testing wrote
x86sim test qa --xctestrun F.xctestrun --only-testing MyAppTests/LoginTests/testBadPassword --junit junit.xml
x86sim test qa --app MyApp.app                          # unit tests hosted in the app (its PlugIns/*.xctest)
x86sim test qa --test-bundle MyLogicTests.xctest        # logic tests (no host app)
x86sim test qa --ui-test-runner MyAppUITests-Runner.app --app MyApp.app        # XCUITest
x86sim test qa --spm MyPackage                          # a Swift package's tests, built here (x86sim dev test --xctest)
x86sim test qa --xctestrun F.xctestrun --coverage       # code coverage (products built with CLANG_COVERAGE_MAPPING=YES)
x86sim test qa --xctestrun F.xctestrun --result-bundle R.xcresult   # also an Xcode result bundle
```

- **Unit tests hosted in an app**: the app is installed and launched with `libXCTestBundleInject.dylib`, which loads
  the bundle into it, as Xcode does. **Logic tests** run in the `xctest` tool. **UI tests**: the runner and the app
  under test are installed and the runner's `XCUIApplication` launches, queries and taps the app through the
  runtime's `testmanagerd` (the phone's `xctest` feature, on by default, started only when a UI test runs; ~440 MB
  while it runs).
- Each test process gets the `.xctestconfiguration` Xcode would write (selection, target app, environment from the
  `.xctestrun`), without an IDE session. `--only-testing` / `--skip-testing` take Xcode's forms (`Target`,
  `Target/Class`, `Target/Class/test`, Swift Testing's `Target/Suite/test()` and `Target/function()`) and become the
  identifiers Xcode 27.2 sends for them, each test running once. A Swift package's tests are named by test target as
  in Xcode (`CalcKitTests/meanOfNothing()`): SwiftPM builds them into one `<Package>PackageTests` bundle, which
  `--spm` links again once per test target from SwiftPM's objects (and with XCTest, as Xcode links every test
  bundle), so each target runs alone as in Xcode, its selections and skips matched in its own module even when two
  targets have a test of the same name (`tests/apps/XCTestDemo/spm-multi`).
  Results: XCTest's log as it runs (Swift Testing's too), a summary with each failure's `file:line` and message,
  `junit.xml` and `results.json` (per test: passed / failed / skipped / expected_failure, duration, failures) in
  `$X86SIM_SCRATCH/xctest/<phone>-<time>/`; exit status 0 when nothing failed, 1 otherwise. Known issues are
  reported as Xcode 27.2 does: a test whose only issues were expected (`XCTExpectFailure`, Swift Testing's
  `withKnownIssue`) is `expected_failure` ("Expected Failure" in an `.xcresult`, not a failure; junit.xml says so in
  its output), its issues in `expected_failures` (file, line, message, `reason`: the failure reason or the known
  issue's comment, from `libsimswt`), counted in `counts.expected_failures`; a known issue that did not occur
  fails (`Known issue was not recorded`, `Expected failure '...' but none recorded`). Swift Testing's tests
  are named as Xcode names them, by suite path (`Second/Inner/same()`; the same function in two suites is two
  tests), from Swift Testing's own events: `libsimswt` (`host/simswt`, built here on first use against the
  platform's Testing.framework) is inserted into the test process and writes them; without it they come from the
  console lines, which name no suite. Each issue keeps its call stack (`stack` in `results.json`: the frames in the
  test bundle with function and `file:line`, as Xcode shows them), symbolicated here (llvm-symbolizer, a dSYM made
  by dsymutil from a Debug build's objects); a failed `#expect` / `#require` keeps its expression with each
  subexpression's value (`expression`). A test that fails by throwing, or an `XCTExpectFailure` a thrown error
  matched, gets the line it threw from, as Xcode reports it: the stack XCTest captured at the throw.
  A run cut short by a device error (the phone stops answering while the tests run) keeps the results it already
  had, Swift Testing's from its events too: the target fails with the error, is marked `incomplete` in
  `results.json`, and a test that had not ended fails with the error.
- **Attachments and screen recordings**: the tests' XCTest attachments (screenshots, UI hierarchies, their own) go to
  `attachments/<Class>.<test>/` and are listed per test in `results.json`, kept as the `.xctestrun`'s
  `UserAttachmentLifetime` / `SystemAttachmentLifetime` say (Xcode's default, deleteOnSuccess: only a failed test's
  are kept, unless an attachment sets its own `lifetime`). UI tests are screen-recorded test by test,
  as Xcode does (`PreferredScreenCaptureFormat` screenRecording, its default): a failed test keeps its
  `Screen_Recording.mp4` (`SystemAttachmentLifetime` deleteOnSuccess; keepAlways keeps all), `--no-screen-recording`
  turns it off.
- **Parallel testing** (`--parallel-testing`, `--parallel-workers N`; the stand-in's `-parallel-testing-enabled YES`
  and `-parallel-testing-worker-count N`; an `.xctestrun` target's `ParallelizationEnabled`): a target's XCTest
  classes are split over workers (the biggest first, each to the least loaded), each a test process of its own, as
  Xcode's workers; the classes come from the bundle itself. Logic tests' workers run at the same time on the
  device. Tests hosted in an app (one copy per device) and UI tests need a device per worker: Xcode clones the
  simulator ("Clone 1 of iPhone 18 Pro"); here the first worker runs on the device and each other on a clone of it
  from an x86sim pool (`xct-<phone>`: reflink copies of the device, booted for the run and stopped after it, the
  pool's template kept for the next run), named as Xcode's in the console; `--parallel-clones-only` puts every
  worker on a clone, as Xcode does (one boot more; the device itself runs none). Without memory for a clone, the workers
  left run on the device one after another. The results are the target's, on the device, as one run (as Xcode's).
  The console prints each worker's class suites only, as `xcodebuild` does in parallel.
- **Several devices** (`--also-on PHONE`, repeatable; the stand-in's several `-destination`s): the devices test at
  the same time, as Xcode's destinations (at most 4, `--max-concurrent-destinations` /
  `-maximum-concurrent-test-simulator-destinations`; `--serial-destinations` / `-disable-concurrent-destination-testing`
  one after another), and one result bundle holds an action per device, as Xcode's (`xcresulttool` shows each test
  per device; XCTestDemo's on an iPhone and an iPad: Apple's counts). The stand-in prints what `xcodebuild` prints
  then ("Testing on multiple destinations concurrently. ...", "Test suite 'X' started on 'phone - xctest (pid)'",
  "Test case 'C.t()' passed on '...'", "Testing passed / failed on 'phone'").
- **Performance tests** (`measure {}`, `measure(metrics:)`): each metric XCTest measured (`libsimshim` takes them
  where Xcode's IDE session would) is kept with the test (`metrics` in `results.json`: identifier, name, units,
  values, baseline, limits, polarity) and in a result bundle as Xcode keeps it (`xcresulttool get test-results
  metrics`, `hasPerformanceMetrics`; equal to Xcode 27.2's but for the measured values). Baselines work as Xcode's:
  Swift Build copies the project's `xcshareddata/xcbaselines` into the test bundle, and `x86sim test` hands XCTest
  the one for this machine and device (`baselineFileRelativePath` / `baselineFileURL`, as Xcode's harness), which
  then compares and fails a regression. `--record-baselines` is Xcode's "Set Baseline": each metric's average
  into the project's `xcbaselines`, for this machine (its CPU and board, as Xcode's `localComputer`) and the
  device (MCP `xctest_run record_baselines: true`; the stand-in `xcodebuild` with `X86SIM_RECORD_BASELINES=YES`,
  as Xcode has the button but no flag); a baseline recorded on a Mac names that Mac, so it is not this machine's, as in Xcode.
- **Test plan options** Swift Build's `.xctestrun` writer refuses (`codeCoverage` and its targets,
  `testExecutionOrdering`, `testRepetitionMode` / `maximumTestRepetitions`, the attachment lifetimes): the stand-in
  builds with the plan without them and writes what Xcode 27.2 writes (`CodeCoverageBuildableInfos` with
  `IncludeInReport`, `TestExecutionOrdering`, `TestRepetitionPolicy`, the lifetimes); `x86sim test` runs them as Xcode:
  a random order with a seed of the run's, the plan's repetitions, a coverage report of the plan's targets only (the
  Opts plan: the same xccov report as Xcode's); a plan target's Swift Testing `selectedTags` / `skippedTags`
  (the `.xctestrun`'s `OnlyTestingTags` / `SkipTestingTags`, XCTestConfiguration's tag selection: only / all but the
  tagged tests run, XCTest's own bypassed with tags to run, as on Apple's simulator). The plan's targets run in its order, and a configuration's language and
  region are its testables' in the bundle.
- **Test plans**: a scheme's test plan (`.xctestplan`) gives an `.xctestrun` with one set of targets per
  configuration (Swift Build writes it in `build-for-testing`: each configuration's environment, arguments,
  language and region, skipped and selected tests, time limits); `x86sim test` runs every configuration in turn
  (`--only-test-configuration` / `--skip-test-configuration`, the stand-in's `-only-test-configuration` /
  `-skip-test-configuration`) and the result bundle has a run per configuration, its tests' URLs with Xcode's
  `?config=<name>` (equal to Xcode's for a two-configuration plan of XCTestDemo). `-testPlan NAME` builds that plan
  instead of the scheme's default.
- **Repetitions and time limits** (`--test-iterations N`, `--retry-tests-on-failure`, `--run-tests-until-failure`,
  `--test-timeouts-enabled YES`, `--default-test-execution-time-allowance S`, `--maximum-test-execution-time-allowance
  S`; the `xcodebuild` stand-in passes its options of those names): XCTest repeats the tests in the test process as
  Xcode 27.2 asks it to (the same repetition policy and limits in its configuration). Each run is kept
  (`iterations` in `results.json`, "Repetition N" / "First Run", "Retry N" in a result bundle), and the test's result
  is Xcode's: with retries its last run's, otherwise failed when any run failed. With
  `--test-repetition-relaunch` (`-test-repetition-relaunch-enabled YES`) each repetition is a new test process, as
  Xcode relaunches it: fixed iterations N processes, until-failure until one fails, retries every test again while
  one fails (Xcode's bundles of the three: equal).
- **Code coverage** (`--coverage`, MCP `xctest_run coverage: true`, `xcodebuild -enableCodeCoverage YES` or a scheme
  with "Gather coverage"): each test process and the app a UI test drives write LLVM profiles (`LLVM_PROFILE_FILE`, as
  Xcode sets it), merged into `coverage/Coverage.profdata` and reported per product and file as `xccov view --report`
  does (`coverage/report.txt`, `coverage.json`, `lcov.info`, "coverage" in `results.json`). The products need coverage
  instrumentation (`CLANG_COVERAGE_MAPPING=YES`, what the `xcodebuild` stand-in passes; `--spm` builds them so).
  XCTestDemo's line counts equal Xcode 27.2's, whole run and a two-test selection.
- **Result bundles** (`--result-bundle R.xcresult`, `xcodebuild -resultBundlePath`): an `.xcresult` in Xcode 27.2's
  format (core `xctest/bundle.rs`, written on Linux), so `xcresulttool get test-results summary / tests /
  test-details`, `export attachments`, `xccov view --report` and the CI tools built on them read it as one Xcode made:
  results, failures with `file:line`, their call stacks and `#expect` values, skips, expected failures, attachments
  and screen recordings, code coverage down to functions and line ranges, Swift Testing's suites and each argument of
  a parameterized test, UI tests' activity trees (UI snapshots, waits, taps) with their attachments, the frames
  Xcode names in the UI test runner, and the action log Xcode writes (`get log --type action`: each test process,
  its suites and test cases, XCTest's and Swift Testing's, with their own output, summary, failures, skips, known
  issues and Xcode's "N tests total, P passed, ..." lines; each install and launch with its environment; the
  coverage report's steps), and the diagnostics in Xcode's layout (`export diagnostics`: per test target its
  output, the UI tests' app's output, `StandardOutputAndStandardError-<bundle id>.txt`, and XCTest's debug log as
  the session log, which XCTest would otherwise print among the test output). `tests/xcresult/check.py` compares
  bundles with Apple's on the comparison Mac: test-details, the legacy issue summaries, frames, activities, the
  action log and the diagnostics' files. **Reading them on Linux**: `x86sim xcresulttool ARGS` (and the dev
  toolchain's `xcrun xcresulttool`) is Apple's own xcresulttool, taken from the same Xcode.xip by `x86sim dev setup
  sdk --xip` and run in a booted device: its output is the Mac's, byte for byte (`x86sim dev status` says when it is
  missing or from another Xcode than the SDK).
  The `xcodebuild` stand-in writes the bundle at `-resultBundlePath` (without it, where Xcode does:
  `<derived data>/Logs/Test/Test-<Scheme>-<time>.xcresult`), prints what `xcodebuild` prints (its "Command line
  invocation:", the repetition options' notes, the test processes' output, "Test session results, code coverage, and
  logs:", "Failing tests:" as Xcode names them, `** TEST [EXECUTE ]SUCCEEDED / FAILED **`, which CI log parsers read,
  each on Xcode's stream: a failing run's "Failing tests:" and verdict on stderr after xcodebuild's
  `IDETestOperationsObserverDebug` lines, a passing run's verdict on stdout, as `xcodebuild ... | xcpretty` sees them;
  a parallel run's workers' lines after "Testing started", as Xcode prints them; the stand-in runs
  `x86sim test`'s engine in its own process for that; a build, in `build`, `build-for-testing` and `test`, prints Xcode's log of it,
  task by task, with the compiler's diagnostics as Swift prints them, and a failed test build ends with Xcode's
  "Testing failed:" and "The following build commands failed:") and puts `x86sim test`'s own output next to the bundle
  (`<bundle>.x86sim/`). Its `test` also puts the build in it, as Xcode does: the build log (`xcresulttool get log
  --type build`: one section per Swift Build task that ran, with Xcode's titles, commands and times, read from the
  build's `XCBuildData`), its errors and warnings (`get build-results`, with the issue types of the compilers'
  serialized diagnostics: Swift's diagnostic groups, clang's categories), and when the build fails, a bundle with the
  errors and "Testing cancelled because the build failed.".
- **`build-for-testing` writes Xcode's `.xctestrun` files**: `<Scheme>_<sdk><version>-<arch>.xctestrun` (format 1)
  for a scheme without test plans, one `<Scheme>_<Plan>_...` (format 2) per test plan of the scheme (with `-testPlan`,
  that plan's), with Xcode's keys (every product, the bundle identifiers and process names for crash reports, Xcode's
  environment, the runtime's Main Thread Checker, which `x86sim test` inserts as Xcode does), and the derived data's
  `info.plist`; `test-without-building -scheme` picks the plan's (`tests/xctest-parity`: equal to Xcode's but for the
  machine's paths). `TEST_RUNNER_<NAME>` variables in xcodebuild's environment reach the test process as `<NAME>`.
- **Xcode's own refusals and actions**, from the `xcodebuild` stand-in as Xcode 27.2 has them:
  `build-for-testing test-without-building` on one command line is the build as its own action (its bundle line,
  its verdict), then the run into the same bundle, which goes ahead after a failed build; a destination no device
  matches and a `-testPlan` the scheme does not have are refused with Xcode's errors (exit 70 / 64) and the bundle
  of a run that failed to start; test actions fail on a deployment target below the SDK's minimum as Xcode does
  (`XCODEBUILD_STRICT=0` retries with the minimum instead); a test plan that does not set `codeCoverage` collects
  coverage; `Build settings from command line:` lists the build settings given.
- **The app a UI test drives** gets the environment Xcode launches it with (its products for dyld, the runtime's
  Main Thread Checker and RPAC, Xcode's logging and diagnostics settings), and the action log shows it.
- **Where the bundles come from**, built on Linux:
  - a Swift package: `x86sim dev test --xctest` / `x86sim test --spm`, which build its tests (`swift build
    --build-tests` for the device's simulator) with the `x86sim dev` toolchain and run them;
  - an Xcode project or workspace: the dev toolchain's `xcodebuild` stand-in on Apple's Swift Build
    (`xcodebuild` in x86Sim's dev bin dir, `x86sim tool xcodebuild`, after `x86sim dev setup swiftbuild`). `xcodebuild
    build-for-testing` writes the products and the `.xctestrun`, and `xcodebuild test` goes on to run them on an
    x86Sim device through `x86sim test` (the destination's `name=`, or `$XCODEBUILD_PHONE`, names the device). Unit
    test targets (XCTest and Swift Testing) and UI-test targets build, for iOS, tvOS, watchOS and visionOS: Swift
    Build makes each `<Target>-Runner.app` from Xcode's XCTRunner.app, which the SDK keeps from Xcode.xip (an SDK built
    before that has none: rebuild it with `x86sim dev setup sdk --xip`). A project without shared schemes gets
    generated schemes that leave its test target out: share the scheme. A fastlane lane's `scan` runs the same way
    (`tests/dev/xcode_e2e.py`). `tests/apps/XCTestDemo/run.sh <phone> --linux` builds the fixture that way.
  - Bundles Xcode itself built also run: copy `xcodebuild build-for-testing`'s `Build/Products` directory with the
    `.xctestrun`. That is what the XCTestDemo fixture checks on purpose
    (`tests/apps/XCTestDemo/build.sh` runs `xcodebuild` on the comparison Mac, so that the test is of bundles made by
    Xcode, not of our build).
- **XCTest's frameworks** (`XCTest.framework`, `XCTestCore`, `XCUIAutomation`, `libXCTestBundleInject.dylib`) are
  Xcode's, not the runtime's: `x86sim test` takes them from the Darwin SDK `x86sim dev setup sdk --xip Xcode.xip` builds
  on Linux (Xcode.xip from developer.apple.com, a free Apple ID; Apple publishes no XCTest download without one),
  `sdks/<Platform>.platform` (`x86sim test fetch-platform` copies them there) or `--platform DIR`.
- **Every platform**: `tests/apps/XCTestDemo` builds for iOS, tvOS, watchOS and visionOS (`X86SIM_PLATFORM=tvos
  tests/apps/XCTestDemo/build.sh`; `run.sh <phone>` picks the phone's). Its unit, logic and UI tests give Apple's
  results on iPhone, iPad, Apple TV, Apple Watch and Vision Pro.

`tests/apps/XCTestDemo/run.sh <phone>` runs the fixture (hosted unit tests, logic tests, UI tests, each with a
deliberate failure) and checks every result against Apple's simulator; `tests/apps/XCTestDemo/spm-multi/check.sh
<phone>` does the same for a Swift package with four test targets (selections, skips, known issues, values).
`tests/xctest-parity` compares everything at once with Apple's own outputs, field by field: xcodebuild's console
and exit status, the products, every view of the result bundle, CI formatters' output (README.md, INVENTORY.md).

### Several devices at once (shards)

x86Sim's own, not Xcode's (Xcode spreads a run over clones of one device: `--parallel-testing`, kept as Xcode does
it). `--shards N` spreads one run over N devices that already run: the pool's (`x86sim pool up`, leased for the run and
given back after it; `--shard-pool NAME` for a pool other than `pool`) or, with `--shard-on PHONE` (repeatable),
running devices you name. No clone boots.

```sh
x86sim pool up 3
x86sim test --xctestrun F.xctestrun --shards 3 --out ci/tests --junit junit.xml
x86sim test --spm MyPackage --shard-on qa1 --shard-on qa2 --shard-recover 1 --shard-rerun-failed 2
```

- The tests are listed once (`--enumerate-tests` on the first device). Whole classes (`--shard-by class`, the
  default; Swift Testing: top-level suites and free functions) or whole test targets (`--shard-by target`) are dealt
  to the devices, the largest first, to even out the tests per device.
- Each device runs its share as its own `x86sim test` (`--only-testing` of its classes, the run's other options as
  given), all at once. Its console and results are in `<out>/shard-<k>/`.
- A share whose device stopped, that gave no result, or that ran past `--shard-timeout` (default `--timeout` + 300 s)
  is an infrastructure failure, not failed tests. With `--shard-recover N` it runs again, up to N times, on a fresh
  device (the pool's next one; a named device is restarted). Each retry is printed as an infrastructure retry and
  listed in `shards.json`. Without it, or when the retries run out, the share could not run: its tests are listed as
  not run and the exit status is 1.
- `--shard-rerun-failed N`: failed tests run again on their own, up to N times. A test that passes then is flaky: it
  counts as passed in the merged result (`"flaky": true`, its first failure in `flaky_failures`) and is listed under
  `flaky` in `shards.json`.
- One merged result in `<out>`: `results.json` and `junit.xml` as a single run's, `--json`, `--junit` and
  `--result-bundle` of it, and `shards.json` (the plan, devices, every attempt, infrastructure retries, tests not run,
  reruns, flaky tests). Default `<out>`: `$X86SIM_SCRATCH/xctest/shards-<time>/`.
- Exit status: 0 every test passed (flaky ones too), 1 a test failed or a share could not run, 2 nothing ran.
- The plan, the retries and the merge are tested without a phone: `cargo test -p x86sim-core xctest::shard`.

### Captures on failure

`--capture-on-failure DIR` (x86Sim's own; nothing of it goes into the result bundle, `results.json` or the console
lines Xcode prints) keeps the device's last 12 s of screen in memory while the tests run and, for each failed XCTest
test, writes `DIR/<Class>.<test>/` (another device's capture of the same test: `-<device>` added):

| File | What |
|------|------|
| `screen.png` | the screen when the test failed, upright |
| `video.mp4` | its last seconds (8 frames a second, half size; JPEG frames in `video.frames/` without ffmpeg) |
| `ax.txt`, `ax.json` | the accessibility snapshot (as `x86sim snapshot`) |
| `app.log` | the app's crash report and os_log (as `x86sim logs --app`): the app a UI test drives, or the tests' host app |
| `state.json` | the device (model, OS, state, memory) and the app's state (running, pid, last exit) |
| `test.log` | the test process's output up to the failure |
| `capture.json`, `summary.md`, `index.html` | what is there, the failure message, what could not be captured and why |

A capture starts at the test's first failure line, while a UI test's app is still on screen (XCUITest closes it
before the test ends); a failure without one (a crash) is captured at the test's end, and a test that ends not
failed (a retry passed) has its capture removed. `DIR/index.html` and `DIR/summary.md` list the captures. With
`--shards`, every device writes into the same `DIR`.
Swift Testing's failures are not captured yet (they end after XCTest's run, from its event file).

The same bundle at any time, from a test driver or by hand:

```sh
x86sim capture qa ring start              # keep qa's last 12 s of screen (--secs, --fps; ends after 1 h or at stop)
x86sim capture qa --app com.example.MyApp --label "login hangs" --out bug-123
x86sim capture qa ring dump last.mp4      # only the video
x86sim capture qa ring stop
```

The MCP tool `sim_capture` does the same (`action`: capture, ring_start, ring_stop, ring_status). The frame keeper
reads the screen only when it changes, at most 8 times a second, and keeps about 1 MB a second of screen. `tests/ax/capture_e2e.py --phone NAME` checks `sim_capture` through MCP on a running phone.

### Differences from Xcode

What still differs from Xcode 27.2 on a Mac, measured with the fixtures above (none of it changes a test's result):

- **Result stream (`-resultStreamPath`).** Xcode appends each event to the file as it happens; `x86sim test` writes
  the same events, in Xcode's order, from the result bundle once the run ends, so a tool that follows the file sees
  them all at the end. Its lines differ where the action log does (the host record, the launch's environment and
  notes, coverage's tools). Xcode gets the tests' start / end / issue events from the test process in batches, so
  where they fall among the log's events is timing (Apple's own runs differ by platform); `x86sim test` places them
  as Xcode 27.2 does for the fixtures on iOS (a failed test's end after the next test's first line, a suite of
  sub-millisecond tests' events together).

- **IDE session (default; `X86SIM_XCTEST_IDE=0` turns it off).** Xcode hands the test process its configuration
  over its IDE session with the phone's `testmanagerd`, and builds the result bundle from what XCTest sends it there.
  `x86sim test` does the same: `host/ideagent` (Apple's DTX and XCTest classes, run in the
  phone) opens the session with Xcode 27.2's capabilities, hands over Xcode's configuration (`reportResultsToIDE`,
  the IDE's capabilities, `testApplicationDependencies`), authorizes the runner, and records every message; a
  test's activities, attachments (Swift Testing's too), metrics and issue details come from those messages, and the
  apps `XCUIApplication` asks the IDE to launch, or to open a URL in (`open(_:)`: as Xcode, the app is launched again
  with its launch arguments and environment and the URL as the launch's payload), are launched by `x86sim test`. It needs Darling's long `AF_UNIX`
  path fix (testmanagerd's socket); when no session opens, `x86sim test` says so once and runs without one. Then it
  writes the `.xctestconfiguration` file `xcodebuild test-without-building` would read, with the fields Xcode 27.2 sets there (UI tests on the main thread,
  the `.xctestrun`'s attachment lifetimes, the scheme's products for symbolication and crash reports, the apps'
  bundle infos, the test time allowance, Swift Testing's interop mode: `limited` for a test plan's target), less
  what needs the session (its identifier, `reportResultsToIDE`, the capabilities, `testApplicationDependencies`:
  with it, `XCUIApplication` asks Xcode to launch the app); its results then have no activities, attachments or
  metrics (XCTest sends those only to an IDE).
- **Screen recordings** are made by x86Sim from the device's frame ring (`x86sim io recordVideo`, 30 fps), not by
  Xcode; the runner is told so (`-DisableDiagnosticScreenshots YES`), and XCTest then records the UI snapshot Xcode's
  run has instead of screenshots.
- **Result bundles**: tests, attachments and targets carry the times they really ran (`started` in `results.json`,
  from `libsimshim` and `libsimswt`). The build action is "not requested" in `test-without-building`; after the
  `xcodebuild` stand-in's `test` it is the build's. Its build log and the build's console are made the way Xcode
  makes them, from Swift Build's own build events (sweetpad runs Swift Build's `swbuild`, which reports every task,
  its output, diagnostics and metrics; `x86sim tool swbuild-events` keeps them): the same tasks with their titles,
  targets, command lines, output (the compiler's whole output, the failed frontend command with it), notes,
  diagnostics, locations, TaskMetrics attachments and results, nested as Xcode nests them, and the failed commands in
  the order they failed. What differs is what Swift Build on Linux does differently, not how it is reported:
  - each task's command lines are the ones Swift Build on Linux ran (the Linux toolchain's `swiftc` and `clang` with
    the Darwin SDK's resource directory, `ld64.lld`, sweetpad's `derq` and `codesign`), and the build description's
    tool queries name those tools; the failed frontend command at the end of a compiler's output is the Linux
    toolchain's; the linker is LLVM's `ld.lld`, which Swift Build asks for its version with `-v`
    after `-version_details` (ld64's own JSON answer) fails: "Discovering version info for ld.lld" twice where Xcode
    has "… for ld" once. Answering as ld64 would make Swift Build plan its links for ld64;
  - a module's Swift files are split into as many batch compile jobs as the machine has cores (`swiftc -j8` on the
    Mac the parity goldens come from, the host's count here), so which files share a "Compiling A.swift, B.swift"
    task, and its "Discovering Swift tasks after …" step, follows the machine (Xcode on a Mac with this host's cores
    groups them as here); Swift Build on Linux takes no setting for it;
  - no "Build stat cache" step (`ClangStatCache`): Swift Build plans it only when clang has Apple's `vfsstatcache`
    feature (`-ivfsstatcache`), which swift.org's clang does not have;
  - the simulated entitlements (the app's, a UI-test runner's) name no team: Xcode prefixes the identifiers with the
    team of the Mac's signed-in account ("ABCDE12345.com.example.App") even without a `DEVELOPMENT_TEAM`;
  - a failed build stops at its first failed task (as Xcode's does, continueBuildingAfterErrors off; Xcode's "Continue
    building after errors", `-IDEBuildingContinueBuildingAfterErrors=YES`, builds on), so which other tasks finished
    first is timing: XCTestDemo's broken `App.swift` fails in 0.2 s here and in 2.6–8.6 s on a Mac (four Apple runs:
    its type checker's error comes last; nothing starts after it), long enough there for the independent logic-test
    target to compile, link and sign. So after that failed build, `build-for-testing test-without-building` runs the
    logic tests on a Mac, while here the logic-test bundle has no executable and its runner ends before connecting
    (the test results, the bundle's test action and its diagnostics differ, the build's own record does not).
  The run destination's host record describes
  the Linux machine (the environment reads `XCTestDemo`, not `XCTestDemo · Built with macOS …`). In the action log,
  "Launch actions" and "Generating coverage report" have Xcode's steps and notes but two: x86sim test launches
  the test processes running, so there is no "Launching suspended …" / "Resumed target process." (and llvm-profdata
  shows its own version, not Apple's; Xcode's note that it could not load the coverage tools of the Metal toolchain
  installed beside it, which has no libLTO.dylib, is a Mac's own), and a Swift Testing test's summary is its own last line
  (Xcode's, as Swift Testing runs tests in parallel, is often another test's). How often a UI test's "Waiting …" activity re-checks before it times out
  depends on timing, so a slow host can record a different count than Apple's.
- **Durations**: a test's time is how long it ran here. One thing shows in a result bundle: a test's first failure
  takes about 1.6 s on a Mac (Xcode 27.2's first issue in a test process; a few ms here), so xcresulttool's "Longest
  Test Runs" insight, which reports runs more than three standard deviations above the mean, names that run on a Mac
  and none here.
- **Call stacks** of issues in a result bundle: the test's own frames (function, `file:line`) are Xcode's; below them
  the stack has more frames here than on a Mac (x86Sim's thread start and libsimshim's XCTest hooks are among them),
  and every frame's address is this run's.
- **Test output**: the test processes get Xcode's environment (`NSUnbufferedIO`, `OS_ACTIVITY_DT_MODE`, the
  `RUN_DESTINATION_DEVICE_*` variables, …; not `XCTestSessionIdentifier`, which makes XCTest wait for Xcode), so
  `print` lands among XCTest's lines and NSLog / `os_log` / `Logger` lines (not debug ones) are in the output as with
  Xcode, logic tests too. Thread ids in those lines are the process id. Where the environment differs from Xcode's
  launch: the dyld variables (`DYLD_INSERT_LIBRARIES` starts with x86Sim's own libraries, the framework and library
  paths add the platform's private frameworks), `XCTestBundlePath` and `XCTestConfigurationFilePath` name the
  bundle and the configuration file x86sim test wrote (Xcode's are relative / empty: its IDE session has them), and
  `XCTestSessionIdentifier` / `XCTestBundleInjectPath` are not set.
- **Diagnostics** (`--collect-test-diagnostics on-failure|never`, the stand-in's `-collect-test-diagnostics`):
  each target's `scheduling.log` (its test processes, as Xcode's), the device's `testmanagerd.log`, and on a failure
  (Xcode's default) a `simctl_diagnostics` folder with Apple's `simctl diagnose` layout, each file x86Sim's own
  counterpart: per device `device.plist`, `system.logarchive` (its logd stores and uuidtext, an `Info.plist` from its
  timesync boot records; Apple's `log show --archive` reads it), `launchd_state.log` (the runtime's `launchctl
  dumpstate`), `io_enumerate.log`, `hostLaunchd_state.log` (the Linux process running its `launchd_sim`),
  `launchd_bootstrap.plist` and `logs`; then the host's and x86Sim's versions, the device set, `simctl list`, the
  runtimes and which one each SDK's builds run on, x86Sim's device service log as `CoreSimulator.log`, and the devices' crash reports as `DiagnosticReports`
  (Apple's are every report the Mac kept). `never` leaves it out. x86Sim has nothing to gather for five of Apple's
  files: `SharedWebCredentialsState.txt` and `lsaw.csstoredump` (CoreSimulator asks the device's `swcd` and `lsd` for
  them through host-side SPI; the runtime has no tool that writes them), `dyld_cache_logs` (no simulator dyld cache is
  built), `simdiskimaged.log` (no runtime disk images) and `Simulator.log` (Simulator.app's own log).
- **Derived data**: the build leaves Xcode's folders (`Build/`, `CompilationCache.noindex`, `ModuleCache.noindex`,
  `SDKExplicitPrecompiledModules`, `Logs/Build|Launch|Localization|Package|Test`, `info.plist`), not four of
  Xcode's own files: the build's `Logs/Build/<UUID>.xcactivitylog` with its `LogStoreManifest.plist` (Swift Build on
  Linux writes no activity log; the result bundle has the build log), `Index.noindex` (no index store while
  building), `SDKStatCaches.noindex` (no "Build stat cache" step) and `TestResults/metadata.db` (Xcode's own test
  results database).
- **The device's model UTI** (`modelUTI` in the run destination's device record): Xcode looks the model code up in
  macOS's type declarations (`com.apple.iphone-18-pro-1`); neither the runtime (it declares the iPhone Duo's only) nor
  Xcode.xip has them, so it is empty here.
- **Listing the tests** (`--enumerate-tests`, the stand-in's `-enumerate-tests` with `-test-enumeration-style`,
  `-format` and `-output-path`): every XCTest test of each selected target, the others "(disabled)", as Xcode 27.2
  lists them (text and JSON, hierarchical and flat: equal to Xcode's for XCTestDemo); nothing runs, and the result
  bundle is Xcode's for it (no tests, no action log). Swift Testing's tests are listed too (libsimswt asks Testing's own
  tools entry point, `listTests`): suites as classes, nested suites, free functions; spm-multi's listing and a mixed
  selection equal Xcode's.
- **A test process that ends before any test runs** (a host app that crashes at launch): as Xcode, the target has
  one failed "System Failures" test ("XCTestDemo (60721) encountered an error": "The test runner crashed before
  establishing connection: XCTestDemo"), xcodebuild's "Testing failed:" block, no relaunch (console and xcresulttool's
  tree equal to Xcode's; Xcode also attaches the crash report).
- **Language and region** (`--test-language L`, `--test-region R`; the stand-in's `-testLanguage` / `-testRegion`
  with a scheme): the test process gets Xcode's `-AppleLanguages (L)`, `-AppleTextDirection` and `-AppleLocale`
  arguments, and so does the app a UI test launches (XCTestConfiguration's `targetApplicationArguments`, as Xcode);
  Xcode 27.2 applies them to a scheme's run only, not to an `-xctestrun` given on the command line.
- **A crashing test**: as Xcode, the test fails ("Crash: <process> at …"), "Restarting after unexpected exit, crash,
  or test timeout; summary will include totals from previous launches." and a new test process runs the tests
  that had not run (libsimshim lists the ones XCTest planned); the bundle has every launch's results, the action log
  the last process, as Xcode's. The failure names the frame Xcode names ("Crash: xctest at static xctest.main()",
  "Crash: XCTestDemo at +[XCTFailableInvocation invokeStandardConventionInvocation:completion:]": the main
  executable's, else the first outside the runtime, the app and the test bundle), and the crash report is attached
  to it ("Crash Log ….ips", from the translator's stack dump: images, offsets, symbols). The runtime's shared cache
  has no local symbols here: its frames are named by its exports only (some unnamed, a few by the export before them). A test past its execution time allowance (`-test-timeouts-enabled
  YES`; XCTest notices it, "exceeded execution time allowance of 1 minute") is handled the same way: the process is
  ended, the test fails ("Test exceeded execution time allowance of 1 minute") and the rest run in a new process, as
  Xcode, with its spindump on the failure ("<date>-Spindump_0_<UUID>.txt": the translator's sampler on the process for
  2 s before it ends; a test asleep has no samples, as Xcode's then reads "No samples").
- **Selection**: `x86sim test` takes a bare `--only-testing Class` / `--skip-testing Class` (no target) for that
  class in every target. The `xcodebuild` stand-in follows Xcode: an `-only-testing` whose first part is no test
  target is refused ("Tests in the target “X” can’t be run because “X” isn’t a member of the specified test plan or
  scheme.", exit 70, a result bundle equal to Xcode's: the action failed to start), a `-skip-testing` of no target
  skips nothing.
- **Destinations** (the stand-in): the x86Sim devices are its simulators (x86Sim has no Mac destination: Xcode's
  "Destinations incompatible with the scheme" section, which lists the Mac itself, is not printed). `-showdestinations` lists them as Xcode lists
  simulators (`{ platform:iOS Simulator, arch:arm64, id:<UDID>, OS:27.2, name:<name> }`, after the placeholders);
  `-destination` matches `platform=`, `OS=` (or latest), `id=` (the UDID result bundles give the device) and `name=` (a
  device's name, else its model: Apple's simulators are named after theirs), a running device first; one that is off
  is booted, as Xcode boots a simulator; none matching is Xcode's "Unable to find a device matching the provided
  destination specifier" (exit 70).
- **`xcodebuild test` in a package's directory** (the stand-in; `-scheme <Package>`): Xcode's "Resolve Package
  Graph" / "Resolved source packages:" lines, then `x86sim test --spm` with the same options (`build-for-testing`:
  the build alone, `x86sim test --spm DIR --build-only`). For `test`, SwiftPM's output is on stdout where Xcode prints
  its build log (its own lines, not Xcode's); a failed build ends as Xcode's ("Testing failed:", each error, "Testing
  cancelled because the build failed.", `** TEST FAILED **`) with Xcode's bundle for it (the action "Testing workspace
  <Package> with scheme <Package>", the errors as Swift Compiler Errors).
- **Swift packages**: SwiftPM builds one `<Package>PackageTests` bundle; `x86sim test --spm` relinks it once per test
  target (as Xcode's bundles are). If that relink fails it runs the one bundle and says so; Swift Testing selections
  and skips then match no test target (XCTest ones still work).
- **Code coverage** comes from LLVM's tools (`llvm-profdata`, `llvm-cov`), not `xccov`'s own; the counts are the same.
- **Sanitizers** (the stand-in's `-enableUndefinedBehaviorSanitizer YES`): as on a Mac, with the Darwin SDK's own
  runtime (`libclang_rt.ubsan_<platform>sim_dynamic.dylib`, linked, copied into the products and inserted into the
  test process; Swift Build finds it through a clang whose resource directory has the SDK's `lib/darwin`); a C probe's
  signed overflow and out-of-bounds index are reported with file:line under x86Sim. Address and Thread Sanitizer
  build and their runtime starts, but their shadow memory does not map under x86Sim's translator yet:
  `-enableAddressSanitizer` / `-enableThreadSanitizer` are refused with that reason.
- **Darwin SDKs built before XCTRunner.app was kept** (and before the `-rpath=$ORIGIN` fix) can't build UI-test targets
  or visionOS package tests: rebuild with `x86sim dev setup sdk --xip Xcode.xip`.

## Accessibility Inspector

What Xcode's Accessibility Inspector does, for any app on a phone:

- **Inspection.** In the browser viewer (`x86sim serve`) and the launcher's phone page, *Inspect* outlines the element
  under the mouse; a click shows its properties: label, value, hint, traits, identifier, frame, activation point,
  actions and custom actions, custom rotors, input labels, language, whether it responds to user interaction, its
  class, view and view controller, the accessibility hierarchy above it, and its text's font, color and whether it is
  cut off. `x86sim ax-inspect [TARGET | X Y]` (MCP `ax_inspect`) prints the same.
- **Audit.** `x86sim ax-audit [PHONE]` (MCP `ax_audit`, the viewer's and the launcher's *Run audit*) checks the app in
  front: controls and images without a label, labels that are file names, SF Symbol names or identifiers, touch
  targets under 44 x 44 pt (60 on Vision Pro), text contrast under WCAG 4.5:1 (3:1 for large text: the app's text
  color against the background sampled from the screen), text cut off, Dynamic Type (`--dynamic-type`: the screen
  again at the largest accessibility text size, which is set for the check and put back), duplicate labels, controls
  and tap targets VoiceOver cannot reach, and views that take taps without the button trait. Each finding has a
  severity, the element's ref and frame and a fix; `--json` for tools.
- **Actions.** `x86sim ax-action NAME [TARGET]` (MCP `ax_action`, the inspector's buttons) does what VoiceOver does:
  activate, increment, decrement, scroll (`--dir`), escape, magic tap, and custom actions by name. They need no
  point on the screen, which helps on Apple TV and Vision Pro.

```sh
x86sim ax-audit qa                       # the app in front on phone qa
x86sim --phone qa ax-audit --dynamic-type --json
x86sim --phone qa ax-inspect "Message from Anna"
x86sim --phone qa ax-action custom "Message from Anna" --name Reply
```

`tests/apps/x86a11ybad` is a screen that breaks each rule on purpose. The data comes from simax's full tree
([docs/protocols/SIMAX.md](protocols/SIMAX.md)). Font, color and truncation are read from UIKit labels; for
SwiftUI text the contrast comes from the pixels alone, and clipping is not seen.

Per platform: Apple TV and Apple Watch get no touch-target check (the focus engine, the watch's own sizes), Vision
Pro checks 60 pt and no contrast (a window's place in the room is not known), and its frames are each window's own
points, so the viewer's inspector lists the elements instead of outlining them on the screen.

## Test setup: environment, screen compare, saved devices

These start a test run from a known device and check what its screen shows. In CI they work with the GitHub Action
([CI.md](CI.md)).

### One command for the device's environment

`x86sim env` sets appearance, text size, contrast and motion, language and region, time zone, status bar, location,
permissions and the keychain in one go. Each setting runs the command that already sets it (`ui`, `locale`,
`timezone`, `status_bar`, `location`, `privacy`, `keychain`), so the results are the same.

```sh
x86sim env QA --appearance dark --content-size large --language fr-CA,en --locale fr_CA --timezone Europe/Paris \
  --status-bar time=9:41,batteryLevel=100,batteryState=charged --location 48.8584,2.2945 \
  --grant photos=com.example.app --keychain-reset
x86sim env QA --file test-env.toml --restart      # the same keys in a file (JSON or TOML)
x86sim env QA show                                # what the device has now
```

```toml
appearance = "dark"
content_size = "large"
languages = ["fr-CA", "en"]
locale = "fr_CA"
timezone = "Europe/Paris"
keychain_reset = true
location = [48.8584, 2.2945]
[status_bar]
time = "9:41"
batteryLevel = 100
[[privacy]]
action = "grant"
service = "photos"
bundle_id = "com.example.app"
```

- On a device that is off, appearance, text size, language, time zone and the keychain are written for its next boot.
  The status bar, location and permissions need it running; they are reported as failed (exit 1), the rest still run.
- The time zone applies at the next boot, the language at each app's next start. `--restart` restarts a running device
  at the end when one of them changed.
- The clock cannot be set, as with Apple's `simctl`. `--status-bar time=9:41` changes only the time the bar shows.
- `--dry-run` lists the commands. MCP: `sim_env`.

### Compare the screen with a baseline

`x86sim compare` checks the screen (or a PNG) against a baseline PNG.

```sh
x86sim compare QA baselines/home.png --record-missing          # first run: saves the screen as the baseline
x86sim compare QA baselines/home.png --tolerance 8 --threshold 0.1% \
  --mask 0,0,804,110 --mask-element "Last updated" --diff out/home-diff.png
```

- A pixel has changed when R, G or B differs by more than `--tolerance` (0-255, default 8). The check passes when
  the changed pixels are at most `--threshold`: a percentage of the pixels compared (default `0.1%`) or a count.
- Masks are left out: `--mask X,Y,W,H` in the baseline's pixels, and `--mask-element TARGET` for an element on the
  screen now (`@e3`, `id:...`, its text). Fix the status bar's clock with `x86sim env --status-bar time=9:41`, or mask
  the bar with a rectangle: the home screen does not list it as elements.
- `--diff` writes the baseline in grey, changed pixels in red and masked areas in blue.
- The screen is taken upright at full size. Make baselines with `--record-missing` on the same model and fidelity: a
  different size fails with the reason.
- `--image SHOT.png` compares a file instead of the screen (no device needed unless you mask elements).
- Exit 0: pass. 1: fail. 2: an error, such as a missing baseline. MCP: `screen_compare`.

### Saved devices

A saved state keeps a device's apps, data and settings under a name, so later devices start from it. It is a copy of
the device folder made while the device is off, in `var/saved/`. On btrfs or XFS the copy is a reflink: it uses no
extra disk until the files change. On other file systems each save and each device made from it is a full copy
(`saved list --sizes` shows the size).

```sh
x86sim stop QA && x86sim saved save QA logged-in       # keep QA's state as "logged-in"
x86sim saved list
x86sim saved restore logged-in QA2                     # a new device QA2 from it (its own paths and UDID)
x86sim saved restore logged-in QA2 --replace           # QA2 back to the saved state (QA2 off)
x86sim pool up 3 --from logged-in --pool ui            # a pool whose devices are copies of it
x86sim test --from-saved logged-in --xctestrun App.xctestrun   # a fresh device for this run, deleted after
x86sim saved delete logged-in
```

- Save a device after it has reached its home screen once: devices made from it skip the first boot's work.
- `test --from-saved` makes a device, boots it, runs `x86sim test` with the other arguments, then stops and deletes
  it (`--keep-device` keeps it). The exit status is the tests'.
- `pool up --from` makes the pool's template from the saved state and takes its model. A pool made from one state
  is not switched to another: `pool down --delete` first.
- MCP: `sim_saved` (save, list, delete, restore).

## The dev toolchain's offline tests

These check `x86sim dev` itself on a Linux host with no Apple account, no iPhone, no Mac and no Flutter SDK. Each
runs in a private HOME under `/var/tmp` (`X86SIM_TEST_TMP`), refuses a home that resolves into the real one, and fails
if any of the user's dev installs changed (the SDK bundle, `~/.local/bin`, the dev toolchain's data). Expected exit
codes, step lines, request sequences and trees are in `tests/dev/fixtures/<name>/expect.json`; `--record` rewrites
them from a run (review the diff). The shared pieces are in `tests/dev/devrig.py`.

- `tests/dev/ship_e2e.py` (about 1 minute): `x86sim dev ship` on `tests/dev/samples/ship/ShipProbe` with the TEST
  identity (offline App Store validation, `--xcarchive`, `--device TEAMID`, `--upload`), the API steps on their own
  (identity, provision-dev + sign-dev, publish, upload refusals), and `x86sim dev ship-mac` on MacProbe (Developer ID
  from a self-made certificate, ad hoc, `--notarize` accepted and rejected, `provision`). App Store Connect is
  `tests/dev/fake_asc.py` (certificates from CSRs, CMS-signed profiles, every ES256 token checked, a request log);
  notarization is the rcodesign wrapper in `tests/dev/fixtures/ship` (logged, never sent). Checks `rcodesign verify`
  of every signed executable. App Shortcuts need Xcode's SiriSSUKitModel (`--ssu DIR`, or the one `x86sim dev setup
  sdk` keeps); without it ShipProbe ships its App Intent only.
- `tests/dev/device_e2e.py` (about 30 s): `x86sim dev device` against stubs of pymobiledevice3, xtool, ipsw, lldb,
  sudo, lsusb and actool, 63 cases (`tests/dev/fixtures/device/cases.txt`: USB, `--network`, `--rsd`,
  `--over-tailnet`, `--console`, `--lldb` / `--attach` / `--sudo`, `--symbolicate`, Ctrl-C, argument errors): exit
  codes, the stubs' argv sequences, the project tree and the symbolicated frames.
- `tests/dev/flutter_e2e.py` (about 40 s): `x86sim dev flutter build` with a fake Flutter SDK
  (`tests/dev/fixtures/flutter/fake`: arm64 Flutter / App / native-asset frameworks built here, for the device and for
  the simulator; Swift, Objective-C and podspec-only plugins) on Flutter's stock template, with build options, with a
  WidgetKit extension, and for the simulator (`--simulator`: debug, `build/ios-linux-sim/Runner.app`, signed): the
  app's tree, every Mach-O's load commands, the Info.plist keys and flutter's argv.
- `tests/dev/setup_rig.py`: `x86sim dev setup` in a private home (it refuses `--help`, homes inside the real ones and
  homes holding links into the installs). `step STEP [ARGS]` runs any setup step, `--seed` first copying (reflinks)
  the caches setup would download; `sysroot` builds the no-Xcode sysroot from the Darwin SDK's `.tbd` stubs (about
  20 s; `--full` also builds the Swift modules); `upgrade` (about 3 minutes) makes an omarchy-apple-dev install
  (commit 3de456a, fetched into the home), removes its checkout and runs `x86sim dev setup repair` without network:
  every tool file must then be this x86sim's.
