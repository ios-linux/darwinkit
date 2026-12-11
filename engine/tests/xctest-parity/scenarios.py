"""x86Sim XCTest parity suite: the scenario matrix. Each scenario is one xcodebuild command line, run the same way on
Apple's simulator (real xcodebuild, --refresh-apple) and on an x86Sim phone (the xcodebuild stand-in), in the
fixture's source directory, with the platform's device as destination. One run feeds every check of its artifacts
(exit status, console, every xcresulttool view of the bundle, attachments, diagnostics, coverage, listings).

Fields:
  id        name (golden/<platform>/<id>/)
  fixture   key of FIXTURES (parity.py)
  tier      "quick" (core, a couple of minutes on iOS) or "full"
  action    xcodebuild action (default test-without-building; None: no action word, e.g. -showdestinations)
  args      extra arguments; "{W}" is the scenario's work directory
  plats     platforms it runs on (default iOS only)
  env       environment for xcodebuild (TEST_RUNNER_* reach the test processes, as in Xcode)
  build     which build of the fixture the run uses: "default" (build-for-testing once per source hash), "cov"
            (built with -enableCodeCoverage YES), "fresh" (the action builds itself, in a new derived data dir)
  bundle    pass -resultBundlePath {W}/R.xcresult (default True)
  dest      False: no -destination (default True)
  mutate    a source change applied to a copy of the fixture first (both sides): see parity.MUTATIONS
  files     output files of the run to compare (relative to {W})
  products  record the products dir (file names, every .xctestrun) after the run
  write     {name: text}: files written into {W} before the run (response files, an empty result stream)
  filters   normalize.FILTERS applied to both sides' console (what the machine adds, never what x86Sim does)
  covers    INVENTORY.md rows it checks
"""

ALL = ("ios", "tvos", "watchos", "xros")
MODE = lambda m: {"TEST_RUNNER_PROBE_MODE": m}
UI_CORE = ["-only-testing:ProbeUITests/UIQueryTests", "-only-testing:ProbeUITests/UIInteractionTests/testTapsAndGestures",
           "-only-testing:ProbeUITests/UIInteractionTests/testTyping"]
SKIP_LATE = ["-skip-testing:XCTestDemoTests/LateSwiftTests/failsAfterTwentyFiveSeconds()"]


def S(id, fixture, tier="full", action="test-without-building", args=(), plats=("ios",), env=None, build="default",
      bundle=True, dest=True, mutate=None, files=(), covers=(), filters=(), write=None, timeout=None, stall=None,
      products=False, actions_last=False):
    """timeout: the whole run's limit (default: from durations.json, parity.py budgets()); stall: how long the run may
    show no progress at all before it is ended (default runner.STALL)"""
    return dict(id=id, fixture=fixture, tier=tier, action=action, args=list(args), plats=tuple(plats), env=env or {},
                build=build, bundle=bundle, dest=dest, mutate=mutate, files=list(files), covers=list(covers),
                filters=list(filters), write=write or {}, timeout=timeout, stall=stall,
                products=products, actions_last=actions_last)


