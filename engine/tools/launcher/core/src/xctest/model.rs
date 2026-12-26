//! A test run's results: results.json (x86sim test's own file, read by the result bundle's writer, the shards' merge,
//! junit.xml, the MCP xctest_run answer, the parity suite and CI scripts). Every optional field is left out when unset;
//! an `Option` read with `present` is a key written in some cases only, null or empty included, as the Python wrote it.
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// An environment or a map whose order shows (launch environments in Xcode's action log)
pub type Env = IndexMap<String, String>;

fn no<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

/// A key that is there (Some), its value null or empty too, or not (None: left out)
fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, schemars::JsonSchema)]
#[serde(default)]
pub struct Counts {
    pub passed: i64,
    pub failed: i64,
    pub skipped: i64,
    pub expected_failures: i64,
    pub total: i64,
}

impl Counts {
    pub fn of<'a>(tests: impl Iterator<Item = &'a Test>) -> Counts {
        let mut c = Counts::default();
        for t in tests {
            c.total += 1;
            match t.result.as_str() {
                "passed" => c.passed += 1,
                "failed" => c.failed += 1,
                "skipped" => c.skipped += 1,
                "expected_failure" => c.expected_failures += 1,
                _ => {}
            }
        }
        c
    }
}

/// `x86sim test --json`, results.json: one run on one device
#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
#[serde(default)]
pub struct Summary {
    pub schema: crate::json::Schema<1>,
    pub phone: Option<String>,
    pub device: Option<String>,
    pub runtime: Option<String>,
    pub platform: String,
    pub started: String,
    pub started_unix: f64,
    pub duration: f64,
    pub result: String,
    pub counts: Counts,
    pub out: String,
    pub targets: Vec<Target>,
    /// (not in a build that failed)
    #[serde(deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub xctestrun: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// (a run that could not start)
    #[serde(deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub start_title: Option<Option<String>>,
    /// the stand-in's scheme's first test bundle: the title of a run's bundle the engine refused (not in results.json)
    #[serde(skip)]
    pub first_testable: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheme: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test_plan: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_root: Option<String>,
    /// "project", or "workspace" (a package, an -workspace)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    /// the result bundle's build action: "succeeded" / "failed" (none: not requested)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    /// `xcresulttool get log --type build`'s shape, as the xcodebuild stand-in writes it
    #[serde(deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub build_log: Option<Value>,
    #[serde(deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub build_issues: Option<Vec<BuildIssue>>,
    /// "separate": build-for-testing test-without-building on one command line
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_action: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collect_diagnostics: Option<String>,
    #[serde(deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub cancelled_targets: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enumeration: Option<Enumeration>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub enumeration_diagnostics: Vec<EnumDiag>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<Coverage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_bundle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_stream: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub baselines: Vec<String>,
    /// (a run that could not start: the .xctestrun's)
    #[serde(deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub project_name: Option<Option<String>>,
    #[serde(deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub scheme_name: Option<Option<String>>,
    /// a sharded run: {"devices", "report"}
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shards: Option<Value>,
    /// several destinations reported together (not written)
    #[serde(skip)]
    pub multi: bool,
}

impl Summary {
    pub fn tests(&self) -> impl Iterator<Item = &Test> {
        self.targets.iter().flat_map(|t| t.tests.iter())
    }
    pub fn issues(&self) -> &[BuildIssue] {
        self.build_issues.as_deref().unwrap_or_default()
    }
}

/// A build error / warning of the xcodebuild stand-in's build log, kept as it wrote it
#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
#[serde(transparent)]
pub struct BuildIssue(pub Value);

impl BuildIssue {
    pub fn str(&self, k: &str) -> Option<&str> {
        self.0[k].as_str()
    }
    pub fn int(&self, k: &str) -> Option<i64> {
        self.0[k].as_i64()
    }
    pub fn severity(&self) -> &str {
        self.str("severity").unwrap_or("")
    }
    pub fn message(&self) -> &str {
        self.str("message").unwrap_or("")
    }
}

