//! What a test process says: XCTest's log lines ("Test Case '-[C t]' started.", "file:line: error: -[C t] : message",
//! Swift Testing's console lines), libsimswt's Swift Testing events and issue call stacks, libsimshim's records
//! (attachments, activities, metrics, the tests' start times) and an IDE session's messages, into per-test results.
use super::model::*;
use super::symbols::{call_stacks, symbolicated, throw_location, Sym};
use super::{objc_test, short_class};
use regex_lite::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::LazyLock;

macro_rules! re {
    ($name:ident, $r:expr) => {
        pub static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($r).unwrap());
    };
}
re!(R_CASE_START, r"^Test Case '-\[(\S+) (\S+)\]' started(?: \(Iteration (\d+) of (\d+)\))?\.");
re!(R_CASE_END, r"^Test Case '-\[(\S+) (\S+)\]' (passed|failed|skipped) \((\d+(?:\.\d+)?) seconds\)\.");
re!(R_FAIL, r"^(.*?):(\d+): error: -\[(\S+) (\S+)\] : (.*)$");
re!(R_SKIP, r"^(.*?):(\d+): -\[(\S+) (\S+)\] : Test skipped(?: - (.*))?$");
re!(R_XFAIL, r"^(?:(.*?):(\d+): )?Expected failure in -\[(\S+) (\S+)\]: (.*)$");
re!(R_XFAIL_REASON, r"(?s)^(.*)Reason: \((.*)\)$");
re!(R_SUITE, r"^Test Suite '(.+)' (started|passed|failed) at ");
re!(R_EXEC, r"^\s+Executed (\d+) tests?");
re!(R_ST_END, r"^\S+ Test (.+?)(?: with \d+ test cases?)? (passed|failed|skipped)(?: after (\d+(?:\.\d+)?) seconds)?");
re!(R_ST_ISSUE, r"^\S+ Test (.+?) recorded an issue(?: with \d+ arguments? .+?)? at (.+?):(\d+)(?::\d+)?: (.*)$");
re!(R_ST_KNOWN, r"^\S+ Test (.+?) recorded a known issue(?: with \d+ arguments? .+?)? at (.+?):(\d+)(?::\d+)?: (.*)$");
re!(R_LOGLINE, r"^(\d{4}-\d\d-\d\d \d\d:\d\d:\d\d|arm64host:|simshim:|objc\[|\s+t = )");
re!(R_UNLOCATED, r"^<unknown>:0: error: -\[(\S+) (\S+)\] : (.*)$");
re!(R_UNLOCATED_XFAIL, r"^Expected failure in -\[(\S+) (\S+)\]: (.*)$");
re!(R_ALLOWANCE, r"^Test Case '-\[(\S+) (\S+)\]' exceeded execution time allowance of (.+?)\. The test may have hung");
re!(R_LAUNCH, r"^\s+t = +\S+ +Launch (\S+)$");
re!(R_ST_RUN_START, r"^\S+ Test run started\.\s*$");
re!(R_ST_RUN_END, r"^\S+ Test run with \d+ tests?\b.* (?:passed|failed)\b");

/// What a line meant for the runner (UI tests' screen recording, failure captures)
#[derive(Debug, PartialEq)]
pub enum Ev {
    Started(usize),
    Ended(usize),
    FirstFailure(usize),
}

#[derive(Default)]
pub struct Parser {
    pub tests: Vec<Test>,
    by_key: Vec<((String, String), usize)>,
    /// the failure a continuation line belongs to: (test, expected?, index)
    last_fail: Option<(usize, bool, usize)>,
    top: Option<String>,
    pub done: bool,
    /// output lines as the console showed them instead (a thrown error's file:line)
    pub rewrites: Env,
    /// when each test's start line was read
    pub seen: HashMap<(String, String), f64>,
    /// a test past its execution time allowance (the allowance)
    pub hung: Option<String>,
    /// a UI test's app (its launches: xcodebuild's lines)
    pub ui_bid: Option<String>,
    pub events: Vec<Ev>,
}

impl Parser {
    fn test(&mut self, cls: &str, name: &str) -> usize {
        if let Some((_, k)) = self.by_key.iter().find(|(x, _)| x.0 == cls && x.1 == name) {
            return *k;
        }
        self.tests.push(Test::new(cls, name));
        self.by_key.push(((cls.into(), name.into()), self.tests.len() - 1));
        self.tests.len() - 1
    }

    fn issue(&mut self, k: usize, expected: bool, mut f: Issue) {
        if expected {
            f.reason.get_or_insert(None); // (the console's expected failures: a reason, null until split_reasons)
        }
        let v = if expected { &mut self.tests[k].expected_failures } else { &mut self.tests[k].failures };
        v.push(f);
        self.last_fail = Some((k, expected, v.len() - 1));
    }

    /// Feeds one line; true when it is one of XCTest's own (shown by default)
    pub fn line(&mut self, l: &str) -> bool {
        if let Some(m) = R_CASE_START.captures(l) {
            let k = self.test(&m[1], &m[2]);
            self.seen.entry((m[1].into(), m[2].into())).or_insert_with(super::now);
            if let (Some(i), Some(n)) = (m.get(3), m.get(4)) {
                self.iteration(k, i.as_str().parse().unwrap_or(1), n.as_str().parse().unwrap_or(1));
            }
            self.last_fail = None;
            self.events.push(Ev::Started(k));
            return true;
        }
        if let Some(m) = R_CASE_END.captures(l) {
            let k = self.test(&m[1], &m[2]);
            let t = &mut self.tests[k];
            t.result = m[3].into();
            t.duration = m[4].parse().ok();
            t.passed_expecting(); // (XCTest says passed; Xcode: Expected Failure)
            self.last_fail = None;
            self.events.push(Ev::Ended(k));
            return true;
        }
        if let Some(m) = R_FAIL.captures(l) {
            let k = self.test(&m[3], &m[4]);
            let (file, line) = if &m[1] == "<unknown>" { (None, None) } else { (Some(m[1].to_string()), m[2].parse().ok()) };
            self.issue(k, false, Issue::new(file, line, &m[5]));
            if self.tests[k].failures.len() == 1 {
                self.events.push(Ev::FirstFailure(k));
            }
            return true;
        }
        if let Some(m) = R_XFAIL.captures(l) {
            let k = self.test(&m[3], &m[4]);
            self.issue(k, true, Issue::new(m.get(1).map(|x| x.as_str().into()), m.get(2).and_then(|x| x.as_str().parse().ok()), &m[5]));
            return true;
        }
        if let Some(m) = R_SKIP.captures(l) {
            let k = self.test(&m[3], &m[4]);
            self.tests[k].skip_message = Some(m.get(5).map_or("", |x| x.as_str()).into());
            self.last_fail = None;
            return true;
        }
        if let Some(m) = R_SUITE.captures(l) {
            if self.top.is_none() && &m[2] == "started" {
                self.top = Some(m[1].into());
            } else if self.top.as_deref() == Some(&m[1]) && &m[2] != "started" {
                self.done = true;
            }
            self.last_fail = None;
            return true;
        }
        if R_EXEC.is_match(l) {
            return true;
        }
        for (re, expected) in [(&*R_ST_ISSUE, false), (&*R_ST_KNOWN, true)] {
            if let Some(m) = re.captures(l) {
                let k = self.test("SwiftTesting", &m[1]);
                self.issue(k, expected, Issue::new(Some(m[2].into()), m[3].parse().ok(), &m[4]));
                return true;
            }
        }
        if let Some(m) = R_ST_END.captures(l) {
            if m[1].starts_with("run with ") {
                return true; // (Swift Testing's closing line)
            }
            if !l.starts_with("Test ") {
                let k = self.test("SwiftTesting", &m[1]);
                let t = &mut self.tests[k];
                t.result = m[2].into();
                t.passed_expecting();
                if let Some(d) = m.get(3) {
                    t.duration = d.as_str().parse().ok();
                }
                return true;
            }
        }
        if l.trim_start().starts_with("t = ") {
            return true;
        }
        // a failure message that goes on over more lines (XCTAssert descriptions, thrown errors' descriptions)
        if let Some((k, x, i)) = self.last_fail {
            if !l.trim().is_empty() && !R_LOGLINE.is_match(l) {
                let f = if x { &mut self.tests[k].expected_failures[i] } else { &mut self.tests[k].failures[i] };
                if f.message.chars().count() < 4000 {
                    f.message += "\n";
                    f.message += l;
                    return true;
                }
            }
        }
        false
    }

    fn run_of(t: &Test, k: i64) -> Iteration {
        let (failures, expected_failures) = (t.failures.clone(), t.expected_failures.clone());
        Iteration { iteration: k, result: t.result.clone(), duration: t.duration, failures, expected_failures, skip_message: t.skip_message.clone(), started: None }
    }

    /// Iteration k of a repeated test starts: the one before it is kept in its iterations
    fn iteration(&mut self, k: usize, i: i64, total: i64) {
        let t = &mut self.tests[k];
        if i > 1 {
            let r = Self::run_of(t, i - 1);
            t.iterations.push(r);
            t.result = "running".into();
            t.duration = None;
            t.failures.clear();
            t.expected_failures.clear();
            t.skip_message = None;
        }
        t.iter_now = Some((i, total));
    }