SCENARIOS = [
    # ---- XCTestDemo: hosted unit tests, logic tests, UI tests (the existing fixture) ----------------------------
    S("demo-unit", "demo", "quick", args=["-only-testing:XCTestDemoTests", "-only-testing:XCTestDemoLogicTests"] + SKIP_LATE,
      plats=ALL, products=True, covers=["xctestrun", "hosted", "logic", "swt-hosted", "xct-assert", "xct-skip", "xct-expectation", "throw-line"]),
    S("demo-ui", "demo", "quick", args=["-only-testing:XCTestDemoUITests"], plats=ALL,
      covers=["ui", "screen-recording", "ui-activities", "ui-failure-snapshot"]),
    S("demo-all", "demo", "full", plats=ALL, covers=["hosted", "logic", "ui", "swt-late"]),
    S("demo-pass", "demo", "quick", args=["-only-testing:XCTestDemoLogicTests/LogicTests/testSort"],
      covers=["console-pass"]),
    S("demo-sel-notarget", "demo", "quick", args=["-only-testing:NoSuchTarget"], covers=["sel-exit70"]),
    S("demo-sel-forms", "demo", "full",
      args=["-only-testing:XCTestDemoTests/CalcTests", "-only-testing:XCTestDemoTests/HostTests/testRunsInsideHostApp",
            "-only-testing:XCTestDemoTests/LateSwiftTests/completesQuickly()", "-only-testing:XCTestDemoLogicTests",
            "-skip-testing:XCTestDemoTests/CalcTests/testSkipped", "-skip-testing:XCTestDemoLogicTests/LogicTests/testSort"],
      covers=["sel-forms"]),
    S("demo-sel-skip-target", "demo", "full", args=["-skip-testing:XCTestDemoUITests", "-skip-testing:XCTestDemoTests"],
      covers=["sel-skip"]),
    S("demo-enum-text-hier", "demo", "quick", args=["-enumerate-tests"], bundle=True, covers=["enumerate"]),
    S("demo-enum-json-flat", "demo", "full",
      args=["-enumerate-tests", "-test-enumeration-style", "flat", "-test-enumeration-format", "json",
            "-test-enumeration-output-path", "{W}/enum.json", "-only-testing:XCTestDemoLogicTests"],
      files=["enum.json"], covers=["enumerate"]),
    S("demo-enum-text-flat", "demo", "full",
      args=["-enumerate-tests", "-test-enumeration-style", "flat", "-test-enumeration-output-path", "{W}/enum.txt"],
      files=["enum.txt"], covers=["enumerate"]),
    S("demo-enum-json-hier", "demo", "full",
      args=["-enumerate-tests", "-test-enumeration-format", "json", "-test-enumeration-output-path", "{W}/enum.json",
            "-skip-testing:XCTestDemoUITests"], files=["enum.json"], covers=["enumerate"]),
    S("demo-rep-fixed", "demo", "full", args=["-only-testing:XCTestDemoLogicTests", "-test-iterations", "2"],
      covers=["repetitions"]),
    S("demo-rep-retry", "demo", "full", args=["-only-testing:XCTestDemoLogicTests", "-retry-tests-on-failure"],
      covers=["repetitions"]),
    S("demo-rep-until", "demo", "full", args=["-only-testing:XCTestDemoLogicTests", "-run-tests-until-failure"],
      covers=["repetitions"]),
    S("demo-relaunch", "demo", "full", args=["-only-testing:XCTestDemoLogicTests", "-test-iterations", "2",
                                             "-test-repetition-relaunch-enabled", "YES"], covers=["relaunch"]),
    S("demo-lang", "demo", "full", args=["-only-testing:XCTestDemoLogicTests", "-testLanguage", "fr", "-testRegion", "FR"],
      covers=["language"]),
    S("demo-parallel-logic", "demo", "full", args=["-only-testing:XCTestDemoLogicTests", "-parallel-testing-enabled", "YES"],
      covers=["parallel"]),
    S("demo-diag-never", "demo", "full", args=["-only-testing:XCTestDemoLogicTests", "-collect-test-diagnostics", "never"],
      covers=["diagnostics"]),
    S("demo-coverage", "demo", "full", build="cov", args=["-only-testing:XCTestDemoLogicTests",
                                                          "-only-testing:XCTestDemoTests/CalcTests", "-enableCodeCoverage", "YES"],
      covers=["coverage"]),
    S("demo-test-build", "demo", "full", action="test", build="fresh",
      args=["-only-testing:XCTestDemoLogicTests"], covers=["test-action", "build-log"]),
    S("demo-build-fail", "demo", "full", action="test", build="fresh", mutate="break-build",
      args=["-only-testing:XCTestDemoLogicTests"], covers=["build-failure"]),
    # two actions on one command line, as CI scripts write them (Nimble's): the build, then its tests
    S("demo-bft-twb", "demo", "full", action="build-for-testing test-without-building", actions_last=True,
      build="fresh", args=["-only-testing:XCTestDemoLogicTests"], covers=["two-actions"]),
    S("demo-bft-twb-fail", "demo", "full", action="build-for-testing test-without-building", actions_last=True,
      build="fresh", mutate="break-build", args=["-only-testing:XCTestDemoLogicTests"], covers=["two-actions"]),
    S("demo-showdest", "demo", "quick", action=None, args=["-showdestinations"], bundle=False, dest=False,
      filters=["env-destinations"], covers=["showdestinations"]),
    S("demo-dest-nomatch", "demo", "full", args=["-destination", "platform=iOS Simulator,name=No Such Phone"],
      dest=False, filters=["env-destinations"], covers=["destination-nomatch"]),
    # ---- spm-multi: a Swift package with four test targets ------------------------------------------------------
    S("multi-swt", "multi", "quick", action="test", build="none",
      args=["-only-testing:GammaTests", "-only-testing:DeltaTests"],
      covers=["package-tests", "swt-suites", "swt-params", "swt-known-issue", "swt-expect-values", "xct-expect-failure"]),
    S("multi-all", "multi", "full", action="test", build="none", plats=ALL, covers=["package-tests"]),
    S("multi-sel-swt", "multi", "full", action="test", build="none",
      args=["-only-testing:AlphaTests/shared()", "-only-testing:GammaTests/Second/same()",
            "-only-testing:BetaTests/SharedXCTests/testShared", "-skip-testing:GammaTests/Second/Inner"],
      covers=["sel-swt"]),
    # ---- Probe: XCTest / Swift Testing / XCUITest API probes, test plans, gated crash / hang / exit --------------
    S("probe-unit", "probe", "quick", args=["-only-testing:ProbeTests"], env={"TEST_RUNNER_PROBE_PRINT": "hello"},
      products=True, covers=["xctestrun", "xct-assert", "xct-unwrap", "xct-skip", "xct-expect-failure", "xct-expectation", "xct-lifecycle",
              "xct-issue", "xct-activity", "xct-attachment", "xct-observation", "xct-measure", "xct-async",
              "test-runner-env", "swt-traits", "swt-params", "swt-expect", "swt-require", "swt-confirmation",
              "swt-known-issue", "swt-issue-record", "swt-attachment", "swt-scoping", "swt-serialized"]),
    S("probe-unit-tv", "probe", "full", args=["-only-testing:ProbeTests"], plats=("tvos", "watchos", "xros")),
    S("probe-logic", "probe", "quick", args=["-only-testing:ProbeLogicTests"], covers=["logic"]),
    S("probe-ui-core", "probe", "full", args=UI_CORE, covers=["ui-query", "ui-tap", "ui-type", "ui-errors", "ui-wait"]),
    S("probe-ui", "probe", "full", args=["-only-testing:ProbeUITests"], plats=ALL,
      covers=["ui-launch", "ui-query", "ui-tap", "ui-gesture", "ui-type", "ui-controls", "ui-picker", "ui-scroll",
              "ui-alert", "ui-interruption", "ui-webview", "ui-navigation", "ui-device", "ui-screenshot",
              "ui-a11y-audit", "ui-launch-metric", "ui-other-apps"]),
    S("probe-crash", "probe", "full", args=["-only-testing:ProbeTests/GatedTests"], env=MODE("crash"),
      covers=["crash-relaunch"]),
    S("probe-fatal", "probe", "full", args=["-only-testing:ProbeTests/GatedTests"], env=MODE("fatal"),
      covers=["crash-relaunch"]),
    S("probe-hang", "probe", "full", args=["-only-testing:ProbeTests/GatedTests", "-test-timeouts-enabled", "YES",
                                           "-default-test-execution-time-allowance", "30"], env=MODE("hang"),
      stall=240, covers=["hang-allowance"]),
    S("probe-flaky-retry", "probe", "full", args=["-only-testing:ProbeTests/GatedTests", "-retry-tests-on-failure"],
      env=MODE("flaky"), covers=["repetitions"]),
    S("probe-flaky-relaunch", "probe", "full", args=["-only-testing:ProbeTests/GatedTests", "-retry-tests-on-failure",
                                                     "-test-repetition-relaunch-enabled", "YES"],
      env=MODE("flaky"), covers=["relaunch"]),
    S("probe-early-exit", "probe", "full", args=["-only-testing:ProbeTests/GatedTests"], env=MODE("exit-at-launch"),
      covers=["early-exit"]),
    S("probe-plan-configs", "probe", "quick", args=["-testPlan", "Configs"], covers=["plan-configs", "plan-env",
                                                                                    "plan-args", "plan-language"]),
    S("probe-plan-configs-only", "probe", "full", args=["-testPlan", "Configs", "-only-test-configuration", "French"],
      covers=["plan-only-config"]),
    S("probe-plan-configs-skip", "probe", "full", args=["-testPlan", "Configs", "-skip-test-configuration", "French"],
      covers=["plan-only-config"]),
    S("probe-plan-tags", "probe", "full", args=["-testPlan", "Tags"], covers=["plan-tags"]),
    S("probe-plan-options", "probe", "full", args=["-testPlan", "Options"],
      covers=["plan-random", "plan-repetition", "plan-timeouts", "plan-attachment-lifetime", "plan-selected-tests",
              "plan-skipped-tests", "plan-coverage-targets"]),
    S("probe-plan-unknown", "probe", "full", args=["-testPlan", "NoSuchPlan"], covers=["plan-unknown"]),
    S("probe-showtestplans", "probe", "full", action=None, args=["-showTestPlans"], bundle=False, dest=False,
      covers=["showtestplans"]),
    S("probe-sel-swt", "probe", "full",
      args=["-only-testing:ProbeTests/Parameterized/even(n:)", "-only-testing:ProbeTests/BasicsSuite/named()",
            "-only-testing:ProbeTests/freeFunction()", "-only-testing:ProbeTests/Serialized",
            "-only-testing:ProbeTests/AssertionTests/testAllPass", "-skip-testing:ProbeTests/Serialized/Nested"],
      covers=["sel-swt", "sel-forms"]),
    S("probe-sel-response", "probe", "full", args=["-only-testing", "@{W}/ids.txt", "-skip-testing:ProbeLogicTests/LogicProbe/testSlowish"],
      write={"ids.txt": "ProbeLogicTests/LogicProbe\n\nProbeLogicTests/LogicSecond/testOne\n"},
      covers=["sel-response-file"]),
    S("probe-enum-json", "probe", "full", args=["-enumerate-tests", "-test-enumeration-format", "json",
                                                "-test-enumeration-output-path", "{W}/enum.json", "-only-testing:ProbeTests"],
      files=["enum.json"], covers=["enumerate", "enumerate-swt"]),
    S("probe-enum-flat", "probe", "full", args=["-enumerate-tests", "-test-enumeration-style", "flat",
                                                "-skip-testing:ProbeUITests"], covers=["enumerate", "enumerate-swt"]),
    S("probe-parallel-max", "probe", "full", args=["-only-testing:ProbeLogicTests", "-parallel-testing-enabled", "YES",
                                                   "-maximum-parallel-testing-workers", "2"], covers=["parallel"]),
    S("probe-result-stream", "probe", "full", args=["-only-testing:ProbeLogicTests", "-resultStreamPath", "{W}/stream.json"],
      write={"stream.json": ""}, files=["stream.json"], covers=["result-stream"]),
    S("probe-perf-diag", "probe", "full", args=["-only-testing:ProbeTests/PerformanceTests",
                                                "-enablePerformanceTestsDiagnostics", "YES"], covers=["perf-diagnostics"]),
    # ---- the real-world corpus: projects' own CI command lines (destination: the suite's device) ------------------
    # Nimble's ./test ios: build-for-testing test-without-building, piped to xcpretty (formatter artifacts compare it)
    S("corpus-nimble", "nimble", "full", action="build-for-testing test-without-building", actions_last=True,
      build="fresh", args=["-configuration", "Debug", "-sdk", "iphonesimulator", "OTHER_SWIFT_FLAGS=$(inherited) -suppress-warnings"], covers=["corpus", "third-party-matchers"]),
    # swift-snapshot-testing's make test-ios: xcodebuild test in the package; its tests compare against committed images
    S("corpus-snapshot", "snapshot", "full", action="test", build="fresh",
      covers=["corpus", "snapshot-testing"]),
    S("corpus-swiftyjson", "swiftyjson", "full", action="test", build="fresh", covers=["corpus"]),
]

# tvOS, watchOS, visionOS: the scenarios with nothing iOS-specific in them run there too (one list here, so that
# the entries above stay as they are)
OTHER_PLATFORMS = {
    "demo-pass", "demo-sel-notarget", "demo-enum-text-hier", "demo-enum-json-flat", "demo-rep-retry", "demo-lang",
    "demo-parallel-logic", "demo-coverage", "demo-test-build", "demo-build-fail", "demo-showdest",
    "multi-swt", "multi-sel-swt",
    "probe-logic", "probe-crash", "probe-early-exit", "probe-plan-configs", "probe-plan-unknown",
    "probe-showtestplans", "probe-enum-json", "probe-result-stream", "probe-parallel-max",
}
for _s in SCENARIOS:
    if _s["id"] in OTHER_PLATFORMS:
        _s["plats"] = ALL