/// A test target's run (one configuration of a test plan)
#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
pub struct Target {
    pub name: String,
    /// logic / hosted / ui
    pub kind: String,
    pub result: String,
    #[serde(default)]
    pub tests: Vec<Test>,
    #[serde(default)]
    pub duration: f64,
    pub log: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configuration: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "no")]
    pub incomplete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timed_out: Option<f64>,
    #[serde(default, skip_serializing_if = "no")]
    pub crashed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hung: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub planned: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runnable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<Launch>,
    /// every launch (relaunches after a crash, parallel workers, repetitions in new processes)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub launches: Vec<Launch>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub logs: Vec<String>,
    /// output lines as the console showed them instead (a thrown error's file:line)
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub rewrites: Option<Env>,
    /// attachments added outside any test (class setUp)
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<Attachment>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_log: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_output: Option<AppOutput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ide_events: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ide_log: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ide_launches: Vec<IdeLaunch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workers: Vec<Worker>,
    /// the IDE-driven scheduler's log: [time, pid, what, group?]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schedule: Vec<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schedule_groups: Vec<String>,
    #[serde(default, skip_serializing_if = "no")]
    pub driven: bool,
    #[serde(default, skip_serializing_if = "no")]
    pub relaunched: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_failure: Option<SystemFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    /// repetitions in new processes, each as Xcode keeps it
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runs: Vec<RunView>,
    /// the run this view of the target is (the result bundle's Iteration-N), not written
    #[serde(skip)]
    pub iteration_view: Option<usize>,
    /// transient cold-boot silent pre-connection exit eligible for one clean recovery retry (not written, darwinkit#110)
    #[serde(skip)]
    pub pre_connect_retryable: bool,
    /// diagnostic summary captured on an early pre-connection exit (not written, darwinkit#111)
    #[serde(skip)]
    pub pre_connect_diag: Option<String>,
}

impl Target {
    pub fn rewrites(&self) -> Env {
        self.rewrites.clone().unwrap_or_default()
    }
    pub fn attachments(&self) -> &[Attachment] {
        self.attachments.as_deref().unwrap_or_default()
    }
}

/// One test function (XCTest's, or Swift Testing's by its suite path)
#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
pub struct Test {
    pub class: String,
    pub name: String,
    pub identifier: String,
    pub result: String,
    pub duration: Option<f64>,
    #[serde(default)]
    pub failures: Vec<Issue>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expected_failures: Vec<Issue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_line: Option<i64>,
    /// when it really started (libsimshim's / libsimswt's wall clock)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub activities: Vec<Activity>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metrics: Vec<Metric>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub iterations: Vec<Iteration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repetition: Option<Repetition>,
    #[serde(default, skip_serializing_if = "no")]
    pub swift_testing: bool,
    /// a Swift Testing test's suite path (empty: none)
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub suite: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bugs: Vec<Bug>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub comments: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suite_traits: Vec<Traits>,
    /// a parameterized Swift Testing test's cases
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arguments: Vec<Case>,
    /// Xcode's "System Failures" test of a runner that ended before any test ran
    #[serde(default, skip_serializing_if = "no")]
    pub system: bool,
    #[serde(default, skip_serializing_if = "no")]
    pub flaky: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flaky_failures: Vec<Issue>,
    /// (iteration, total) of a repeated test while it runs
    #[serde(skip)]
    pub iter_now: Option<(i64, i64)>,
    /// when a hung test was stopped
    #[serde(skip)]
    pub stopped: Option<f64>,
    /// libsimswt's expected failures replace the console's
    #[serde(skip)]
    pub xfail_hook: bool,
}

impl Test {
    pub fn new(class: &str, name: &str) -> Test {
        Test { class: class.into(), name: name.into(), identifier: format!("{}/{name}", super::short_class(class)), result: "running".into(), ..Default::default() }
    }

    /// "Class" of "Module.Class"
    pub fn short_class(&self) -> &str {
        super::short_class(&self.class)
    }

    /// the name with Swift's "()" (XCTest's methods have none in its log)
    pub fn swift_name(&self) -> String {
        if self.name.ends_with(')') {
            self.name.clone()
        } else {
            format!("{}()", self.name)
        }
    }

    pub fn suite(&self) -> &[String] {
        self.suite.as_deref().unwrap_or_default()
    }

    /// failed in any run (a retried flaky one too)
    pub fn failed_once(&self) -> bool {
        self.result == "failed" || self.iterations.iter().any(|i| i.result == "failed")
    }
}