    /// The run's end: each repeated test's last run joins its iterations, the test takes Xcode's verdict (retry on
    /// failure: its last run's; otherwise failed when any run failed) and all the runs' issues
    pub fn close(&mut self, mode: Option<&str>) {
        for t in &mut self.tests {
            let Some((k, total)) = t.iter_now.take() else { continue };
            let r = Self::run_of(t, k);
            t.iterations.push(r);
            t.repetition = Some(Repetition { mode: mode.map(String::from), total: Some(total), relaunch: false });
            let last = t.iterations.last().map(|r| r.result.clone()).unwrap_or_default();
            if mode == Some("RunRetryOnFailure") {
                t.result = last;
            } else if t.iterations.iter().any(|r| r.result == "failed") {
                t.result = "failed".into();
            }
            t.duration = Some(super::round(super::fsum(t.iterations.iter().map(|r| r.duration.unwrap_or(0.0))), 6));
            t.failures = t.iterations.iter().flat_map(|r| r.failures.clone()).collect();
            let xf: Vec<Issue> = t.iterations.iter().flat_map(|r| r.expected_failures.clone()).collect();
            if !xf.is_empty() {
                t.expected_failures = xf;
            }
        }
    }

    /// The process ended (or was stopped): a test still running failed with `why`
    pub fn finish(&mut self, why: &str) {
        for t in self.tests.iter_mut().filter(|t| t.result == "running") {
            t.result = "failed".into();
            t.failures.push(Issue::new(None, None, why));
        }
    }

    /// Swift Testing's results from libsimswt's events (path), in place of what its console lines told, its issues
    /// with their call stacks. Nothing changes when no event came (no libsimswt: the console's kept).
    pub fn swift_testing(&mut self, path: &Path, keep: Option<&Path>, products: Option<&Path>, sym: &dyn Sym) {
        let Some(text) = super::writer::read_text(path).filter(|t| !t.is_empty()) else { return };
        if let Some(k) = keep {
            let _ = std::fs::copy(path, k);
        }
        let lines: Vec<&str> = text.lines().collect();
        let Some(mut tests) = swift_testing_results(&lines) else { return };
        // (no backtrace, a known issue that was not recorded: no frames, as Xcode; frames none of which symbolicates:
        // left out, the bundle then has the test's own frame)
        let mut stacks = vec![];
        for t in &tests {
            for f in t.failures.iter().chain(&t.expected_failures).chain(t.arguments.iter().flat_map(|c| c.failures.iter().chain(&c.expected_failures))) {
                stacks.push(frames_of(&f.frames));
            }
        }
        let mut done = call_stacks(&stacks, products, sym).into_iter();
        for t in &mut tests {
            let Test { failures, expected_failures, arguments, .. } = t;
            for f in failures.iter_mut().chain(expected_failures.iter_mut()).chain(arguments.iter_mut().flat_map(|c| c.failures.iter_mut().chain(c.expected_failures.iter_mut()))) {
                let st = done.next().unwrap_or_default();
                f.frames = None;
                if st.is_empty() || symbolicated(&st) {
                    f.stack = Some(st);
                }
            }
        }
        self.tests.retain(|t| t.class != "SwiftTesting");
        self.tests.extend(tests);
        self.by_key = self.tests.iter().enumerate().filter(|(_, t)| !t.swift_testing).map(|(k, t)| ((t.class.clone(), t.name.clone()), k)).collect();
    }

    /// XCTest's console expected failures: "<message>Reason: (<reason>)" -> message, reason
    pub fn split_reasons(tests: &mut [Test]) {
        for t in tests.iter_mut().filter(|t| !t.swift_testing) {
            for f in t.expected_failures.iter_mut().filter(|f| f.reason().is_none()) {
                if let Some(m) = R_XFAIL_REASON.captures(&f.message.clone()) {
                    f.message = m[1].into();
                    f.reason = Some(Some(m[2].into()));
                }
            }
        }
    }

    /// XCTest issues' call stacks (libsimswt writes each issue's), symbolicated and kept with the failure they belong
    /// to (by message and location); a failure without a location (a thrown error) gets the one Xcode gives it from the
    /// stack; XCTExpectFailure's matches in place of the console's
    pub fn issue_stacks(&mut self, path: &Path, keep: Option<&Path>, products: Option<&Path>, sym: &dyn Sym) {
        Self::split_reasons(&mut self.tests);
        let Some(text) = super::writer::read_text(path).filter(|t| !t.is_empty()) else { return };
        if let Some(k) = keep {
            let _ = std::fs::copy(path, k);
        }
        let recs: Vec<(Value, (String, String))> = text
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter_map(|e| {
                let t = objc_test(e["test"].as_str()?)?;
                Some((e, t))
            })
            .collect();
        let stacks = call_stacks(&recs.iter().map(|(e, _)| frames_of(&e.get("frames").cloned())).collect::<Vec<_>>(), products, sym);
        let mut taken: Vec<(usize, usize)> = vec![];
        for ((e, (cls, name)), st) in recs.iter().zip(stacks) {
            // XCTest names it -[Class test] here (no module): the test of that class name and method
            let Some(k) = self.by_key.iter().find(|(x, _)| x.1 == *name && short_class(&x.0) == cls).map(|x| x.1) else { continue };
            let frames = frames_of(&e.get("frames").cloned());
            let s = |k: &str| e[k].as_str().map(String::from);
            if e["expected"].as_bool() == Some(true) {
                let t = &mut self.tests[k];
                if !t.xfail_hook {
                    t.xfail_hook = true; // (the hook's list replaces the console's: the same, in order)
                    t.expected_failures.clear();
                }
                let mut f = Issue { file: s("file").filter(|x| !x.is_empty()), line: e["line"].as_i64(), message: s("message").unwrap_or_default(), reason: Some(s("reason")), ..Default::default() };
                if f.file.is_none() {
                    let loc = throw_location(&frames, products, sym);
                    (f.file, f.line) = loc.map_or((None, None), |(a, b)| (Some(a), Some(b)));
                }
                if symbolicated(&st) {
                    f.stack = Some(st);
                }
                self.tests[k].expected_failures.push(f);
                continue;
            }
            let msg = s("message").unwrap_or_default();
            let first = msg.split('\n').next().unwrap_or("");
            let ef = s("file").filter(|x| !x.is_empty());
            let i = self.tests[k].failures.iter().enumerate().position(|(i, x)| {
                !taken.contains(&(k, i)) && x.message.split('\n').next() == Some(first)
                    // (a thrown error's: the console line may have its location already)
                    && ef.as_ref().is_none_or(|f| x.file.as_deref().map(super::file_name) == Some(super::file_name(f)) && x.line == e["line"].as_i64())
            });
            let Some(i) = i else { continue };
            taken.push((k, i));
            let f = &mut self.tests[k].failures[i];
            f.time = e["time"].as_f64().or(f.time);
            f.issue_type = e["type"].as_i64().or(f.issue_type);
            if e["error"].is_object() {
                f.error = Some(ErrorInfo { domain: e["error"]["domain"].as_str().unwrap_or("").into(), code: e["error"]["code"].as_i64().unwrap_or(0), user_info: Default::default() });
            }
            if f.file.is_none() {
                if let Some((a, b)) = throw_location(&frames, products, sym) {
                    (f.file, f.line) = (Some(a), Some(b));
                }
            }
            if symbolicated(&st) {
                f.stack = Some(st);
            }
        }
        for t in &mut self.tests {
            if std::mem::take(&mut t.xfail_hook) {
                t.passed_expecting();
            }
        }
    }
}

impl Test {
    /// a passed test with expected failures is an expected failure (Xcode's verdict)
    fn passed_expecting(&mut self) {
        if self.result == "passed" && !self.expected_failures.is_empty() {
            self.result = "expected_failure".into();
        }
    }
}

/// libsimswt's frames ([path, offset(, address)] each) as a list
pub fn frames_of(v: &Option<Value>) -> Vec<Value> {
    v.as_ref().and_then(Value::as_array).cloned().unwrap_or_default()
}

// ---- Swift Testing's events (libsimswt: one JSON line per event, {"event": Event.Snapshot, "test": Test.Snapshot,
// "time"}, Swift Testing's own Codable encoding)

/// An expression's source code
fn st_source(e: &Value) -> String {
    if let Some(k) = e["kind"].as_object() {
        for v in k.values().filter(|v| v.is_object()) {
            for key in ["_0", "sourceCode"] {
                if let Some(s) = v[key].as_str() {
                    return s.into();
                }
            }
        }
    }
    e["sourceCode"].as_str().unwrap_or("").into()
}

/// an enum's case as Swift's Codable writes it ({"case": payload}): its name and payload
fn first_kind(v: &Value) -> (String, &Value) {
    v.as_object().and_then(|m| m.iter().next()).map_or((String::new(), &Value::Null), |(k, v)| (k.clone(), v))
}

