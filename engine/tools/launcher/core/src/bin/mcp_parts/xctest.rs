//! x86sim mcp: xctest_run, XCTest / XCUITest bundles on a phone (core xctest/, in this process), as
//! `xcodebuild test-without-building` runs them in Apple's simulator. Kept apart from mcp.rs like mcp_parts/simctl.rs.
use serde_json::{json, Value};
use x86sim_core::instance;

pub fn tools(phone: &Value) -> Vec<Value> {
    let list = json!({"type": "array", "items": {"type": "string"}});
    vec![
        json!({"name": "xctest_run", "description": "Run XCTest unit / logic tests and XCUITest UI tests on a running device, as xcodebuild test-without-building: give an .xctestrun (what `xcodebuild build-for-testing` writes next to its products), or app (+ test_bundle) for unit tests hosted in the app, test_bundle alone for logic tests, ui_test_runner + app for UI tests, or spm (a Swift package dir: its tests are built on Linux for the device's simulator). Answers per test: result (passed / failed / skipped / expected_failure: XCTExpectFailure, withKnownIssue), duration, failures with file, line and message; counts; the result; and out, a dir with each target's log, results.json and junit.xml. UI tests need the device's xctest feature (feature_set id=xctest, then sim_restart). coverage: true collects code coverage as xcodebuild -enableCodeCoverage YES (products built with CLANG_COVERAGE_MAPPING=YES; spm builds them so): coverage per product and file in the answer, lcov.info and Coverage.profdata in out/coverage. result_bundle writes an Xcode .xcresult; test_iterations / retry_tests_on_failure / run_tests_until_failure repeat tests as xcodebuild does (each run in the answer's iterations); a test plan's .xctestrun runs every configuration (only_test_configuration picks); parallel_testing splits classes over workers; record_baselines sets performance baselines (the answer's baselines: the files written); enumerate_tests lists the tests without running them; a crashed or hung test is relaunched with the rest, as Xcode. Can take minutes.",
        "inputSchema": {"type": "object", "properties": {"phone": phone,
            "xctestrun": {"type": "string", "description": "path of the .xctestrun"},
            "products": {"type": "string", "description": "the products dir when it is not next to the .xctestrun"},
            "app": {"type": "string", "description": "the host app (unit tests) or the app under test (UI tests)"},
            "test_bundle": {"type": "string", "description": "an .xctest bundle"},
            "ui_test_runner": {"type": "string", "description": "the <Name>UITests-Runner.app"},
            "spm": {"type": "string", "description": "a Swift package dir"},
            "only_testing": list.clone(), "skip_testing": list,
            "timeout_s": {"type": "number", "description": "per test target (default 1800)"},
            "coverage": {"type": "boolean", "description": "collect code coverage (default false)"},
            "result_bundle": {"type": "string", "description": "also write an Xcode result bundle (.xcresult) at this path"},
            "test_iterations": {"type": "integer", "description": "run each test this many times (xcodebuild -test-iterations; with retry / until_failure, their maximum)"},
            "retry_tests_on_failure": {"type": "boolean", "description": "run a failed test again (up to 3 times, or test_iterations): it passes when a run passes"},
            "run_tests_until_failure": {"type": "boolean", "description": "run each test until it fails (up to 100 times, or test_iterations)"},
            "only_test_configuration": {"type": "array", "items": {"type": "string"}, "description": "a test plan's configurations to run (default: all)"},
            "parallel_testing": {"type": "boolean", "description": "split each target's classes over worker processes (xcodebuild -parallel-testing-enabled; hosted and UI tests: the other workers on clones of the device)"},
            "parallel_workers": {"type": "integer", "description": "workers for parallel_testing (default 2)"},
            "record_baselines": {"type": "boolean", "description": "set the performance tests' baselines from this run (Xcode's Set Baseline): into the project's xcshareddata/xcbaselines, for this machine and device; rebuild to use them"},
            "baselines_project": {"type": "string", "description": "the .xcodeproj for record_baselines (default: the .xctestrun's project)"},
            "parallel_clones_only": {"type": "boolean", "description": "with parallel_testing: every worker of hosted / UI tests on a clone of the device, as Xcode (one boot more)"},
            "enumerate_tests": {"type": "boolean", "description": "list the tests instead of running them (xcodebuild -enumerate-tests): the answer's enumeration (plan, targets: tree of class / suite / test nodes, disabled = left out by the selection)"},
            "test_language": {"type": "string", "description": "run the tests in this language (xcodebuild -testLanguage, e.g. de, ar)"},
            "test_region": {"type": "string", "description": "run the tests in this region (xcodebuild -testRegion, e.g. DE, JP)"},
            "collect_test_diagnostics": {"type": "string", "enum": ["on-failure", "never"], "description": "result_bundle: the device's logs in its diagnostics when a test failed (default on-failure)"}}}}),
    ]
}