/// A failure or expected failure (an XCTest issue, a Swift Testing issue)
#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
pub struct Issue {
    pub file: Option<String>,
    pub line: Option<i64>,
    pub message: String,
    /// an expected failure's reason (XCTExpectFailure's, withKnownIssue's comment)
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub reason: Option<Option<String>>,
    /// its call stack (empty: one with no stack, as Xcode's; none: the test's own frame)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<Vec<Frame>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expression: Option<Expression>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<f64>,
    /// XCTIssue.type
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_type: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// the activity it was recorded in
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,
    /// a crash's or a hang's (no file: line 1, Xcode 27.2)
    #[serde(default, skip_serializing_if = "no")]
    pub crash: bool,
    /// libsimswt's frames until symbolicated (not written)
    #[serde(skip)]
    pub frames: Option<Value>,
}

impl Issue {
    pub fn reason(&self) -> Option<&str> {
        self.reason.as_ref().and_then(|r| r.as_deref())
    }
    pub fn new(file: Option<String>, line: Option<i64>, message: impl Into<String>) -> Issue {
        Issue { file, line, message: message.into(), ..Default::default() }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, schemars::JsonSchema)]
#[serde(default)]
pub struct ErrorInfo {
    pub domain: String,
    pub code: i64,
    #[serde(rename = "userInfo", deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub user_info: Option<IndexMap<String, Value>>,
}

/// A call stack frame, symbolicated when it is in the test bundle
#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
#[serde(default)]
pub struct Frame {
    pub address: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<i64>,
}