/// a finished test's result by its issues
fn verdict(failures: &[Issue], expected: &[Issue]) -> String {
    match (failures.is_empty(), expected.is_empty()) {
        (false, _) => "failed",
        (_, false) => "expected_failure",
        _ => "passed",
    }
    .into()
}

/// An issue's text as Xcode 27.2 shows it: "Expectation failed: <expression>", then "<subexpression> → <value>" for
/// each whose value is not its own source, "Caught error: <error>", "Issue recorded", then ": <comment>"
pub fn st_issue_message(issue: &Value) -> String {
    let (k, v) = first_kind(&issue["kind"]);
    let mut msg = match k.as_str() {
        "expectationFailed" => {
            let x = &v["expectation"];
            let e = &x["evaluatedExpression"];
            let src = st_source(e);
            let mut lines = vec![format!(
                "Expectation failed: {}",
                match x["mismatchedErrorDescription"].as_str() {
                    Some(m) => format!("{m}: {src}"),
                    None => src,
                }
            )];
            for sub in e["_subexpressions"].as_array().into_iter().flatten() {
                let s = st_source(sub);
                match sub.get("runtimeValue").filter(|r| !r.is_null()) {
                    None => lines.push(format!("{s} → <not evaluated>")),
                    Some(rv) if rv["description"].as_str() != Some(&s) => lines.push(format!("{s} → {}", rv["description"].as_str().unwrap_or("None"))),
                    _ => {}
                }
            }
            lines.join("\n")
        }
        "errorCaught" => {
            let err = if v["error"].is_null() { &v["_0"] } else { &v["error"] };
            format!("Caught error: {}", err["description"].as_str().unwrap_or(""))
        }
        "timeLimitExceeded" => "Time limit was exceeded".into(),
        "confirmationMiscounted" => format!("Confirmation was confirmed {} time(s), but expected {}", super::py_str(&v["actual"]), super::py_str(&v["expected"])),
        "unconditional" => "Issue recorded".into(),
        "knownIssueNotRecorded" => "Known issue was not recorded".into(),
        "apiMisused" => "An API was misused".into(),
        "system" => "A system failure occurred".into(),
        "valueAttachmentFailed" => "Caught error while saving attachment".into(),
        "" => "Issue recorded".into(),
        k => k.into(),
    };
    let comments: Vec<&str> = issue["comments"].as_array().into_iter().flatten().filter_map(Value::as_str).filter(|c| !c.is_empty()).collect();
    if !comments.is_empty() {
        msg += &format!(": {}", comments.join("\n"));
    }
    msg
}

/// A runtime value as Xcode keeps it (TestValue): its label and children when Swift Testing has them
fn st_value(rv: &Value) -> Option<TestValue> {
    if rv.is_null() {
        return None;
    }
    let ti = &rv["typeInfo"];
    Some(TestValue {
        description: rv["description"].as_str().unwrap_or("").into(),
        debug: rv["debugDescription"].as_str().map(String::from),
        kind: ti["unqualifiedName"].as_str().map(String::from),
        full_type: ti["fullyQualifiedName"].as_str().map(String::from),
        is_collection: rv["isCollection"].as_bool().unwrap_or(false),
        label: rv["label"].as_str().map(String::from),
        children: rv["children"].as_array().map(|c| c.iter().filter_map(st_value).collect()),
    })
}

/// A failed expectation's expression (ActionTestFailureSummary.expression): source, value, subexpressions (one with
/// none of its own: its value's labelled children, as Xcode synthesizes them); None for any other issue
pub fn st_expression(issue: &Value) -> Option<Expression> {
    let e = &issue["kind"]["expectationFailed"]["expectation"]["evaluatedExpression"];
    if e.is_null() || e.as_object().is_some_and(|m| m.is_empty()) {
        return None;
    }
    fn conv(x: &Value) -> Expression {
        let mut subs: Vec<Value> = x["_subexpressions"].as_array().cloned().unwrap_or_default();
        if subs.is_empty() {
            subs = x["runtimeValue"]["children"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|c| c["label"].is_string())
                .map(|c| serde_json::json!({"kind": {"generic": {"_0": c["label"]}}, "runtimeValue": c}))
                .collect();
        }
        Expression { source: st_source(x), value: st_value(&x["runtimeValue"]), subexpressions: subs.iter().map(conv).collect() }
    }
    Some(conv(e))
}

fn st_seconds(instant: &Value) -> f64 {
    let c = &instant["suspending"];
    c["seconds"].as_f64().unwrap_or(0.0) + c["attoseconds"].as_f64().unwrap_or(0.0) / 1e18
}

fn hex_ids(ids: &Value) -> Option<String> {
    let v = ids.as_array().filter(|a| !a.is_empty())?;
    Some(v.iter().flat_map(|a| a["bytes"].as_array().into_iter().flatten()).map(|b| format!("{:02x}", b.as_u64().unwrap_or(0))).collect())
}

/// A test's (or suite's) display name, tags, bugs and comments
fn traits(snap: &Value) -> Traits {
    let mut tags: Vec<String> = snap["tags"].as_array().into_iter().flatten().filter_map(Value::as_str).map(|x| x.trim_start_matches('.').to_string()).collect();
    tags.sort();
    tags.dedup();
    let sv = |v: &Value| (!v.is_null()).then(|| super::py_str(v));
    let bugs = snap["associatedBugs"].as_array().into_iter().flatten().filter(|b| b.is_object()).map(|b| Bug { id: sv(&b["id"]), url: sv(&b["url"]), title: sv(&b["title"]) }).collect();
    let comments = snap["comments"].as_array().into_iter().flatten().filter_map(Value::as_str).filter(|c| !c.is_empty()).map(String::from).collect();
    Traits { display: Some(snap["displayName"].as_str().filter(|d| !d.is_empty()).map(String::from)), tags: Some(tags), bugs: Some(bugs), comments: Some(comments) }
}