/// Some(result) for xctest_run, None for other tools.
pub fn call(name: &str, a: &Value, phone: &dyn Fn() -> anyhow::Result<instance::Instance>) -> Option<anyhow::Result<Value>> {
    if name != "xctest_run" {
        return None;
    }
    Some((|| {
        let inst = phone()?;
        // x86sim test's command line, run here (core xctest::run_json: its JSON answer, nothing printed)
        let mut c: Vec<String> = vec![];
        for (k, flag) in [("xctestrun", "--xctestrun"), ("products", "--products"), ("app", "--app"), ("test_bundle", "--test-bundle"), ("ui_test_runner", "--ui-test-runner"), ("spm", "--spm")] {
            if let Some(v) = a[k].as_str().filter(|v| !v.is_empty()) {
                c.extend([flag.to_string(), v.to_string()]);
            }
        }
        for (k, flag) in [("only_testing", "--only-testing"), ("skip_testing", "--skip-testing")] {
            for v in a[k].as_array().into_iter().flatten().filter_map(|v| v.as_str()) {
                c.extend([flag.to_string(), v.to_string()]);
            }
        }
        if let Some(t) = a["timeout_s"].as_f64() {
            c.extend(["--timeout".to_string(), t.to_string()]);
        }
        if a["coverage"].as_bool() == Some(true) {
            c.push("--coverage".to_string());
        }
        if let Some(v) = a["result_bundle"].as_str().filter(|v| !v.is_empty()) {
            c.extend(["--result-bundle".to_string(), v.to_string()]);
        }
        if let Some(n) = a["test_iterations"].as_u64() {
            c.extend(["--test-iterations".to_string(), n.to_string()]);
        }
        for (k, flag) in [("retry_tests_on_failure", "--retry-tests-on-failure"), ("run_tests_until_failure", "--run-tests-until-failure")] {
            if a[k].as_bool() == Some(true) {
                c.push(flag.to_string());
            }
        }
        if let Some(p) = a["parallel_testing"].as_bool() {
            c.push(if p { "--parallel-testing=YES" } else { "--parallel-testing=NO" }.to_string());
        }
        if let Some(n) = a["parallel_workers"].as_u64() {
            c.extend(["--parallel-workers".to_string(), n.to_string()]);
        }
        if a["record_baselines"].as_bool() == Some(true) {
            c.push("--record-baselines".to_string());
        }
        if let Some(v) = a["baselines_project"].as_str().filter(|v| !v.is_empty()) {
            c.extend(["--baselines-project".to_string(), v.to_string()]);
        }
        for (k, flag) in [("parallel_clones_only", "--parallel-clones-only"), ("enumerate_tests", "--enumerate-tests")] {
            if a[k].as_bool() == Some(true) {
                c.push(flag.to_string());
            }
        }
        for (k, flag) in [("test_language", "--test-language"), ("test_region", "--test-region"), ("collect_test_diagnostics", "--collect-test-diagnostics")] {
            if let Some(v) = a[k].as_str().filter(|v| !v.is_empty()) {
                c.extend([flag.to_string(), v.to_string()]);
            }
        }
        for v in a["only_test_configuration"].as_array().into_iter().flatten().filter_map(|v| v.as_str()) {
            c.extend(["--only-test-configuration".to_string(), v.to_string()]);
        }
        x86sim_core::xctest::run_json(&c, &inst.dir)
    })())
}