/// A failed #expect / #require's expression
#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
#[serde(default)]
pub struct Expression {
    pub source: String,
    pub value: Option<TestValue>,
    pub subexpressions: Vec<Expression>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
#[serde(default)]
pub struct TestValue {
    pub description: String,
    pub debug: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub full_type: Option<String>,
    pub is_collection: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub children: Option<Vec<TestValue>>,
}

/// A test's attachment, saved in the run's attachments/<Class>.<test>/
#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
pub struct Attachment {
    pub name: Option<String>,
    pub path: String,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    /// test (XCTestCase.add), activity, issue, x86sim (the screen recording)
    pub from: Option<String>,
    #[serde(default, rename = "userInfo", skip_serializing_if = "Option::is_none")]
    pub user_info: Option<IndexMap<String, Value>>,
    /// which of the test's failures it belongs to
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifetime: Option<String>,
    /// a crash report: its own file name
    #[serde(default, skip_serializing_if = "no")]
    pub original_name: bool,
}

/// An XCTest activity (libsimshim's or the IDE session's), its children nested
#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
pub struct Activity {
    pub uuid: String,
    #[serde(default)]
    pub title: String,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub start: Option<f64>,
    pub finish: Option<f64>,
    #[serde(default)]
    pub children: Vec<Activity>,
}

/// A performance test's metric, as XCTest reported it
#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
#[serde(default, rename_all = "camelCase")]
pub struct Metric {
    pub id: Option<String>,
    pub name: Option<String>,
    pub units: Option<String>,
    pub values: Vec<f64>,
    pub baseline_name: Option<String>,
    pub baseline_average: Option<f64>,
    pub max_percent_regression: Option<f64>,
    pub max_percent_relative_standard_deviation: Option<f64>,
    pub max_regression: Option<f64>,
    pub max_standard_deviation: Option<f64>,
    pub polarity: Option<i64>,
}

/// One run of a repeated test
#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
pub struct Iteration {
    pub iteration: i64,
    #[serde(default)]
    pub result: String,
    pub duration: Option<f64>,
    #[serde(default)]
    pub failures: Vec<Issue>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expected_failures: Vec<Issue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
#[serde(default)]
pub struct Repetition {
    /// FixedIterations / RunUntilFailure / RunRetryOnFailure
    pub mode: Option<String>,
    pub total: Option<i64>,
    #[serde(skip_serializing_if = "no")]
    pub relaunch: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
#[serde(default)]
pub struct Bug {
    pub id: Option<String>,
    pub url: Option<String>,
    pub title: Option<String>,
}

/// A Swift Testing suite's display name, tags, bugs and comments (all None: a suite it saw nothing of)
#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
#[serde(default)]
pub struct Traits {
    #[serde(deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub display: Option<Option<String>>,
    #[serde(deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    #[serde(deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub bugs: Option<Vec<Bug>>,
    #[serde(deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub comments: Option<Vec<String>>,
}

impl Traits {
    pub fn display(&self) -> Option<&str> {
        self.display.as_ref().and_then(|d| d.as_deref())
    }
    pub fn tags(&self) -> &[String] {
        self.tags.as_deref().unwrap_or_default()
    }
}

/// One test case (argument) of a parameterized Swift Testing test
#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
#[serde(default)]
pub struct Case {
    pub name: String,
    /// Xcode's ?args= hash
    pub id: String,
    pub args: Vec<CaseArg>,
    pub result: String,
    pub duration: Option<f64>,
    pub failures: Vec<Issue>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub expected_failures: Vec<Issue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
pub struct CaseArg {
    pub label: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub full_type: String,
    pub value: String,
    pub debug: String,
    pub value_type: String,
    pub value_full_type: String,
    pub is_collection: bool,
}

/// A test process's launch (Xcode's "Launch actions")
#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
pub struct Launch {
    pub time: f64,
    #[serde(default)]
    pub duration: f64,
    #[serde(default)]
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bid: Option<String>,
    #[serde(default)]
    pub env: Env,
    pub pid: Option<i64>,
    #[serde(default)]
    pub args: Vec<String>,
    /// its host's install (start, end)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install: Option<Vec<f64>>,
    /// a UI test's app under test
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<LaunchTarget>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
pub struct LaunchTarget {
    pub path: String,
    pub bid: String,
    pub install: Option<Vec<f64>>,
    #[serde(default)]
    pub env: Env,
}

/// An app the IDE session launched for XCUIApplication
#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
pub struct IdeLaunch {
    pub bid: Option<String>,
    pub pid: i64,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Env,
    pub time: f64,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub shown_env: Option<Env>,
}

/// A parallel testing worker of a target
#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
#[serde(default)]
pub struct Worker {
    pub classes: Vec<String>,
    pub pid: Option<i64>,
    pub log: Option<String>,
    pub device: Option<String>,
    pub session_log: Option<String>,
    pub process: Option<String>,
    pub started: Option<f64>,
    pub duration: Option<f64>,
    pub rewrites: Option<Env>,
    /// its tests, as indexes into the target's
    pub tests: Vec<usize>,
}

/// A repetition run in a process of its own
#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
#[serde(default)]
pub struct RunView {
    pub log: Option<String>,
    pub pid: Option<i64>,
    pub session_log: Option<String>,
    pub process: Option<String>,
    pub started: Option<f64>,
    pub duration: Option<f64>,
    pub rewrites: Option<Env>,
    pub tests: Vec<Test>,
    pub launch: Option<Launch>,
    pub attachments: Option<Vec<Attachment>>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
pub struct AppOutput {
    pub bid: Option<String>,
    pub path: String,
    #[serde(default)]
    pub pids: Vec<Option<i64>>,
}

/// A test process that ended before any test ran (Xcode's "System Failures")
#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
pub struct SystemFailure {
    pub name: String,
    pub message: String,
    pub time: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorInfo>,
}

/// --coverage: the merged profile and xccov's report of it
#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
#[serde(default)]
pub struct Coverage {
    pub profdata: Option<String>,
    pub products: Vec<CovProduct>,
    pub lines: CovLines,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profiles: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profdata_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merged: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
pub struct CovLines {
    pub covered: i64,
    pub executable: i64,
    pub percent: f64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
pub struct CovProduct {
    pub name: String,
    #[serde(default)]
    pub binaries: Vec<String>,
    pub covered: i64,
    pub executable: i64,
    pub percent: f64,
    #[serde(default)]
    pub files: Vec<CovFile>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
pub struct CovFile {
    pub file: String,
    pub covered: i64,
    pub executable: i64,
    pub percent: f64,
}

/// -enumerate-tests: the listing (no test runs)
#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
pub struct Enumeration {
    pub plan: String,
    #[serde(default)]
    pub targets: Vec<EnumNode>,
    pub style: String,
    pub format: String,
    pub output: Option<String>,
}

/// A target / class / suite / test of the listing
#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
pub struct EnumNode {
    pub name: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub children: Option<Vec<EnumNode>>,
    /// (none on a target)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
}

/// A listing process's files (the result bundle's diagnostics)
#[derive(Serialize, Deserialize, Clone, Debug, Default, schemars::JsonSchema)]
pub struct EnumDiag {
    pub name: String,
    pub log: Option<String>,
    pub session_log: Option<String>,
    pub started: Option<f64>,
}

/// `x86sim test --json` with several destinations (--also-on, several -destination): each one's results
#[derive(Serialize, Clone, Debug, Default, schemars::JsonSchema)]
pub struct Destinations {
    pub schema: crate::json::Schema<1>,
    pub destinations: Vec<Summary>,
}