/// Results from libsimswt's event lines: one per test function, identified as Xcode does (its suite path), class
/// "<Module>.<Suite>...", result, duration, failures, skips, known issues as expected failures (with their comment as
/// reason), a parameterized test's cases as its arguments. None when no event could be read.
pub fn swift_testing_results(lines: &[&str]) -> Option<Vec<Test>> {
    struct St {
        t: Test,
        cases: indexmap::IndexMap<String, (Case, Option<f64>)>,
        args: HashMap<String, Vec<CaseArg>>,
        start: Option<f64>,
    }
    let mut tests: indexmap::IndexMap<(String, Vec<String>), St> = indexmap::IndexMap::new();
    let mut suites: HashMap<(String, Vec<String>), Traits> = HashMap::new();
    let mut read = false;
    for ln in lines {
        let Ok(d) = serde_json::from_str::<Value>(ln) else { continue }; // (a line cut short: the process was killed)
        let Some(ev) = d.get("event").filter(|e| e.is_object()) else { continue };
        read = true;
        let tid = &ev["testID"];
        let comps: Vec<String> = tid["nameComponents"].as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect();
        let module = tid["moduleName"].as_str().unwrap_or("").to_string();
        let snap = &d["test"];
        let (k, payload) = first_kind(&ev["kind"]);
        // test functions only (a suite's snapshot has no parameters): a suite's display name and tags are kept
        if comps.is_empty() || (snap.get("parameters").is_none() && !comps.last().unwrap().ends_with(')')) {
            if !comps.is_empty() && snap.as_object().is_some_and(|m| !m.is_empty()) {
                suites.entry((module, comps)).or_insert_with(|| traits(snap));
            }
            continue;
        }
        let key = (module.clone(), comps.clone());
        if !tests.contains_key(&key) {
            if !["testStarted", "testSkipped", "testCaseStarted", "issueRecorded"].contains(&k.as_str()) {
                continue;
            }
            let suite = comps[..comps.len() - 1].to_vec();
            let loc = if snap["sourceLocation"].is_object() { &snap["sourceLocation"] } else { &tid["sourceLocation"] };
            let mut t = Test {
                class: std::iter::once(module.clone()).chain(suite.iter().cloned()).collect::<Vec<_>>().join("."),
                name: comps.last().unwrap().clone(),
                identifier: comps.join("/"),
                suite: Some(suite),
                swift_testing: true,
                result: "running".into(),
                source: Some(serde_json::json!({"file": loc["filePath"], "line": loc["line"]})),
                ..Default::default()
            };
            let tr = traits(snap);
            t.display_name = tr.display.flatten();
            t.tags = tr.tags.unwrap_or_default();
            t.bugs = tr.bugs.unwrap_or_default();
            t.comments = tr.comments.unwrap_or_default();
            let mut args = HashMap::new();
            for c in snap["testCases"].as_array().into_iter().flatten() {
                if let Some(h) = hex_ids(&c["id"]["argIDs"]) {
                    let a = c["arguments"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|a| {
                            let (pv, vv) = (&a["parameter"], &a["value"]);
                            let s = |v: &Value| v.as_str().unwrap_or("").to_string();
                            CaseArg {
                                label: s(&pv["firstName"]),
                                kind: s(&pv["typeInfo"]["unqualifiedName"]),
                                full_type: s(&pv["typeInfo"]["fullyQualifiedName"]),
                                value: s(&vv["description"]),
                                debug: s(&vv["debugDescription"]),
                                value_type: s(&vv["typeInfo"]["unqualifiedName"]),
                                value_full_type: s(&vv["typeInfo"]["fullyQualifiedName"]),
                                is_collection: vv["isCollection"].as_bool().unwrap_or(false),
                            }
                        })
                        .collect();
                    args.insert(h, a);
                }
            }
            tests.insert(key.clone(), St { t, cases: Default::default(), args, start: None });
        }
        let st = tests.get_mut(&key).unwrap();
        let case = hex_ids(&ev["testCaseID"]["argIDs"]).inspect(|h| {
            if !st.cases.contains_key(h) {
                let args = st.args.get(h).cloned().unwrap_or_default();
                let name = args.iter().map(|a| a.value.clone()).collect::<Vec<_>>().join(", ");
                st.cases.insert(h.clone(), (Case { name, id: h.clone(), args, result: "running".into(), ..Default::default() }, None));
            }
        });
        let now = st_seconds(&ev["instant"]);
        let time = d["time"].as_f64().filter(|x| *x != 0.0);
        match k.as_str() {
            "testStarted" => {
                st.start = Some(now);
                if let Some(t) = time {
                    st.t.started = Some(super::round(t, 6)); // wall clock (libsimswt's), where the bundle places it
                }
            }
            "testCaseStarted" if case.is_some() => {
                let c = st.cases.get_mut(case.as_ref().unwrap()).unwrap();
                c.1 = Some(now);
                if let Some(t) = time {
                    c.0.started = Some(super::round(t, 6));
                }
            }
            "testCaseEnded" if case.is_some() => {
                let (c, s) = st.cases.get_mut(case.as_ref().unwrap()).unwrap();
                c.result = verdict(&c.failures, &c.expected_failures);
                if let Some(s) = s {
                    c.duration = Some(super::round(now - *s, 6));
                }
            }
            "issueRecorded" => {
                let issue = &payload["_0"];
                if issue["severity"].as_object().is_some_and(|s| s.keys().any(|k| k != "error")) {
                    continue; // a warning: shown, does not fail the test
                }
                let loc = &issue["sourceContext"]["sourceLocation"];
                let mut f = Issue { message: st_issue_message(issue), ..Default::default() };
                if loc.as_object().is_some_and(|m| !m.is_empty()) {
                    f.file = loc["filePath"].as_str().map(String::from);
                    f.line = loc["line"].as_i64();
                }
                f.expression = st_expression(issue);
                f.frames = d.get("frames").filter(|v| v.as_array().is_some_and(|a| !a.is_empty())).cloned();
                let known = issue["isKnown"].as_bool() == Some(true);
                if known {
                    f.reason = Some(d["known"].as_str().filter(|x| !x.is_empty()).map(String::from));
                    // withKnownIssue's comment
                }
                let c = case.as_ref().and_then(|h| st.cases.get_mut(h)).map(|c| &mut c.0);
                if known {
                    if let Some(c) = c {
                        c.expected_failures.push(f.clone());
                    }
                    st.t.expected_failures.push(f);
                } else {
                    if let Some(c) = c {
                        c.failures.push(f.clone());
                    }
                    st.t.failures.push(f);
                }
            }
            "testSkipped" => {
                let info = &payload["_0"];
                st.t.result = "skipped".into();
                st.t.skip_message = Some(info["comment"].as_str().unwrap_or("").into());
                let loc = &info["sourceContext"]["sourceLocation"];
                st.t.skip_file = loc["filePath"].as_str().map(String::from);
                st.t.skip_line = loc["line"].as_i64();
                st.t.duration = Some(0.0);
            }
            "testEnded" => {
                if st.t.result != "skipped" {
                    st.t.result = verdict(&st.t.failures, &st.t.expected_failures);
                }
                if let Some(s) = st.start {
                    st.t.duration = Some(super::round(now - s, 6));
                }
            }
            _ => {}
        }
    }
    if !read {
        return None;
    }
    Some(
        tests
            .into_iter()
            .map(|((module, comps), st)| {
                let mut t = st.t;
                // each suite of its path: its display name and tags (the result bundle's groups have them)
                let tr: Vec<Traits> = (0..t.suite().len()).map(|i| suites.get(&(module.clone(), comps[..=i].to_vec())).cloned().unwrap_or_default()).collect();
                if tr.iter().any(|x| x.display().is_some() || !x.tags().is_empty()) {
                    t.suite_traits = tr;
                }
                t.arguments = st.cases.into_values().map(|c| c.0).collect();
                t
            })
            .collect(),
    )
}

/// Swift Testing's runs in a test process: how many started and ended, from libsimswt's event file read as it grows,
/// else (no libsimswt, or before its first event) from its console lines ("Test run started." / "Test run with ...")
pub struct SwtRuns {
    path: Option<std::path::PathBuf>,
    pos: u64,
    buf: Vec<u8>,
    ev: (u32, u32),
    con: (u32, u32),
}

impl SwtRuns {
    pub fn new(path: Option<&Path>) -> SwtRuns {
        SwtRuns { path: path.map(Into::into), pos: 0, buf: vec![], ev: (0, 0), con: (0, 0) }
    }

    pub fn line(&mut self, s: &str) {
        if R_ST_RUN_START.is_match(s) {
            self.con.0 += 1;
        } else if R_ST_RUN_END.is_match(s) {
            self.con.1 += 1;
        }
    }

    pub fn started(&self) -> bool {
        self.ev.0 > 0 || self.con.0 > 0
    }

    pub fn running(&self) -> bool {
        // (the event file once it has a run: its runEnded comes before the console's last line)
        let (s, e) = if self.ev.0 > 0 { self.ev } else { (self.con.0, self.con.1) };
        s > e
    }

    pub fn poll(&mut self) {
        let Some(p) = &self.path else { return };
        let Ok(mut f) = std::fs::File::open(p) else { return };
        use std::io::{Read, Seek};
        let mut b = vec![];
        if f.seek(std::io::SeekFrom::Start(self.pos)).and_then(|_| f.read_to_end(&mut b)).is_err() {
            return;
        }
        self.pos += b.len() as u64;
        self.buf.extend(b);
        while let Some(k) = self.buf.iter().position(|c| *c == b'\n') {
            let ln: Vec<u8> = self.buf.drain(..=k).collect();
            let s = String::from_utf8_lossy(&ln);
            if !s.contains("\"runStarted\"") && !s.contains("\"runEnded\"") {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(&s) {
                match first_kind(&v["event"]["kind"]).0.as_str() {
                    "runStarted" => self.ev.0 += 1,
                    "runEnded" => self.ev.1 += 1,
                    _ => {}
                }
            }
        }
    }
}

// ---- libsimshim's records of a test process (attachments/.raw-<stem>/: index.jsonl and the payloads,
// activities.jsonl, metrics.jsonl, tests.jsonl), or an IDE session's messages made into the same records

fn jsonl(p: &Path) -> Vec<Value> {
    std::fs::read_to_string(p).unwrap_or_default().lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

fn find_test(tests: &[Test], v: &Value, swift_too: bool) -> Option<usize> {
    let (cls, name) = objc_test(v["test"].as_str()?)?;
    tests.iter().position(|t| (swift_too || !t.swift_testing) && t.name == name && t.short_class() == cls)
}

/// The attachments libsimshim saved during a target's run, moved to attachments/<Class>.<test>/ and listed on their
/// tests (deleteOnSuccess ones of passed tests dropped, as Xcode); those added outside a test (class setUp) go to
/// attachments/_run/ and are returned
pub fn attachments(raw: &Path, tests: &mut [Test]) -> Vec<Attachment> {
    let base = raw.parent().map(std::path::PathBuf::from).unwrap_or_default();
    activities(raw, tests);
    start_times(raw, tests);
    metrics(raw, tests);
    let mut loose = vec![];
    let mut used = std::collections::HashSet::new();
    for e in jsonl(&raw.join("index.jsonl")) {
        let Some(file) = e["file"].as_str().filter(|f| !f.is_empty()) else { continue };
        let k = find_test(tests, &e, true);
        let lifetime = e["lifetime"]
            .as_i64()
            .map(|x| x.to_string())
            .or_else(|| e["lifetime"].as_str().filter(|s| !s.is_empty()).map(String::from));
        let delete_on_success = matches!(lifetime.as_deref(), Some("1" | "deleteOnSuccess"));
        if delete_on_success
            && k.is_some_and(|k| {
                ["passed", "expected_failure"].contains(&tests[k].result.as_str())
                    && !tests[k].failed_once()
            })
        {
            continue;
        }
        let folder = k.map_or("_run".to_string(), |k| format!("{}.{}", tests[k].short_class(), tests[k].name));
        let name = e["name"].as_str();
        let stem = Some(super::safe_name(name.unwrap_or(""))).filter(|s| !s.is_empty()).unwrap_or_else(|| format!("attachment-{}", e["seq"].as_i64().unwrap_or(0)));
        let ext = Path::new(file).extension().map(|x| format!(".{}", x.to_string_lossy())).unwrap_or_default();
        let mut dst = base.join(&folder).join(format!("{stem}{ext}"));
        let mut n = 1;
        while used.contains(&dst) || dst.exists() {
            n += 1;
            dst = base.join(&folder).join(format!("{stem}-{n}{ext}"));
        }
        used.insert(dst.clone());
        let _ = std::fs::create_dir_all(dst.parent().unwrap());
        if std::fs::rename(raw.join(file), &dst).is_err() {
            continue;
        }
        let item = Attachment {
            name: name.map(String::from),
            path: dst.display().to_string(),
            kind: e["uti"].as_str().map(String::from),
            from: e["from"].as_str().map(String::from),
            user_info: e["userInfo"].as_object().filter(|m| !m.is_empty()).map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
            issue: e["issue"].as_i64(),
            time: e["time"].as_f64().filter(|t| *t != 0.0),
            activity: e["activity"].as_str().filter(|a| !a.is_empty()).map(String::from),
            lifetime,
            ..Default::default()
        };
        match k {
            Some(k) => tests[k].attachments.push(item),
            None => loose.push(item),
        }
    }
    let _ = std::fs::remove_dir_all(raw);
    let _ = std::fs::remove_dir(&base); // (nothing was kept)
    loose
}

/// XCTest's activity tree of each test (activities.jsonl: every activity when it starts and when it finishes), in the
/// order they started; one never finished (a failing UI step's) keeps its start line
fn activities(raw: &Path, tests: &mut [Test]) {
    let mut per: indexmap::IndexMap<usize, indexmap::IndexMap<String, (Option<String>, Activity)>> = indexmap::IndexMap::new();
    for e in jsonl(&raw.join("activities.jsonl")) {
        let (Some(k), Some(u)) = (find_test(tests, &e, true), e["uuid"].as_str()) else { continue };
        let nodes = per.entry(k).or_default();
        if e["finish"].is_null() && nodes.contains_key(u) {
            continue;
        }
        let title = e["title"].as_str().filter(|t| !t.is_empty()).map(String::from).or_else(|| nodes.get(u).map(|n| n.1.title.clone())).unwrap_or_default();
        let a = Activity { uuid: u.into(), title, kind: e["type"].as_str().map(String::from), start: e["start"].as_f64(), finish: e["finish"].as_f64(), children: vec![] };
        nodes.insert(u.into(), (e["parent"].as_str().map(String::from), a));
    }
    for (k, nodes) in per {
        let mut order: Vec<&String> = nodes.keys().collect();
        order.sort_by(|a, b| nodes[*a].1.start.unwrap_or(0.0).partial_cmp(&nodes[*b].1.start.unwrap_or(0.0)).unwrap_or(std::cmp::Ordering::Equal));
        let mut children_of: HashMap<Option<&str>, Vec<&str>> = HashMap::with_capacity(order.len());
        for &u in &order {
            let parent = nodes[u].0.as_deref().filter(|&p| p != u.as_str() && nodes.contains_key(p));
            children_of.entry(parent).or_default().push(u.as_str());
        }
        fn build(
            u: &str,
            nodes: &indexmap::IndexMap<String, (Option<String>, Activity)>,
            children_of: &HashMap<Option<&str>, Vec<&str>>,
            depth: usize,
        ) -> Activity {
            let mut a = nodes[u].1.clone();
            if depth < 64 {
                if let Some(kids) = children_of.get(&Some(u)) {
                    a.children = kids.iter().map(|c| build(c, nodes, children_of, depth + 1)).collect();
                }
            }
            a
        }
        tests[k].activities = children_of
            .get(&None)
            .into_iter()
            .flatten()
            .map(|u| build(u, &nodes, &children_of, 0))
            .collect();
    }
}

/// When each XCTest test really ran (tests.jsonl: -[XCTestCase performTest:]'s start and end): its "started", and its
/// duration to the microsecond when it is the console's (rounded there to milliseconds)
fn start_times(raw: &Path, tests: &mut [Test]) {
    for e in jsonl(&raw.join("tests.jsonl")) {
        let Some(start) = e["start"].as_f64().filter(|s| *s != 0.0) else { continue };
        let Some(k) = find_test(tests, &e, false) else { continue };
        let exact = e["finish"].as_f64().map(|f| f - start);
        let precise = |d: &mut Option<f64>| {
            if let (Some(x), Some(v)) = (exact, *d) {
                if (x - v).abs() < 0.002 {
                    *d = Some(super::round(x.max(0.0), 6));
                }
            }
        };
        let t = &mut tests[k];
        if t.started.is_none() {
            t.started = Some(super::round(start, 6));
            if t.iterations.is_empty() {
                precise(&mut t.duration);
            }
        }
        // a repeated test: each run's start, in order
        if let Some(r) = t.iterations.iter_mut().find(|r| r.started.is_none()) {
            r.started = Some(super::round(start, 6));
            precise(&mut r.duration);
            if t.iter_now.is_none() {
                t.duration = Some(super::round(super::fsum(t.iterations.iter().map(|r| r.duration.unwrap_or(0.0))), 6));
            }
        }
    }
}

/// A performance test's metrics (metrics.jsonl: XCTest's measure {} values)
fn metrics(raw: &Path, tests: &mut [Test]) {
    for e in jsonl(&raw.join("metrics.jsonl")) {
        if let (Some(k), Ok(m)) = (find_test(tests, &e, false), serde_json::from_value::<Metric>(e.clone())) {
            tests[k].metrics.push(m);
        }
    }
}

/// a saved attachment payload's extension by its type (libsimshim's xct_ext())
fn payload_ext(t: &str) -> &'static str {
    match t {
        "public.png" => "png",
        "public.jpeg" => "jpg",
        "public.heic" => "heic",
        "public.tiff" => "tiff",
        "public.plain-text" | "public.utf8-plain-text" => "txt",
        "public.json" => "json",
        "com.apple.property-list" => "plist",
        "public.xml" => "xml",
        "public.html" => "html",
        "public.mpeg-4" => "mp4",
        "com.apple.quicktime-movie" => "mov",
        "public.zip-archive" | "com.pkware.zip-archive" => "zip",
        _ => "bin",
    }
}

fn test_of(ident: &Value) -> Option<String> {
    let c = ident["components"].as_array()?;
    (c.len() >= 2).then(|| format!("-[{} {}]", super::py_str(&c[c.len() - 2]), super::py_str(&c[c.len() - 1])))
}

/// IDE mode: what XCTest told the IDE (host/ideagent's events) as libsimshim's records in raw, in place of its own:
/// activities, metrics, attachments and their payloads. False without events.
pub fn ide_records(events: &Path, raw: &Path) -> bool {
    let lines = jsonl(events);
    if lines.is_empty() {
        return false;
    }
    let _ = std::fs::create_dir_all(raw);
    let when = |d: &Value| d["date"].as_f64().map(Value::from).unwrap_or(Value::Null);
    let (mut acts, mut mets, mut idx) = (vec![], vec![], vec![]);
    let mut opened: HashMap<String, Vec<String>> = HashMap::new();
    let mut parents: HashMap<String, Value> = HashMap::new();
    let mut issues_seen: HashMap<String, i64> = HashMap::new();
    let mut expected_issues_seen: HashMap<String, i64> = HashMap::new();
    let mut seq = 0;
    let mut attach = |a: &Value, test: &str, activity: Value, from: &str, issue: Value, idx: &mut Vec<Value>| {
        seq += 1;
        let p = &a["payload"];
        let data =
            if let Some(t) = p["text"].as_str() { Some(t.as_bytes().to_vec()) } else { p["base64"].as_str().and_then(|b| base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b).ok()) };
        let fname = format!("ide-{seq}.{}", payload_ext(a["uniformTypeIdentifier"].as_str().unwrap_or("")));
        if let Some(d) = &data {
            let _ = std::fs::write(raw.join(&fname), d);
        }
        idx.push(serde_json::json!({"test": test, "name": a["name"], "uti": a["uniformTypeIdentifier"], "activity": activity, "time": when(&a["timestamp"]), "lifetime": a["lifetime"],
            "from": from, "seq": seq, "file": if data.is_some() { Value::from(fname) } else { Value::Null }, "issue": issue, "userInfo": if a["userInfo"].is_object() { a["userInfo"].clone() } else { Value::Null }}));
    };
    for e in &lines {
        let (sel, args) = (e["sel"].as_str().unwrap_or(""), e["args"].as_array().map_or(&[][..], Vec::as_slice));
        let Some(test) = args.first().and_then(test_of) else { continue };
        let a1 = args.get(1).unwrap_or(&Value::Null);
        match sel {
            "_XCT_testCaseWithIdentifier:willStartActivity:" | "_XCT_testCaseWithIdentifier:didFinishActivity:" => {
                let done = sel.ends_with("didFinishActivity:");
                let u = a1["uuid"].as_str().unwrap_or("").to_string();
                // (an activity without a parent, a failed step's "Failed: ...": the one open when it started)
                let st = opened.entry(test.clone()).or_default();
                let mut parent = if a1["parentID"].is_string() { a1["parentID"].clone() } else { st.last().filter(|x| **x != u).map_or(Value::Null, |x| Value::from(x.clone())) };
                if !done {
                    st.push(u.clone());
                } else if let Some(k) = st.iter().position(|x| *x == u) {
                    st.remove(k);
                }
                if let Some(p) = parents.get(&u) {
                    parent = p.clone(); // (its finish: where it started)
                }
                parents.insert(u.clone(), parent.clone());
                acts.push(serde_json::json!({"test": test, "uuid": u, "parent": parent, "title": a1["title"], "type": a1["activityType"], "start": when(&a1["start"]), "finish": if done { when(&a1["finish"]) } else { Value::Null }}));
                if done {
                    for a in a1["attachments"].as_array().into_iter().flatten() {
                        attach(a, &test, Value::from(u.clone()), "activity", Value::Null, &mut idx);
                    }
                }
            }
            "_XCT_testCaseWithIdentifier:didRecordIssue:" | "_XCT_testWithIdentifier:didRecordIssue:" => {
                let n = issues_seen.entry(test.clone()).or_insert(0);
                let k = *n;
                *n += 1;
                for a in a1["attachments"].as_array().into_iter().flatten() {
                    attach(a, &test, Value::Null, "issue", Value::from(k), &mut idx);
                }
            }
            "_XCT_testCaseWithIdentifier:didRecordExpectedFailure:" => {
                let n = expected_issues_seen.entry(test.clone()).or_insert(0);
                let k = *n;
                *n += 1;
                for a in a1["issue"]["attachments"].as_array().into_iter().flatten() {
                    attach(a, &test, Value::Null, "expected-issue", Value::from(k), &mut idx);
                }
            }
            "_XCT_testCaseWithIdentifier:didMeasureMetric:file:line:" => {
                let g = |k: &str| a1[format!("_XCTPerfMetric{k}Key")].clone();
                mets.push(serde_json::json!({"test": test, "id": g("ID"), "name": g("Name"), "units": g("Units"), "values": g("Values"), "baselineName": g("BaselineName"),
                    "baselineAverage": g("BaselineAverage"), "maxPercentRegression": g("MaxPercentRegression"), "maxPercentRelativeStandardDeviation": g("MaxPercentRelativeStdDev"),
                    "maxRegression": g("MaxRegression"), "maxStandardDeviation": g("MaxStdDev"), "polarity": g("Polarity")}));
            }
            _ => {}
        }
    }
    for (name, rows) in [("activities.jsonl", acts), ("metrics.jsonl", mets), ("index.jsonl", idx)] {
        let _ = std::fs::write(raw.join(name), rows.iter().map(|r| format!("{r}\n")).collect::<String>());
    }
    true
}

/// text without its blank lines and trailing whitespace
fn solid(text: &str) -> String {
    text.split('\n').filter(|l| !l.trim().is_empty()).map(str::trim_end).collect::<Vec<_>>().join("\n")
}

fn apply_ide_issues(fs: &mut [&mut Issue], issues: &[Value]) {
    if fs.is_empty() || issues.is_empty() {
        return;
    }
    let pairs: Vec<(usize, &Value)> = if fs.len() == issues.len() {
        issues.iter().enumerate().collect()
    } else {
        let mut left: Vec<&Value> = issues.iter().collect();
        let mut out = vec![];
        for (k, f) in fs.iter().enumerate() {
            if let Some(i) = left.iter().position(|i| {
                let needle = solid(i["compactDescription"].as_str().unwrap_or(""));
                !needle.is_empty() && solid(&f.message).contains(&needle)
            }) {
                out.push((k, left.remove(i)));
            }
        }
        out
    };
    for (k, i) in pairs {
        let f = &mut fs[k];
        // XCTest's own text: the output's lines of it lose what ends it and its blank lines (and what the test printed
        // right after the issue is read as more lines of it)
        if let Some(m) = i["compactDescription"].as_str() {
            if !f.message.is_empty() && !m.trim().is_empty() && (solid(&f.message) + "\n").starts_with(&(solid(m) + "\n")) {
                f.message = m.into();
            }
        }
        f.detail = i["detailedDescription"].as_str().map(String::from).or(f.detail.take());
        if let Some(e) = Some(&i["error"]).filter(|e| e.is_object()).and_then(|e| serde_json::from_value::<ErrorInfo>(e.clone()).ok()) {
            f.error = Some(e);
        }
        f.activity = i["_activity"].as_str().map(String::from).or(f.activity.take());
    }
}

/// IDE mode: what the IDE learns of each issue that the output does not tell: its exact text, detailed description,
/// associated error, the activity it was recorded in; matched in the order XCTest recorded them (by message when the
/// counts differ)
pub fn ide_issues(events: &Path, tests: &mut [Test]) {
    let mut per: indexmap::IndexMap<(String, String, bool), Vec<Value>> = indexmap::IndexMap::new();
    let mut opened: HashMap<(String, String), Vec<String>> = HashMap::new();
    for e in jsonl(events) {
        let (sel, args) = (e["sel"].as_str().unwrap_or(""), e["args"].as_array().map_or(&[][..], Vec::as_slice));
        if args.len() < 2 || !args[1].is_object() {
            continue;
        }
        let c: Vec<String> = args[0]["components"].as_array().into_iter().flatten().map(super::py_str).collect();
        if c.len() < 2 {
            continue;
        }
        let key = (c[c.len() - 2].clone(), c[c.len() - 1].clone());
        let st = opened.entry(key.clone()).or_default();
        let u = args[1]["uuid"].as_str().unwrap_or("").to_string();
        match sel {
            "_XCT_testCaseWithIdentifier:willStartActivity:" => st.push(u),
            "_XCT_testCaseWithIdentifier:didFinishActivity:" => {
                if let Some(k) = st.iter().position(|x| *x == u) {
                    st.remove(k);
                }
            }
            "_XCT_testCaseWithIdentifier:didRecordIssue:" | "_XCT_testWithIdentifier:didRecordIssue:" => {
                let mut i = args[1].clone();
                i["_activity"] = st.last().map_or(Value::Null, |x| Value::from(x.clone()));
                per.entry((key.0, key.1, false)).or_default().push(i);
            }
            "_XCT_testCaseWithIdentifier:didRecordExpectedFailure:" if args[1]["issue"].is_object() => per.entry((key.0, key.1, true)).or_default().push(args[1]["issue"].clone()),
            _ => {}
        }
    }
    for ((cls, name, expected), issues) in per {
        let Some(t) = tests.iter_mut().find(|t| t.name == name && t.short_class() == cls) else { continue };
        {
            let mut refs: Vec<&mut Issue> = if expected { t.expected_failures.iter_mut().collect() } else { t.failures.iter_mut().collect() };
            apply_ide_issues(&mut refs, &issues);
        }
        if !t.iterations.is_empty() {
            let mut iter_refs: Vec<&mut Issue> = t
                .iterations
                .iter_mut()
                .flat_map(|r| if expected { r.expected_failures.iter_mut() } else { r.failures.iter_mut() })
                .collect();
            apply_ide_issues(&mut iter_refs, &issues);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(p: &mut Parser, ls: &[&str]) {
        for l in ls {
            assert!(p.line(l), "{l}");
        }
    }

    /// row 10: parameterized Swift Testing tests on the console
    #[test]
    fn console_parameterized() {
        let mut p = Parser::default();
        assert!(!p.line("\u{25c7} Test positive(x:) started."));
        feed(
            &mut p,
            &[
                "\u{2718} Test positive(x:) recorded an issue with 1 argument x \u{2192} 0 at GammaTests.swift:7:50: Expectation failed: x > 0",
                "\u{2718} Test positive(x:) with 2 test cases failed after 0.008 seconds with 1 issue.",
                "\u{2714} Test labelled(x:) with 2 test cases passed after 0.005 seconds.",
                "\u{2718} Test run with 2 tests in 0 suites failed after 0.013 seconds with 1 issue.",
            ],
        );
        let got: Vec<_> = p.tests.iter().map(|t| (t.name.as_str(), t.result.as_str(), t.failures.iter().map(|f| (f.file.clone().unwrap(), f.line.unwrap())).collect::<Vec<_>>())).collect();
        assert_eq!(got, vec![("positive(x:)", "failed", vec![("GammaTests.swift".to_string(), 7)]), ("labelled(x:)", "passed", vec![])]);
    }

    /// row 19: repetitions as Xcode 27.2's verdicts
    #[test]
    fn repetitions() {
        let log = "Test Case '-[L.FlakyTests testFlaky]' started (Iteration 1 of 3).\n/s/L.swift:29: error: -[L.FlakyTests testFlaky] : XCTAssertGreaterThan failed - fails on its first run\nTest Case '-[L.FlakyTests testFlaky]' failed (1.000 seconds).\nTest Case '-[L.FlakyTests testFlaky]' started (Iteration 2 of 3).\nTest Case '-[L.FlakyTests testFlaky]' passed (0.001 seconds).\nTest Case '-[L.LogicTests testSort]' started (Iteration 1 of 3).\nTest Case '-[L.LogicTests testSort]' passed (0.001 seconds).";
        let run = |mode| {
            let mut p = Parser::default();
            log.lines().for_each(|l| {
                p.line(l);
            });
            p.close(Some(mode));
            p.tests
        };
        let t = run("RunRetryOnFailure");
        assert_eq!(t[0].iterations.iter().map(|r| (r.iteration, r.result.as_str(), r.failures.len())).collect::<Vec<_>>(), vec![(1, "failed", 1), (2, "passed", 0)]);
        assert_eq!((t[0].result.as_str(), t[0].repetition.as_ref().unwrap().total), ("passed", Some(3)));
        assert_eq!(t[1].result, "passed");
        assert_eq!(run("FixedIterations")[0].result, "failed");
    }

    /// row 14: XCTExpectFailure and known issues on the console, reasons split
    #[test]
    fn console_expected_failures() {
        let mut p = Parser::default();
        feed(
            &mut p,
            &[
                "Test Case '-[DeltaTests.DeltaXCTests testBlock]' started.",
                "DeltaTests.swift:50: Expected failure in -[DeltaTests.DeltaXCTests testBlock]: failed - inside the blockReason: (block form)",
                "Test Case '-[DeltaTests.DeltaXCTests testBlock]' passed (0.009 seconds).",
                "\u{2501} Test thrown() recorded a known issue at DeltaTests.swift:29:24: Caught error: Oops()",
                "\u{2501} Test thrown() passed after 0.008 seconds with 1 known issue.",
            ],
        );
        Parser::split_reasons(&mut p.tests);
        let x = &p.tests[0].expected_failures[0];
        assert_eq!((p.tests[0].result.as_str(), x.message.as_str(), x.reason(), x.line), ("expected_failure", "failed - inside the block", Some("block form"), Some(50)));
        assert_eq!((p.tests[1].identifier.as_str(), p.tests[1].result.as_str()), ("SwiftTesting/thrown()", "expected_failure"));
    }

    fn ev(kind: &str, comps: &[&str], payload: Value, t: f64, test: Value, case: Option<Value>) -> String {
        let mut e = serde_json::json!({"instant": {"suspending": {"seconds": t as i64, "attoseconds": ((t % 1.0) * 1e18).round() as i64}}, "kind": {kind: payload}, "testID": {"moduleName": "GammaTests", "nameComponents": comps}});
        if let Some(c) = case {
            e["testCaseID"] = c;
        }
        serde_json::json!({"event": e, "test": test, "time": t}).to_string()
    }

    fn fn_(comps: &[&str], line: i64) -> Value {
        serde_json::json!({"name": comps.last(), "parameters": [], "id": {"nameComponents": comps}, "sourceLocation": {"filePath": "/p/G.swift", "line": line}, "testCases": [{"id": {"isStable": true}, "arguments": []}]})
    }

    fn expectation(src: &str, subs: &[(&str, Option<&str>)], comments: &[&str]) -> Value {
        let s: Vec<Value> = subs
            .iter()
            .map(|(a, b)| {
                let mut x = serde_json::json!({"kind": {"generic": {"_0": a}}, "_subexpressions": []});
                if let Some(b) = b {
                    x["runtimeValue"] = serde_json::json!({"description": b});
                }
                x
            })
            .collect();
        serde_json::json!({"sourceContext": {"sourceLocation": {"filePath": "/p/G.swift", "line": 18, "column": 26}}, "comments": comments, "isKnown": false, "severity": {"error": {}},
            "kind": {"expectationFailed": {"expectation": {"evaluatedExpression": {"kind": {"generic": {"_0": src}}, "runtimeValue": {"description": "false"}, "_subexpressions": s}}}}})
    }

    /// rows 11-12: libsimswt's events as results, Apple's issue texts
    #[test]
    fn swift_testing_events() {
        let arg = |hex: &str, v: &str| {
            serde_json::json!({"id": {"argIDs": [{"bytes": (0..hex.len() / 2).map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap()).collect::<Vec<_>>()}]},
            "arguments": [{"parameter": {"firstName": "x", "typeInfo": {"unqualifiedName": "Int"}}, "value": {"description": v, "typeInfo": {"unqualifiedName": "Int"}}}]})
        };
        let (a1, a0) = ("6b86b273ff34fce1", "5feceb66ffc86f38");
        let mut pos = fn_(&["positive(x:)"], 7);
        pos["testCases"] = serde_json::json!([arg(a1, "1"), arg(a0, "0")]);
        let c = |h: &str| Some(arg(h, "")["id"].clone());
        let mut ls = vec![];
        for (comps, line, t) in [(vec!["First", "same()"], 12, 1.0), (vec!["Second", "Inner", "same()"], 22, 3.0), (vec!["shared()"], 6, 4.0)] {
            ls.push(ev("testStarted", &comps, serde_json::json!({}), t, fn_(&comps, line), None));
            ls.push(ev("testEnded", &comps, serde_json::json!({}), t + 0.25, fn_(&comps, line), None));
        }
        let ck = fn_(&["Second", "check()"], 18);
        ls.push(ev("testStarted", &["Second", "check()"], serde_json::json!({}), 5.0, ck.clone(), None));
        ls.push(ev(
            "issueRecorded",
            &["Second", "check()"],
            serde_json::json!({"_0": expectation("Core.twice(1) == 3", &[("Core.twice(1)", Some("2")), ("3", Some("3"))], &[])}),
            5.1,
            ck.clone(),
            None,
        ));
        ls.push(ev("testEnded", &["Second", "check()"], serde_json::json!({}), 5.5, ck, None));
        ls.push(ev(
            "testSkipped",
            &["Second", "off()"],
            serde_json::json!({"_0": {"comment": "off on purpose", "sourceContext": {"sourceLocation": {"filePath": "/p/G.swift", "line": 19}}}}),
            6.0,
            fn_(&["Second", "off()"], 19),
            None,
        ));
        ls.push(ev("testStarted", &["positive(x:)"], serde_json::json!({}), 7.0, pos.clone(), None));
        ls.push(ev("testCaseStarted", &["positive(x:)"], serde_json::json!({}), 7.0, pos.clone(), c(a1)));
        ls.push(ev("testCaseEnded", &["positive(x:)"], serde_json::json!({}), 7.1, pos.clone(), c(a1)));
        ls.push(ev("testCaseStarted", &["positive(x:)"], serde_json::json!({}), 7.1, pos.clone(), c(a0)));
        ls.push(ev("issueRecorded", &["positive(x:)"], serde_json::json!({"_0": expectation("x > 0", &[("x", Some("0")), ("0", Some("0"))], &[])}), 7.2, pos.clone(), c(a0)));
        ls.push(ev("testCaseEnded", &["positive(x:)"], serde_json::json!({}), 7.3, pos.clone(), c(a0)));
        ls.push(ev("testEnded", &["positive(x:)"], serde_json::json!({}), 7.5, pos, None));
        ls.push("{\"event\": {\"kind\": {\"testStar".into());
        let refs: Vec<&str> = ls.iter().map(String::as_str).collect();
        let got = swift_testing_results(&refs).unwrap();
        assert_eq!(got.iter().map(|t| t.identifier.as_str()).collect::<Vec<_>>(), vec!["First/same()", "Second/Inner/same()", "shared()", "Second/check()", "Second/off()", "positive(x:)"]);
        assert_eq!((got[1].class.as_str(), got[1].suite().to_vec()), ("GammaTests.Second.Inner", vec!["Second".to_string(), "Inner".to_string()]));
        assert_eq!((got[2].class.as_str(), got[0].duration), ("GammaTests", Some(0.25)));
        assert_eq!(got[3].failures[0].message, "Expectation failed: Core.twice(1) == 3\nCore.twice(1) \u{2192} 2");
        assert_eq!((got[4].result.as_str(), got[4].skip_message.as_deref(), got[4].skip_line), ("skipped", Some("off on purpose"), Some(19)));
        let p = &got[5];
        assert_eq!(
            (p.result.as_str(), p.arguments.iter().map(|a| (a.name.as_str(), &a.id[..8], a.result.as_str(), a.failures.len())).collect::<Vec<_>>()),
            ("failed", vec![("1", "6b86b273", "passed", 0), ("0", "5feceb66", "failed", 1)])
        );
        assert!(swift_testing_results(&["{\"cut sh"]).is_none());
        assert_eq!(st_issue_message(&expectation("k() == 2", &[("k()", Some("1")), ("2", Some("2"))], &["with a comment"])), "Expectation failed: k() == 2\nk() \u{2192} 1: with a comment");
        let mut e = expectation("Oops.self", &[("Oops", None), ("self", None)], &[]);
        e["kind"]["expectationFailed"]["expectation"]["mismatchedErrorDescription"] = "an error was expected but none was thrown".into();
        assert_eq!(st_issue_message(&e), "Expectation failed: an error was expected but none was thrown: Oops.self\nOops \u{2192} <not evaluated>\nself \u{2192} <not evaluated>");
        assert_eq!(st_issue_message(&serde_json::json!({"kind": {"errorCaught": {"error": {"description": "Oops()"}}}, "comments": []})), "Caught error: Oops()");
        assert_eq!(st_issue_message(&serde_json::json!({"kind": {"unconditional": {}}, "comments": ["a note"]})), "Issue recorded: a note");
        let x = st_expression(&expectation("Core.twice(1) == 3", &[("Core.twice(1)", Some("2"))], &[])).unwrap();
        assert_eq!((x.source.as_str(), x.subexpressions[0].source.as_str()), ("Core.twice(1) == 3", "Core.twice(1)"));
        assert!(st_expression(&serde_json::json!({"kind": {"errorCaught": {}}})).is_none());
    }

    /// issue #110: a run stopped by a device error keeps what libsimswt wrote and the console's rows; a test that
    /// started and did not end fails with the error
    #[test]
    fn partial_run() {
        let d = std::env::temp_dir().join(format!("xct-partial-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let mut ls = vec![serde_json::json!({"event": {"kind": {"runStarted": {}}}}).to_string()];
        for (comps, t) in [(vec!["First", "same()"], 1.0), (vec!["shared()"], 2.0)] {
            ls.push(ev("testStarted", &comps, serde_json::json!({}), t, fn_(&comps, 1), None));
            ls.push(ev("testEnded", &comps, serde_json::json!({}), t + 0.25, fn_(&comps, 1), None));
        }
        ls.push(ev("testStarted", &["Second", "slow()"], serde_json::json!({}), 3.0, fn_(&["Second", "slow()"], 20), None));
        std::fs::write(d.join("e.jsonl"), ls.join("\n") + "\n").unwrap();
        let mut p = Parser::default();
        for l in ["Test Suite 'All tests' started at 2026-11-30 03:40:00.000.", "Test Case '-[GammaTests.Legacy testOld]' started.", "Test Case '-[GammaTests.Legacy testOld]' passed (0.010 seconds)."]
        {
            p.line(l);
        }
        struct No;
        impl Sym for No {
            fn symbolize(&self, _: &Path, o: &[i64]) -> Vec<Option<super::super::symbols::Loc>> {
                vec![None; o.len()]
            }
            fn names(&self, _: &Path, o: &[i64]) -> Vec<Option<String>> {
                vec![None; o.len()]
            }
            fn demangle(&self, _: &[String]) -> HashMap<String, String> {
                HashMap::new()
            }
        }
        p.swift_testing(&d.join("e.jsonl"), None, None, &No);
        p.finish("the run did not complete: the device did not answer (x)");
        let got: Vec<(&str, &str)> = p.tests.iter().map(|t| (t.name.as_str(), t.result.as_str())).collect();
        assert_eq!(got, vec![("testOld", "passed"), ("same()", "passed"), ("shared()", "passed"), ("slow()", "failed")]);
        assert!(p.tests[3].failures[0].message.contains("the device did not answer"));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// row 17: libsimshim's activities nested, attachments in theirs
    #[test]
    fn activity_tree() {
        let d = std::env::temp_dir().join(format!("xct-acts-{}", std::process::id()));
        let raw = d.join("attachments/.raw-UI");
        std::fs::create_dir_all(&raw).unwrap();
        let u: Vec<String> = (0..5).map(|i| format!("{i:08X}-0000-0000-0000-000000000000")).collect();
        let acts = [
            ("Checking existence", 2, Some(1), 10.2),
            ("Waiting 2.0s", 1, None, 10.1),
            ("Start Test at x", 0, None, 10.0),
            ("Requesting snapshot", 4, Some(3), 10.5),
            ("Collecting debug", 3, None, 10.4),
        ];
        let lines: String = acts
            .iter()
            .map(|(t, k, p, s)| {
                serde_json::json!({"test": "-[UITests.UITests testFail]", "uuid": u[*k], "parent": p.map(|p| u[p].clone()), "title": t, "start": s, "finish": s + 0.05}).to_string() + "\n"
            })
            .collect();
        std::fs::write(raw.join("activities.jsonl"), lines).unwrap();
        std::fs::write(raw.join("0.txt"), "x").unwrap();
        std::fs::write(raw.join("index.jsonl"), serde_json::json!({"test": "-[UITests.UITests testFail]", "name": "Debug description", "uti": "public.plain-text", "lifetime": 1, "from": "activity", "activity": u[1], "seq": 0, "file": "0.txt"}).to_string() + "\n").unwrap();
        let mut t = vec![Test { result: "failed".into(), ..Test::new("UITests.UITests", "testFail") }];
        attachments(&raw, &mut t);
        let tree: Vec<(&str, Vec<&str>)> = t[0].activities.iter().map(|n| (&n.title[..], n.children.iter().map(|c| &c.title[..]).collect())).collect();
        assert_eq!(tree, vec![("Start Test at x", vec![]), ("Waiting 2.0s", vec!["Checking existence"]), ("Collecting debug", vec!["Requesting snapshot"])]);
        assert_eq!(t[0].attachments[0].activity.as_deref(), Some(&u[1][..]));
        assert_eq!(t[0].attachments[0].lifetime.as_deref(), Some("1"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn attachments_preserve_lifetime_and_keep_flaky_retry_attachments() {
        let d = std::env::temp_dir().join(format!("xct-att-life-{}", std::process::id()));
        let raw = d.join("attachments/.raw-Flaky");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&raw).unwrap();
        for f in ["keep.txt", "clean_drop.txt", "flaky_keep.txt"] {
            std::fs::write(raw.join(f), f).unwrap();
        }
        let rows = [
            serde_json::json!({"test": "-[M.C testFail]", "name": "Keep", "uti": "public.plain-text", "lifetime": 0, "from": "test", "seq": 1, "file": "keep.txt"}),
            serde_json::json!({"test": "-[M.C testPass]", "name": "Drop", "uti": "public.plain-text", "lifetime": 1, "from": "test", "seq": 2, "file": "clean_drop.txt"}),
            serde_json::json!({"test": "-[M.C testFlaky]", "name": "Iter1Shot", "uti": "public.plain-text", "lifetime": 1, "from": "test", "seq": 3, "file": "flaky_keep.txt"}),
        ];
        std::fs::write(raw.join("index.jsonl"), rows.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
        let mut tests = vec![
            Test { result: "failed".into(), ..Test::new("M.C", "testFail") },
            Test { result: "passed".into(), ..Test::new("M.C", "testPass") },
            Test {
                result: "passed".into(),
                iterations: vec![
                    Iteration { iteration: 1, result: "failed".into(), ..Default::default() },
                    Iteration { iteration: 2, result: "passed".into(), ..Default::default() },
                ],
                ..Test::new("M.C", "testFlaky")
            },
        ];
        attachments(&raw, &mut tests);
        assert_eq!(tests[0].attachments.len(), 1);
        assert_eq!(tests[0].attachments[0].lifetime.as_deref(), Some("0"));
        assert!(tests[1].attachments.is_empty(), "deleteOnSuccess must be pruned for clean passing tests");
        assert_eq!(tests[2].attachments.len(), 1, "deleteOnSuccess must be kept when an earlier retry iteration failed");
        assert_eq!(tests[2].attachments[0].lifetime.as_deref(), Some("1"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn ide_records_and_issues_handle_expected_attachments_iterations_and_empty_compact() {
        let d = std::env::temp_dir().join(format!("xct-ide-fix-{}", std::process::id()));
        let raw = d.join("raw");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let evs = [
            serde_json::json!({
                "sel": "_XCT_testCaseWithIdentifier:didRecordExpectedFailure:",
                "args": [
                    {"components": ["C", "testBoth"]},
                    {"issue": {"compactDescription": "xfail", "attachments": [{"name": "xf", "uniformTypeIdentifier": "public.plain-text", "lifetime": 0, "payload": {"text": "x"}}]}}
                ]
            }),
            serde_json::json!({
                "sel": "_XCT_testCaseWithIdentifier:didRecordIssue:",
                "args": [
                    {"components": ["C", "testFlaky"]},
                    {"compactDescription": "", "detailedDescription": "empty-should-not-match"}
                ]
            }),
            serde_json::json!({
                "sel": "_XCT_testCaseWithIdentifier:didRecordIssue:",
                "args": [
                    {"components": ["C", "testFlaky"]},
                    {"compactDescription": "boom", "detailedDescription": "full boom detail"}
                ]
            }),
        ];
        let ev_path = d.join("events.jsonl");
        std::fs::write(&ev_path, evs.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
        assert!(ide_records(&ev_path, &raw));
        let idx = jsonl(&raw.join("index.jsonl"));
        assert_eq!(idx.len(), 1);
        assert_eq!(idx[0]["from"].as_str(), Some("expected-issue"));
        assert_eq!(idx[0]["issue"].as_i64(), Some(0));

        let mut tests = vec![Test {
            result: "passed".into(),
            failures: vec![Issue::new(Some("/a.swift".into()), Some(10), "boom")],
            iterations: vec![
                Iteration { iteration: 1, result: "failed".into(), failures: vec![Issue::new(Some("/a.swift".into()), Some(10), "boom")], ..Default::default() },
                Iteration { iteration: 2, result: "passed".into(), ..Default::default() },
            ],
            ..Test::new("M.C", "testFlaky")
        }];
        ide_issues(&ev_path, &mut tests);
        assert_eq!(tests[0].failures[0].detail.as_deref(), Some("full boom detail"));
        assert_eq!(tests[0].iterations[0].failures[0].detail.as_deref(), Some("full boom detail"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
