//! The result bundle's action log, as Xcode 27.2 keeps it: "Launch actions" (each install and launch), the coverage
//! steps, per target "Test target T" > the test process ("XCTestDemo (pid)": its whole output, the tests-passed
//! line) > "Run test suite ..." > "Run test case t()" (its own lines of the output, its summary line, its failures and
//! skip as messages); Swift Testing's suites beside XCTest's. Also the diagnostics' scheduling logs and session log names.
use super::bundle::{o, vb, vd, vi, vs, vso, vt, vto, Val};
use super::model::*;
use super::short_class;
use super::writer::{issue_url, py, read_text, skip_locations, text_doc, text_location, uid, Writer, RUN_NAME};
use anyhow::Result;
use regex_lite::Regex;
use std::path::Path;
use std::sync::LazyLock;

macro_rules! re {
    ($name:ident, $r:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($r).unwrap());
    };
}
re!(ALLOWANCE_LOG, r"^\S+ \S+ \S+\[\d+:\d+\] \[Default\] Test Case '-\[\S+ \S+\]' exceeded execution time allowance");
re!(SUITE_START, r"^Test Suite '(.+)' started at (\d{4}-\d\d-\d\d \d\d:\d\d:\d\d\.\d+)\.?$");
re!(SUITE_END, r"^Test Suite '(.+)' (passed|failed) at (\d{4}-\d\d-\d\d \d\d:\d\d:\d\d\.\d+)\.?$");
re!(EXECUTED, r"^\s+Executed (\d+) tests?, with (?:(\d+) tests? skipped and )?(\d+) failures? \((\d+) unexpected\)");
re!(ISSUE_LINE, r"^.*:\d+: (?:(?:error|warning): )?-\[");
re!(CASE_START, r"^Test Case '-\[(\S+) (\S+)\]' started(?: \(Iteration (\d+) of \d+\))?\.$");
re!(CASE_END, r"^Test Case '-\[(\S+) (\S+)\]' (passed|failed|skipped) \((\d+\.\d+) seconds\)\.$");
re!(CASE_STARTED, r"^Test Case '.*' started\.$");
re!(SUITE_STARTED, r"^Test Suite '.*' started at ");
re!(ALLOWANCE_LINE, r"^Test Case '.*' exceeded execution time allowance of ");
re!(SWT_RUN_END, r"^\S+ Test run with \d+ tests?\b.* (passed|failed)\b");

const RESTART_NOTE: &str = "Restarting after unexpected exit, crash, or test timeout; summary will include totals from previous launches.";
/// Xcode's note on each launch: how it gets the process's output
const CONSOLE_POLICY: &str = "Console logging policy: Mirror os_logs to std:err, and read stdio from File Descriptors";

/// lines x86Sim's own pieces print in a test process's output (libsimshim, the translator, dyld_sim's note)
pub fn x86sim_line(l: &str) -> bool {
    ["simshim: ", "arm64host: ", "a64: "].iter().any(|p| l.starts_with(p)) || l == "DYLD_SHARED_REGION=avoid not supported for simulator"
}

/// XCTest's os_log copy of its "exceeded execution time allowance" line
pub fn allowance_log(l: &str) -> bool {
    ALLOWANCE_LOG.is_match(l)
}

/// lines with their ends ("a\nb" -> ["a\n", "b"])
pub fn lines_keep(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').collect()
}

fn bare(l: &str) -> &str {
    l.strip_suffix('\n').unwrap_or(l)
}

fn message(kind: &str, title: &str, location: Option<Val>) -> Val {
    o! { "ActivityLogMessage", r#type = vs(kind), title = vs(title), shortTitle = vs(title), location = location, annotations = [] }
}

/// A launch's details: its arguments, then its environment
fn launch_details(env: &[String], args: &[String]) -> String {
    let mut details = if env.is_empty() { String::new() } else { format!("Environment variables:\n{}", env.join("\n")) };
    if !args.is_empty() {
        details = format!("Launch arguments:\n{}\n{details}", args.iter().map(|a| format!("{a}\n")).collect::<String>());
    }
    details
}

/// A target's runs as Xcode shows them: one, or each repetition run in a new process as a target of its own
pub fn run_views(t: &Target) -> Vec<Target> {
    if t.runs.len() < 2 {
        return vec![t.clone()];
    }
    t.runs
        .iter()
        .enumerate()
        .map(|(k, r)| Target {
            log: r.log.clone(),
            logs: vec![],
            pid: r.pid,
            session_log: r.session_log.clone(),
            process: r.process.clone().or(t.process.clone()),
            started: r.started,
            duration: r.duration.unwrap_or(0.0),
            rewrites: r.rewrites.clone(),
            tests: r.tests.clone(),
            launch: r.launch.clone(),
            launches: r.launch.clone().into_iter().collect(),
            runs: vec![],
            iteration_view: Some(k + 1),
            ..t.clone()
        })
        .collect()
}

/// Xcode's tests-passed line from XCTest's "Executed N tests, with S skipped and F failures (U unexpected)"
pub fn passed_string(c: [i64; 5]) -> String {
    let [n, skipped, failures, unexpected, expected] = c;
    // In XCTest's summary line, `failures` already includes `unexpected` exceptions; use `max` so neither real
    // XCTest counts (F >= U) double-subtract nor synthetic (F < U) inputs over-count passed tests.
    let mut out = format!("{n} test{} total, {} passed", if n == 1 { "" } else { "s" }, (n - skipped - failures.max(unexpected) - expected).max(0));
    if skipped != 0 {
        out += &format!(", {skipped} skipped");
    }
    if expected != 0 {
        out += &format!(", {expected} expected failure{}", if expected == 1 { "" } else { "s" });
    }
    if unexpected != 0 {
        out += &format!(", {unexpected} uncaught exception{}", if unexpected == 1 { "" } else { "s" });
    }
    out
}

fn log_time(ts: &str) -> Option<f64> {
    let (secs, frac) = ts.split_once('.')?;
    let base = super::writer::parse_local(secs)?;
    Some(base + format!("0.{frac}").parse::<f64>().ok()?)
}

#[derive(Clone, Debug, Default)]
pub struct LogMsg {
    kind: String,
    title: String,
    file: Option<String>,
    line: Option<i64>,
    /// a crash's failure: a location with no file
    bare_location: bool,
}

/// A suite or test case of the action log
#[derive(Clone, Debug, Default)]
pub struct LogNode {
    pub suite_kind: bool,
    title: String,
    suite: Option<String>,
    test: Option<String>,
    start: f64,
    duration: f64,
    output: String,
    summary: String,
    passed: String,
    messages: Vec<LogMsg>,
    children: Vec<LogNode>,
    pub counts: [i64; 5],
    skipped: bool,
    expected: bool,
    /// (the test, its repetition) a case's results come from; its base test; its summary so far
    of: Option<(usize, Option<usize>)>,
    tail: String,
}

fn failure_msgs(fs: &[Issue], kind: &str, bare_location: bool) -> Vec<LogMsg> {
    fs.iter()
        .map(|f| LogMsg {
            kind: kind.into(),
            title: if kind == "test expected failure" { format!("Expected failure: {}", f.message) } else { f.message.clone() },
            file: f.file.clone(),
            line: f.line,
            bare_location,
        })
        .collect()
}

/// XCTest's suites and test cases in a test process's output, nested as Xcode's action log nests them. A case's start
/// is when it ran (results' "started"), its failures and skip message from the results.
pub fn log_tree(text: &str, tests: &[Test], start: f64, skips: &std::collections::HashMap<(String, String), (String, i64)>) -> Vec<LogNode> {
    let by_name: std::collections::HashMap<(String, String), usize> =
        tests.iter().enumerate().filter(|(_, t)| !t.swift_testing).map(|(k, t)| ((t.short_class().to_string(), t.name.clone()), k)).collect();
    let outcome = |of: (usize, Option<usize>)| -> (f64, &[Issue], &[Issue], Option<&str>) {
        let t = &tests[of.0];
        match of.1.and_then(|k| t.iterations.get(k)) {
            Some(r) => (r.duration.unwrap_or(0.0), &r.failures, &r.expected_failures, r.skip_message.as_deref()),
            None => (t.duration.unwrap_or(0.0), &t.failures, &t.expected_failures, t.skip_message.as_deref()),
        }
    };
    // a test case that started and never ended (its process crashed or was stopped): its failure, no summary
    let crashed = |n: &mut LogNode| {
        n.summary.clear();
        n.tail.clear();
        if let Some(of) = n.of.take() {
            let (dur, fails, _, _) = outcome(of);
            n.duration = dur;
            n.messages.extend(failure_msgs(fails, "test failure", true));
        }
    };
    let mut roots: Vec<LogNode> = vec![];
    let mut stack: Vec<LogNode> = vec![];
    let attach = |n: LogNode, stack: &mut Vec<LogNode>, roots: &mut Vec<LogNode>| match stack.last_mut() {
        Some(p) => p.children.push(n),
        None => roots.push(n),
    };
    let lines = lines_keep(text);
    let mut clock = start;
    let mut pre = String::new();
    let mut i = 0;
    while i < lines.len() {
        let ln = lines[i];
        let bl = bare(ln);
        for n in stack.iter_mut() {
            n.output += ln;
        }
        if stack.is_empty() && roots.is_empty() && !SUITE_START.is_match(bl) {
            pre += ln;
        }
        if let Some(top) = stack.last_mut().filter(|n| !n.suite_kind) {
            top.tail = if ISSUE_LINE.is_match(bl) { String::new() } else { std::mem::take(&mut top.tail) + ln };
        }
        if let Some(m) = SUITE_START.captures(bl) {
            let first = stack.is_empty() && roots.is_empty();
            stack.push(LogNode {
                suite_kind: true,
                title: format!("Run test suite {}", &m[1]),
                suite: Some(m[1].into()),
                start: log_time(&m[2]).unwrap_or(clock),
                output: if first { pre.clone() } else { String::new() } + ln,
                ..Default::default()
            });
            i += 1;
            continue;
        }
        if let Some(m) = SUITE_END.captures(bl) {
            let name = &m[1];
            let in_suite = stack.iter().any(|n| n.suite_kind && n.suite.as_deref() == Some(name));
            if let Some(mut n) = stack.pop_if(|n| !n.suite_kind && in_suite) {
                // (a hung test's suite ended in the relaunch: the test never ended)
                if n.output.ends_with(ln) {
                    n.output.truncate(n.output.len() - ln.len());
                }
                crashed(&mut n);
                attach(n, &mut stack, &mut roots);
            }
            if let Some(mut n) = stack.pop_if(|n| n.suite_kind && n.suite.as_deref() == Some(name)) {
                let mut summary = ln.to_string();
                let nxt = lines.get(i + 1).copied().unwrap_or("");
                if let Some(e) = EXECUTED.captures(bare(nxt)) {
                    summary += nxt;
                    for x in stack.iter_mut() {
                        x.output += nxt;
                    }
                    n.output += nxt;
                    i += 1;
                    fn expected(n: &LogNode) -> i64 {
                        if n.suite_kind {
                            n.children.iter().map(expected).sum()
                        } else {
                            n.expected as i64
                        }
                    }
                    let g = |k: usize| e.get(k).and_then(|x| x.as_str().parse().ok()).unwrap_or(0);
                    n.counts = [g(1), g(2), g(3), g(4), expected(&n)];
                    n.passed = passed_string(n.counts);
                }
                n.summary = summary;
                if let Some(at) = log_time(&m[3]) {
                    n.duration = (at - n.start).max(0.0);
                    clock = at;
                }
                attach(n, &mut stack, &mut roots);
                i += 1;
                continue;
            }
        }
        if let Some(m) = CASE_START.captures(bl) {
            if let Some(mut n) = stack.pop_if(|n| !n.suite_kind) {
                // (the one before never ended: this start line is the next case's)
                if n.output.ends_with(ln) {
                    n.output.truncate(n.output.len() - ln.len());
                }
                crashed(&mut n);
                attach(n, &mut stack, &mut roots);
            }
            let cls = short_class(&m[1]).to_string();
            let base = by_name.get(&(cls.clone(), m[2].to_string())).copied();
            // a repetition: that run's own results
            let it = base.and_then(|b| m.get(3).and_then(|k| k.as_str().parse::<usize>().ok()).map(|k| k - 1).filter(|k| *k < tests[b].iterations.len()));
            let at = base.and_then(|b| it.map_or(tests[b].started, |k| tests[b].iterations[k].started)).unwrap_or(clock);
            let is_swift = base.map_or_else(
                || m[1].contains('.') || &m[1] == "SwiftTesting",
                |b| tests[b].class.contains('.') || tests[b].class == "SwiftTesting",
            );
            let tname = if m[2].contains('(') || !is_swift {
                m[2].to_string()
            } else {
                format!("{}()", &m[2])
            };
            stack.push(LogNode {
                title: format!("Run test case {tname}"),
                suite: Some(cls),
                test: Some(tname),
                start: at,
                output: ln.into(),
                of: base.map(|b| (b, it)),
                ..Default::default()
            });
            i += 1;
            continue;
        }
        if let Some(m) = CASE_END.captures(bl) {
            if let Some(mut n) = stack.pop_if(|n| !n.suite_kind) {
                n.summary = std::mem::take(&mut n.tail);
                n.duration = m[4].parse().unwrap_or(0.0);
                clock = n.start + n.duration;
                if let Some(of) = n.of.take() {
                    let (_, fails, xf, skip) = outcome(of);
                    n.expected = !xf.is_empty();
                    n.messages.extend(failure_msgs(xf, "test expected failure", false));
                    n.messages.extend(failure_msgs(fails, "test failure", false));
                    if &m[3] == "skipped" {
                        n.skipped = true;
                        let base = &tests[of.0];
                        let fl = skips.get(&(base.class.clone(), base.name.clone()));
                        let title = match skip.filter(|x| !x.is_empty()) {
                            Some(x) => format!("Test skipped - {x}"),
                            None => "Test skipped".into(),
                        };
                        n.messages.push(LogMsg {
                            kind: "test skipped".into(),
                            title,
                            file: fl.map(|x| x.0.clone()).filter(|f| !f.is_empty()),
                            line: fl.map(|x| x.1).filter(|l| *l != 0),
                            bare_location: false,
                        });
                    }
                }
                attach(n, &mut stack, &mut roots);
                i += 1;
                continue;
            }
        }
        i += 1;
    }
    // the process ended inside a suite (crash, timeout)
    while let Some(mut n) = stack.pop() {
        if !n.suite_kind {
            crashed(&mut n);
        }
        n.of = None;
        n.tail.clear();
        attach(n, &mut stack, &mut roots);
    }
    roots
}

/// Does the line name `name` after `word` ("(Test|Suite) <name>( |$)")
fn names(line: &str, word: &str, name: &str) -> bool {
    let pat = format!("{word} {name}");
    line.match_indices(&pat).any(|(k, _)| line[k + pat.len()..].is_empty() || line[k + pat.len()..].starts_with(' '))
}

/// Swift Testing's suites and tests in the action log, beside XCTest's "All tests": "Run test suite <Suite>" (nested;
/// tests-passed line over its tests), "Run test case <name>" (one per argument of a parameterized test): its console
/// lines (Swift Testing runs in parallel: from its first to its last line, others' between, as Xcode slices them)
pub fn swift_log_tree(text: &str, tests: &[Test], start: f64) -> Vec<LogNode> {
    let lines = lines_keep(text);
    enum Child {
        Suite(usize),
        Case(Box<LogNode>),
    }
    struct S {
        path: Vec<String>,
        display: Option<String>,
        node: LogNode,
        kids: Vec<Child>,
    }
    let mut suites: Vec<S> = vec![];
    let mut roots: Vec<Child> = vec![];
    fn suite(path: &[String], traits: &[Traits], suites: &mut Vec<S>, roots: &mut Vec<Child>, start: f64) -> usize {
        let disp = traits.get(path.len().saturating_sub(1)).and_then(|tr| tr.display()).filter(|d| !d.is_empty()).map(String::from);
        if let Some(k) = suites.iter().position(|x| x.path == path) {
            if suites[k].display.is_none() && disp.is_some() {
                suites[k].display = disp;
            }
            return k;
        }
        let name = path.last().cloned().unwrap_or_default();
        let parent = (path.len() > 1).then(|| suite(&path[..path.len() - 1], traits, suites, roots, start));
        suites.push(S { path: path.to_vec(), display: disp, node: LogNode { suite_kind: true, title: format!("Run test suite {name}"), suite: Some(name), start, ..Default::default() }, kids: vec![] });
        let k = suites.len() - 1;
        match parent {
            Some(p) => suites[p].kids.push(Child::Suite(k)),
            None => roots.push(Child::Suite(k)),
        }
        k
    }
    let marks = ['◇', '✔', '✘', '➜', '↳', '━', '\u{1007c8}', '\u{10105b}', '\u{100884}', '\u{10065f}', '\u{100135}'];
    for t in tests.iter().filter(|t| t.swift_testing) {
        let quoted_display = t.display_name.as_deref().filter(|d| !d.is_empty()).map(|d| format!("\"{d}\""));
        let own: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, l)| {
                let b = bare(l);
                (names(b, "Test", &t.name)
                    || names(b, "Suite", &t.name)
                    || quoted_display.as_deref().is_some_and(|q| names(b, "Test", q)))
                    && b.trim_start_matches('\u{200b}').trim_start().starts_with(&marks[..])
            })
            .map(|(k, _)| k)
            .collect();
        let mine = own.first().map(|a| lines[*a..=*own.last().unwrap()].to_vec()).unwrap_or_default();
        let cases: Vec<Option<&Case>> = if t.arguments.is_empty() { vec![None] } else { t.arguments.iter().map(Some).collect() };
        for a in cases {
            let r = a.map(|a| a.result.as_str()).filter(|r| !r.is_empty()).unwrap_or(&t.result);
            let mut n = LogNode {
                title: format!("Run test case {}", t.name),
                suite: t.suite().last().cloned(),
                test: Some(t.name.clone()),
                start: a.and_then(|a| a.started).or(t.started).unwrap_or(start),
                duration: a.map_or(t.duration, |a| a.duration).unwrap_or(0.0),
                output: mine.concat(),
                summary: mine.last().map(|x| x.to_string()).unwrap_or_default(),
                skipped: r == "skipped",
                ..Default::default()
            };
            n.messages.extend(failure_msgs(a.map_or(&t.expected_failures, |a| &a.expected_failures), "test expected failure", false));
            n.messages.extend(failure_msgs(a.map_or(&t.failures, |a| &a.failures), "test failure", false));
            if r == "skipped" {
                let title = match t.skip_message.as_deref().filter(|m| !m.is_empty()) {
                    Some(m) => format!("Test skipped: {m}"),
                    None => "Test skipped".into(),
                };
                n.messages.push(LogMsg { kind: "test skipped".into(), title, ..Default::default() });
            }
            if t.suite().is_empty() {
                roots.push(Child::Case(Box::new(n)));
            } else {
                let k = suite(t.suite(), &t.suite_traits, &mut suites, &mut roots, start);
                suites[k].kids.push(Child::Case(Box::new(n)));
            }
        }
        for k in 1..=t.suite().len() {
            let x = suite(&t.suite()[..k], &t.suite_traits, &mut suites, &mut roots, start);
            let c = &mut suites[x].node.counts;
            c[0] += 1;
            c[1] += (t.result == "skipped") as i64;
            c[2] += (t.result == "failed") as i64;
            c[4] += (!t.expected_failures.is_empty()) as i64;
        }
    }
    let run_start = lines.iter().position(|l| l.trim_start_matches('\u{200b}').starts_with("◇ Test run started."));
    let tops: Vec<usize> = roots.iter().filter_map(|c| if let Child::Suite(k) = c { Some(*k) } else { None }).collect();
    let mut order: Vec<(i64, usize, Vec<usize>)> = suites
        .iter()
        .enumerate()
        .map(|(k, x)| {
            let name = x.node.suite.clone().unwrap_or_default();
            let quoted_disp = x.display.as_deref().filter(|d| !d.is_empty()).map(|d| format!("\"{d}\""));
            let own: Vec<usize> = lines
                .iter()
                .enumerate()
                .filter(|(_, l)| {
                    ["started", "passed", "failed"].iter().any(|w| {
                        l.contains(&format!("Suite {name} {w}"))
                            || quoted_disp.as_deref().is_some_and(|q| l.contains(&format!("Suite {q} {w}")))
                    })
                })
                .map(|(k, _)| k)
                .collect();
            (own.last().map_or(-1, |x| *x as i64), k, own)
        })
        .collect();
    order.sort_by_key(|x| x.0);
    let mut prev_end = run_start;
    for (end, k, own) in order {
        let mut first = own.first().copied();
        if let Some(f) = first {
            if tops.contains(&k) && prev_end.is_some_and(|p| p < f) {
                first = prev_end;
            }
            let end = end as usize;
            suites[k].node.output = lines[first.unwrap()..=end].concat();
            suites[k].node.summary = lines[end].to_string();
            if tops.contains(&k) {
                prev_end = Some(end + 1);
            }
        }
        suites[k].node.passed = passed_string(suites[k].node.counts);
        // (its time from its children's as they are now: a suite sorted before its own inner ones keeps theirs as set)
        let times: Vec<(f64, f64)> = suites[k]
            .kids
            .iter()
            .map(|c| match c {
                Child::Case(n) => (n.start, n.duration),
                Child::Suite(x) => (suites[*x].node.start, suites[*x].node.duration),
            })
            .collect();
        if !times.is_empty() {
            let a = times.iter().map(|x| x.0).fold(f64::INFINITY, f64::min);
            suites[k].node.start = a;
            suites[k].node.duration = times.iter().map(|x| x.0 + x.1).fold(f64::NEG_INFINITY, f64::max) - a;
        }
    }
    fn build(c: Child, suites: &mut Vec<Option<S>>) -> LogNode {
        match c {
            Child::Case(n) => *n,
            Child::Suite(k) => {
                let s = suites[k].take().expect("suite");
                let mut n = s.node;
                n.children = s.kids.into_iter().map(|c| build(c, suites)).collect();
                n
            }
        }
    }
    let mut arena: Vec<Option<S>> = suites.into_iter().map(Some).collect();
    roots.into_iter().map(|c| build(c, &mut arena)).collect()
}

impl Writer<'_> {
    /// A test process's output as Xcode keeps it: without x86Sim's own lines; relaunched after a crash or a hang, the
    /// launches joined as Xcode 27.2 joins them
    pub fn output(t: &Target) -> String {
        if t.relaunched && t.logs.len() > 1 {
            return Self::output_of_launches(t, false);
        }
        Self::output_of(t.log.as_deref(), &t.rewrites())
    }

    pub fn output_of(log: Option<&str>, rw: &Env) -> String {
        let Some(text) = log.and_then(|l| read_text(Path::new(l))) else { return String::new() };
        let mut out = String::new();
        for ln in lines_keep(&text) {
            let b = bare(ln);
            if x86sim_line(b) || allowance_log(b) {
                continue;
            }
            match rw.get(b) {
                Some(n) => {
                    out += n;
                    out.push('\n');
                }
                None => out += ln,
            }
        }
        out
    }

    /// The launches' output after a relaunch (probe-crash, probe-hang): a crashed launch's up to its crashed test's
    /// start, a hung one's whole, each relaunch's from after its suites' starts. console: as the diagnostics'
    /// StandardOutputAndStandardError.txt has them: each relaunch whole, xcodebuild's restart note before its first suite
    pub fn output_of_launches(t: &Target, console: bool) -> String {
        let mut parts: Vec<String> = vec![];
        for (k, log) in t.logs.iter().enumerate() {
            let text = Self::output_of(Some(log), &t.rewrites());
            let mut ls: Vec<String> = lines_keep(&text).into_iter().map(String::from).collect();
            if k + 1 < t.logs.len() && !console && !ls.iter().any(|x| ALLOWANCE_LINE.is_match(x)) {
                if let Some(last) = ls.iter().rposition(|x| CASE_STARTED.is_match(bare(x))) {
                    ls.truncate(last + 1);
                }
            }
            if k > 0 && console {
                let first = ls.iter().position(|x| SUITE_STARTED.is_match(x)).unwrap_or(ls.len());
                ls.splice(first..first, ["\n".to_string(), format!("{RESTART_NOTE}\n"), "\n".to_string()]);
            } else if k > 0 {
                if let Some(last) = ls.iter().rposition(|x| SUITE_STARTED.is_match(x)) {
                    ls.drain(..=last);
                }
            }
            parts.extend(ls);
        }
        parts.concat()
    }

    /// The target's part of the action log: "Test target T" > a section per test process (parallel workers: each)
    pub fn log_section(&mut self, t: &Target, start: f64) -> Result<Val> {
        let views: Vec<Target> = if t.workers.len() > 1 && t.workers.iter().all(|w| w.log.is_some()) {
            t.workers
                .iter()
                .map(|w| Target {
                    log: w.log.clone(),
                    logs: vec![],
                    pid: w.pid,
                    session_log: w.session_log.clone(),
                    process: w.process.clone().or(t.process.clone()),
                    rewrites: w.rewrites.clone(),
                    tests: w.tests.iter().filter_map(|k| t.tests.get(*k).cloned()).collect(),
                    duration: w.duration.unwrap_or(t.duration),
                    ..t.clone()
                })
                .collect()
        } else {
            vec![t.clone()]
        };
        let subs = views.iter().map(|v| self.worker_section(v, start)).collect::<Result<Vec<_>>>()?;
        Ok(o! {
            "ActivityLogUnitTestSection", domainType = vs("com.apple.dt.unit.cocoaUnitTest"), title = vs(format!("Test target {}", t.name)), startTime = vt(start), duration = vd(t.duration),
            result = vs("succeeded"), subsections = subs, messages = [], attachments = [], wasSkipped = vb(false)
        })
    }

    /// A test process's section. Xcode's sections say the run happened: "succeeded" even when its process crashed.
    fn worker_section(&mut self, tg: &Target, start: f64) -> Result<Val> {
        let mut out = Self::output(tg);
        let tests = &tg.tests;
        let suites = log_tree(&out, tests, start, &skip_locations(&super::writer::logs_of(tg)));
        let tops: Vec<&LogNode> = suites.iter().filter(|n| n.suite_kind).collect();
        let swift = swift_log_tree(&out, tests, start);
        let sum = |cs: Vec<[i64; 5]>| {
            passed_string(cs.iter().fold([0; 5], |mut a, c| {
                (0..5).for_each(|k| a[k] += c[k]);
                a
            }))
        };
        let mut passed = match tops.first() {
            Some(top) => top.passed.clone(),
            None => format!("{} test{} total, {} passed", tests.len(), if tests.len() == 1 { "" } else { "s" }, tests.iter().filter(|x| x.result == "passed").count()),
        };
        if tops.len() > 1 {
            // (a parallel worker: the classes' suites at the top, no "All tests"; Xcode counts them all)
            passed = sum(tops.iter().map(|n| n.counts).collect());
        }
        if !swift.is_empty() {
            // Xcode counts the XCTest top suite(s) and Swift Testing's top-level suites (not free functions)
            passed = sum(tops.iter().map(|t| t.counts).chain(swift.iter().filter(|n| n.suite_kind).map(|n| n.counts)).collect());
        }
        let mut subs = vec![];
        for n in suites.iter().chain(&swift) {
            subs.push(self.log_node(n));
        }
        let mut msgs = vec![];
        if let Some(sf) = tg.system_failure.as_ref().filter(|_| tests.iter().all(|x| x.system)) {
            // the runner ended before it connected: the error is the process's output and its message
            let line = format!("{} ({})", sf.name, sf.message);
            out = line.clone();
            passed = "0 tests total, 0 passed".into();
            msgs.push(message("error", &line, None));
        }
        if tg.session_log.is_some() {
            // Xcode: where it writes the session log (in the bundle's staging area; action 2 after a separate build)
            let n = if self.s.build_action.as_deref() == Some("separate") && self.s.build.is_some() { 2 } else { 1 };
            let (a, b2) = self.diag_dirs(&tg.name, tg.configuration.as_ref(), tg.iteration_view.unwrap_or(1));
            let sess = format!("{}/Staging/{n}_Test/Diagnostics/{a}/{b2}/{}", self.fin.display(), Self::session_name(&tg.name, tg.started));
            subs.insert(
                0,
                o! {
                    "ActivityLogCommandInvocationSection", domainType = vs("com.apple.dt.IDE.UnitTestLogSection"), title = vs("Writing diagnostic log for test runner launch."), startTime = vt(start),
                    duration = vd(0.0), result = vs("succeeded"), subsections = [], attachments = [], commandDetails = vs(&sess), emittedOutput = vs(""),
                    exitCode = vi(0), messages = vec![message("notice", &sess, Some(text_doc(format!("file://{}", super::quote(&sess, "/")))))]
                },
            );
        }
        let runnable = tg.runnable.clone();
        let uti = runnable.as_ref().map(|r| vs(if r.ends_with(".app") { "com.apple.application-bundle" } else { "public.unix-executable" }));
        // (a parallel worker that got no tests: no output at all, Xcode 27.2)
        let emitted = (!out.is_empty() || tg.workers.is_empty()).then(|| vs(worker_output(&out)));
        Ok(o! {
            "ActivityLogUnitTestSection", domainType = vs("com.apple.dt.IDE.UnitTestLogSection.Worker"),
            title = vs(format!("{} ({})", tg.process.clone().unwrap_or(tg.name.clone()), tg.pid.unwrap_or(0))), startTime = vt(start), duration = vd(tg.duration), result = vs("succeeded"),
            subsections = subs, messages = msgs, attachments = [], emittedOutput = emitted, testsPassedString = vs(passed), wasSkipped = vb(false), runnablePath = vso(runnable), runnableUTI = uti
        })
    }

    fn log_node(&mut self, n: &LogNode) -> Val {
        let mut first = None;
        let msgs: Vec<Val> = n
            .messages
            .iter()
            .map(|m| {
                let loc = match &m.file {
                    Some(f) => {
                        let u = issue_url(f, m.line);
                        first = first.take().or(Some(u.clone()));
                        Some(text_doc(u))
                    }
                    None if m.bare_location => Some(text_doc(String::new())),
                    None => None,
                };
                message(&m.kind, &m.title, loc)
            })
            .collect();
        // Xcode 27.2: a test case's section has a location once an earlier run of the same test failed somewhere
        let key = (!n.suite_kind).then(|| (n.suite.clone(), n.test.clone()));
        let known = key.as_ref().and_then(|k| self.learned.get(k).cloned());
        if let (Some(k), Some(f)) = (key, first) {
            self.learned.entry(k).or_insert(f);
        }
        let kids: Vec<Val> = n.children.iter().map(|c| self.log_node(c)).collect();
        let mut v = o! {
            "ActivityLogUnitTestSection", domainType = vs("com.apple.dt.IDE.UnitTestLogSection"), title = vs(&n.title), startTime = vt(n.start), duration = vd(n.duration), result = vs("succeeded"),
            subsections = kids, messages = msgs, attachments = [], emittedOutput = vs(&n.output), summary = vs(&n.summary), suiteName = vso(n.suite.clone()), wasSkipped = vb(n.skipped)
        };
        let o = v.obj_mut();
        if n.suite_kind {
            o.set("testsPassedString", vs(&n.passed));
        } else {
            if let Some(tn) = &n.test {
                o.set("testName", vs(tn));
            }
            if let Some(k) = known {
                o.set("location", text_doc(k));
            }
        }
        v
    }

    /// (start, end) of every "Launch <bid>" activity of the target's tests
    fn app_launches(t: &Target, bid: &str) -> Vec<(f64, f64)> {
        fn walk(ns: &[Activity], title: &str, out: &mut Vec<(f64, f64)>) {
            for n in ns {
                if let Some(st) = n.start.filter(|_| n.title == title) {
                    out.push((st, n.finish.unwrap_or(st)));
                }
                walk(&n.children, title, out);
            }
        }
        let mut out = vec![];
        let title = format!("Launch {bid}");
        t.tests.iter().for_each(|x| walk(&x.activities, &title, &mut out));
        out
    }

    fn launches(t: &Target) -> Vec<&Launch> {
        if t.launches.is_empty() {
            t.launch.iter().collect()
        } else {
            t.launches.iter().collect()
        }
    }

    /// Xcode's "Launch actions": per test target the device, the install of its host and the launch of its test
    /// process (its environment, path and pid); each launch of a UI test's app
    pub fn launch_actions(&mut self, targets: &[Target]) -> Option<Val> {
        let di = &self.di;
        let dev: Vec<String> = vec![
            format!("Platform: {}", di.pdesc),
            format!("Device Identifier: {}", di.udid),
            if di.build.is_empty() { format!("Operating System Version: {}", di.version) } else { format!("Operating System Version: {} ({})", di.version, di.build) },
            if di.code.is_empty() { format!("Model: {}", di.model) } else { format!("Model: {} ({})", di.model, di.code) },
            format!("Target Architecture: {}", di.arch),
        ];
        let notes = |ls: &[String]| -> Vec<Val> { ls.iter().map(|x| message("notice", x, None)).collect() };
        let section = |title: String, start: f64, dur: f64, details: String, msgs: Vec<Val>| {
            o! {
                "ActivityLogCommandInvocationSection", domainType = vs("com.apple.dt.IDE.LogSection"), title = vs(title), startTime = vt(start), duration = vd(dur), result = vs("succeeded"),
                subsections = [], attachments = [], commandDetails = vs(details), emittedOutput = vs(""), exitCode = vi(0), messages = msgs
            }
        };
        let installing = |at: f64, dur: f64| section("Installing built products".into(), at, dur, String::new(), notes(&[format!("Installing on {}", di.name), "Successfully installed".into()]));
        // "Launching <bid>", from, launched, its pid, the console policy
        let launching = |bid: &str, path: &str, name: &str, pid: Option<i64>| {
            let mut m = vec![format!("Launching {bid}"), format!("Launching from {path}"), format!("Successfully launched {name}")];
            m.extend(pid.map(|p| format!("Process with pid {p} launched")));
            m.push(CONSOLE_POLICY.into());
            notes(&m)
        };
        let mut subs = vec![];
        for tg in targets {
            let lns = Self::launches(tg);
            for (k, ln) in lns.iter().enumerate() {
                let start = ln.time;
                // Xcode installs before every launch (a logic test's: nothing)
                let ins = ln.install.clone().filter(|v| v.len() == 2).unwrap_or(vec![start, start]);
                let env: Vec<String> = ln.env.iter().filter(|(k, _)| !k.starts_with("X86SIM_")).map(|(k, v)| format!("{k}={v}")).collect();
                let mut args = ln.args.clone();
                if args.ends_with(&["-DisableDiagnosticScreenshots".to_string(), "YES".to_string()]) {
                    args.truncate(args.len() - 2); // (x86sim test's own, not Xcode's)
                }
                // (always an environment: x86sim test's launches have one)
                let details = launch_details(&[env.join("\n")], &args);
                let msgs = launching(ln.bid.as_deref().unwrap_or(&tg.name), &ln.path, &tg.name, ln.pid);
                let kids = vec![installing(ins[0], ins[1] - ins[0]), section(format!("Launching {}", tg.name), start, ln.duration, details, msgs)];
                let first = start.min(ins[0]);
                subs.push(o! {
                    "ActivityLogSection", domainType = vs("com.apple.dt.IDE.LogSection"), title = vs(format!("Launch {}", tg.name)), startTime = vt(first), duration = vd(start + ln.duration - first),
                    result = vs("succeeded"), subsections = kids, messages = notes(&dev), attachments = []
                });
                // each launch of the app under test (XCUIApplication: the tests' "Launch <bundle id>" activities), once
                let Some(tgt) = ln.target.as_ref().filter(|_| k + 1 == lns.len()) else { continue };
                let app = Path::new(&tgt.path).file_stem().map(|x| x.to_string_lossy().into_owned()).unwrap_or_default();
                let pids = tg.app_output.as_ref().map(|a| a.pids.clone()).unwrap_or_default();
                let ide: Vec<&IdeLaunch> = tg.ide_launches.iter().filter(|x| x.bid.as_deref() == Some(&tgt.bid)).collect();
                let mut ls = Self::app_launches(tg, &tgt.bid);
                ls.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                for (k, x) in ls.into_iter().enumerate() {
                    let pid = pids.get(k).copied().flatten();
                    // (this launch's own environment and arguments: XCUIApplication's, the IDE session's request)
                    let mut env = tgt.env.clone();
                    let mut largs = vec![];
                    if let Some(r) = ide.get(k) {
                        env.extend(r.shown_env.clone().unwrap_or_default());
                        largs = r.args.clone();
                    }
                    let env: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
                    let details = launch_details(&env, &largs);
                    let kids = vec![installing(x.0, 0.0), section(format!("Launching {app}"), x.0, x.1 - x.0, details, launching(&tgt.bid, &tgt.path, &app, pid))];
                    subs.push(o! {
                        "ActivityLogSection", domainType = vs("com.apple.dt.IDE.LogSection"), title = vs(format!("Launch {app}")), startTime = vt(x.0), duration = vd(x.1 - x.0),
                        result = vs("succeeded"), messages = notes(&dev), attachments = [], subsections = kids
                    });
                }
            }
        }
        if subs.is_empty() {
            return None;
        }
        let with: Vec<&Launch> = targets.iter().flat_map(Self::launches).collect();
        if with.is_empty() {
            return None;
        }
        let t0 = with
            .iter()
            .map(|l| l.install.as_ref().and_then(|v| v.first().copied()).map_or(l.time, |ins| l.time.min(ins)))
            .fold(f64::INFINITY, f64::min);
        let t1 = with.iter().map(|l| l.time + l.duration).fold(f64::NEG_INFINITY, f64::max);
        Some(o! {
            "ActivityLogSection", domainType = vs("Xcode.IDEActivityLogDomainType.LaunchLog"), title = vs("Launch actions"), startTime = vt(t0), duration = vd((t1 - t0).max(0.0)), result = vs("succeeded"),
            subsections = subs, messages = [], attachments = []
        })
    }

    /// Xcode's "Downloading profiles for <process> from N directories": each instrumented process with a profile
    /// directory per launch, the ones launched fewest times first
    fn profile_sources(targets: &[Target]) -> Vec<(String, usize)> {
        let mut counts: indexmap::IndexMap<String, usize> = indexmap::IndexMap::new();
        for t in targets {
            let lns = Self::launches(t);
            let Some(ln) = lns.last() else { continue };
            *counts.entry(ln.bid.clone().unwrap_or("xctest command-line tool".into())).or_default() += lns.len();
            if let Some(tg) = &ln.target {
                let pids = t.app_output.as_ref().map_or(0, |a| a.pids.len());
                let n = if pids > 0 { pids } else { Self::app_launches(t, &tg.bid).len() };
                if n > 0 {
                    *counts.entry(tg.bid.clone()).or_default() += n;
                }
            }
        }
        let mut v: Vec<(usize, (String, usize))> = counts.into_iter().enumerate().collect();
        v.sort_by_key(|(k, (_, n))| (*n, *k));
        v.into_iter().map(|x| x.1).collect()
    }

    /// Xcode's "Generating coverage report" steps: the profiles, their merge, the files with line coverage, a product each
    pub fn coverage_log(&self, cov: Option<&Coverage>, targets: &[Target]) -> Option<Val> {
        let cov = cov.filter(|c| c.started.is_some() && !c.products.is_empty())?;
        let notes = |ls: Vec<String>| -> Vec<Val> { ls.iter().map(|x| message("notice", x, None)).collect() };
        let step = |title: String, a: f64, z: f64, msgs: Vec<String>, details: bool| {
            let mut v = o! {
                "ActivityLogSection", domainType = vs("com.apple.dt.IDE.UnitTestLogSection.Coverage"), title = vs(title), startTime = vt(a), duration = vd((z - a).max(0.0)), result = vs("succeeded"),
                subsections = [], attachments = [], messages = notes(msgs)
            };
            if details {
                // (Xcode 27.2: the merge step is a plain section, no test details)
                let o = v.obj_mut();
                o.t = "ActivityLogUnitTestSection";
                o.set("wasSkipped", vb(false));
            }
            v
        };
        let t0 = cov.started.unwrap_or(0.0);
        let (tm, t1) = (cov.merged.unwrap_or(t0), cov.finished.unwrap_or(t0));
        let mut files: Vec<&str> = cov.products.iter().flat_map(|p| p.files.iter().map(|f| f.file.as_str())).collect();
        files.sort();
        files.dedup();
        let ver = cov.profdata_version.as_ref().map(|v| format!(" ({v})")).unwrap_or_default();
        let dl: Vec<String> = Self::profile_sources(targets).into_iter().map(|(k, n)| format!("Downloading profiles for {k} from {n} director{}", if n == 1 { "y" } else { "ies" })).collect();
        // (parallel workers ran on a clone: Xcode downloads the profiles from it)
        let dev = targets.iter().flat_map(|t| &t.workers).find_map(|w| w.device.clone()).unwrap_or(self.di.name.clone());
        let n = cov.profiles.unwrap_or(0);
        let subs = vec![
            step(format!("Downloading profiles from {dev}"), t0, t0, dl, true),
            step(format!("Merging {n} profile{} using llvm-profdata{ver}", if n == 1 { "" } else { "s" }), t0, tm, vec![], false),
            step("Pre-processing target built products".into(), tm, tm, vec![], true),
            step("Processing source file data".into(), tm, t1, vec![format!("Archived line-level coverage for {} file(s):\n{}", files.len(), files.join("\n"))], true),
            step("Generating target entries".into(), t1, t1, cov.products.iter().map(|p| format!("Generating entry for target {}", p.name)).collect(), true),
        ];
        Some(o! {
            "ActivityLogUnitTestSection", domainType = vs("com.apple.dt.IDE.UnitTestLogSection.Coverage"), title = vs("Generating coverage report"), startTime = vt(t0),
            duration = vd((t1 - t0).max(0.0)), result = vs("succeeded"), subsections = subs, messages = [], attachments = [], wasSkipped = vb(false)
        })
    }

    /// Xcode's name for a target's session log: Session-<Target>-<YYYY-MM-DD_HHMMSS>-<6 letters>.log
    pub fn session_name(name: &str, started: Option<f64>) -> String {
        use base64::Engine;
        use sha2::Digest;
        let when = super::strftime(started.filter(|x| *x != 0.0).unwrap_or_else(super::now), "%Y-%m-%d_%H%M%S", false);
        let tag = base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(format!("{name} {when}").as_bytes()));
        let tag: String = tag.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { 'x' }).take(6).collect();
        format!("Session-{name}-{when}-{tag}.log")
    }

    /// Xcode's diagnostics folders of a test target: <T>-<UUID>-Configuration-Test Scheme Action-Iteration-N / <T>-<UUID>
    pub fn diag_dirs(&self, name: &str, config: Option<&String>, k: usize) -> (String, String) {
        let c = py(&config.cloned());
        let u1 = uid(&[&"diag-config", &self.s.out, &name, &c]);
        let u2 = if k > 1 { uid(&[&"diag-run", &self.s.out, &name, &c, &k]) } else { uid(&[&"diag-run", &self.s.out, &name, &c]) };
        (format!("{name}-{u1}-Configuration-{}-Iteration-{k}", config.map(String::as_str).unwrap_or(RUN_NAME)), format!("{name}-{u2}"))
    }

    fn runner_tag(&self, seed: &str, dev: &str, udid: &str, colon: bool) -> String {
        use sha2::Digest;
        let h = sha2::Sha256::digest(seed.as_bytes());
        let n = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as u64;
        format!("<XCTHTestRunner: 0x{:010x}, PID{} %s, device: {dev} ({udid})>", n << 4, if colon { ":" } else { "" })
    }

    /// Xcode's scheduling.log of a test target: each test process, when it was up, how the tests went to it, its end
    pub fn scheduling_log(&self, t: &Target) -> Option<String> {
        let ts = |x: f64| super::strftime(x, "%Y-%m-%d %H:%M:%S +0000", true);
        let (name, udid) = (&self.di.name, &self.di.udid);
        let started = t.started.filter(|x| *x != 0.0).unwrap_or(self.t0);
        let mut out = vec![];
        if !t.workers.is_empty() && t.driven && !t.schedule.is_empty() {
            out = self.driven_schedule(t, ts);
        } else if !t.workers.is_empty() {
            let ws: Vec<(String, &Worker)> = t
                .workers
                .iter()
                .enumerate()
                .map(|(k, w)| {
                    let dev = w.device.clone().unwrap_or(name.clone());
                    (self.runner_tag(&format!("{} {dev} {k}", t.name), &dev, udid, true), w)
                })
                .collect();
            let pid = |w: &Worker| w.pid.map_or("None".into(), |p| p.to_string());
            for (tag, _) in &ws {
                out.push(format!("{}: Received worker from worker provider: {}", ts(started), tag.replace("%s", "0")));
            }
            for (tag, w) in &ws {
                out.push(format!("{}: Worker {} finished bootstrapping", ts(started), tag.replace("%s", &pid(w))));
            }
            out.push(format!("{}: Parallelization enabled; test execution driven by the IDE", ts(started)));
            for (tag, w) in &ws {
                for c in &w.classes {
                    out.push(format!("{}: Dispatching tests <XCTTestIdentifier container, class [\"{c}\"]> to worker: {}", ts(started), tag.replace("%s", &pid(w))));
                }
            }
            let end = started + t.duration;
            out.push(format!("{}: Scheduler finished dispatching test classes", ts(end)));
            for (tag, w) in &ws {
                out.push(format!("{}: Worker {} finished successfully", ts(end), tag.replace("%s", &pid(w))));
            }
        } else {
            let mut lns = Self::launches(t);
            if lns.is_empty() {
                return None;
            }
            if t.relaunched {
                // (relaunched after a crash or hang: the last launch's worker only, Xcode 27.2)
                lns = lns[lns.len() - 1..].to_vec();
            }
            let end = started + t.duration;
            let n = lns.len();
            for (k, ln) in lns.iter().enumerate() {
                let tag = self.runner_tag(&format!("{} {k}", t.name), name, udid, true);
                let pid = ln.pid.map_or("None".into(), |p| p.to_string());
                let up = ln.time + ln.duration;
                out.push(format!("{}: Received worker from worker provider: {}", ts(ln.time), tag.replace("%s", "0")));
                if let Some(err) = t.system_failure.as_ref().and_then(|x| x.error.as_ref()).filter(|_| k + 1 == n) {
                    // (it ended before connecting: no bootstrap, Xcode 27.2)
                    let m = err.user_info.iter().flatten().find(|(k, _)| *k == "NSLocalizedDescription").map(|(_, v)| v).map(super::py_str).unwrap_or_default();
                    let mut ui: Vec<String> = err.user_info.iter().flatten().map(|(k, v)| format!("{k}={}", super::py_str(v))).collect();
                    ui.sort();
                    out.push(format!("{}: Worker {} finished with error: Error Domain={} Code={} \"{m}\" UserInfo={{{}}}", ts(up), tag.replace("%s", &pid), err.domain, err.code, ui.join(", ")));
                    continue;
                }
                out.push(format!("{}: Worker {} finished bootstrapping", ts(up), tag.replace("%s", &pid)));
                out.push(format!("{}: Parallelization disabled; test execution driven by the test process", ts(up)));
                if k + 1 < n {
                    out.push(format!("{}: Worker {} finished with failure", ts(lns[k + 1].time), tag.replace("%s", &pid)));
                } else {
                    out.push(format!("{}: Worker {} finished successfully", ts(end), tag.replace("%s", &pid)));
                }
            }
        }
        out.push(format!("{}: Finished executing tests (cancelled: No)", ts(started + t.duration)));
        Some(out.join("\n") + "\n")
    }

    /// Parallel workers' diagnostics folders (one per worker): each its session log and its output; a worker Xcode
    /// cancelled while it bootstrapped has xcodebuild's note as its output
    pub fn worker_diagnostics(&mut self, t: &Target, inner: &str) -> Result<Vec<(String, bool, String)>> {
        let mut out = vec![];
        for (k, w) in t.workers.iter().enumerate() {
            let name = if k == 0 { inner.to_string() } else { format!("{}-{}", t.name, uid(&[&"diag-run", &self.s.out, &t.name, &py(&t.configuration), &"worker", &k])) };
            let mut files = vec![];
            if let Some(sl) = w.session_log.as_ref().filter(|p| Path::new(p).is_file()) {
                files.push((Self::session_name(&t.name, w.started.or(t.started)), false, self.st.file(Path::new(sl))?.0));
            }
            let ran = w.tests.iter().any(|x| *x < t.tests.len());
            let text = if ran || k == 0 {
                Self::output_of(w.log.as_deref(), &w.rewrites.clone().unwrap_or_default())
            } else {
                format!("\n\n*** If you believe this error represents a bug, please attach the result bundle at {}\n\n", self.fin.display())
            };
            files.push(("StandardOutputAndStandardError.txt".into(), false, self.st.raw(text.as_bytes())?));
            out.push((name, true, self.st.directory(files)?));
        }
        Ok(out)
    }

    /// scheduling.log of parallel workers the IDE drives (host/ideagent's queue log, "<time> <pid> fetch|groups|
    /// dispatch|finished|shutdown [<group>]"), in Xcode 27.2's words and order
    fn driven_schedule(&self, t: &Target, ts: impl Fn(f64) -> String) -> Vec<String> {
        let udid = &self.di.udid;
        let mut tags: indexmap::IndexMap<String, String> = indexmap::IndexMap::new();
        for (k, w) in t.workers.iter().enumerate() {
            let dev = w.device.clone().unwrap_or(self.di.name.clone());
            tags.insert(w.pid.map_or("None".into(), |p| p.to_string()), self.runner_tag(&format!("{} {dev} {k}", t.name), &dev, udid, false));
        }
        let pids: Vec<String> = t.workers.iter().map(|w| w.pid.map_or("None".into(), |p| p.to_string())).collect();
        let tag = |pid: &str, zero: bool| {
            let tg = tags.get(pid).or(tags.values().next()).cloned().unwrap_or_default();
            if zero {
                tg.replace("PID %s", "PID: 0")
            } else {
                tg.replace("%s", pid)
            }
        };
        let ev: Vec<(f64, String, String, Option<String>)> = t.schedule.iter().filter(|e| e.len() >= 3).map(|e| (e[0].parse().unwrap_or(0.0), e[1].clone(), e[2].clone(), e.get(3).cloned())).collect();
        let t0 = t.started.filter(|x| *x != 0.0).unwrap_or(self.t0);
        let first = ev.first().map_or(t0, |e| e.0);
        let end = t0 + t.duration;
        let w1 = pids.first().cloned().unwrap_or_default();
        let mut out = vec![
            format!("{}: Received worker from worker provider: {}", ts(t0), tag(&w1, true)),
            format!("{}: Worker {} finished bootstrapping", ts(first), tag(&w1, false)),
            format!("{}: Parallelization enabled; test execution driven by the IDE", ts(first)),
            format!("{}: Requesting parallelizable groups from worker {}", ts(first), tag(&w1, false)),
        ];
        let got = ev.iter().find(|e| e.2 == "groups").map_or(first, |e| e.0);
        let listing = format!("(\n{}\n)", t.schedule_groups.iter().map(|g| format!("    \"{}\"", g.replace('"', "\\\""))).collect::<Vec<_>>().join(",\n"));
        out.push(format!("{}: Received parallelizable groups from worker {}: {listing}", ts(got), tag(&w1, false)));
        out.push(format!("{}: Executing test groups {listing}; skipping tests ", ts(got)));
        // (Xcode asks for the next workers while the first group goes out, and says the classes are all dispatched as
        // Swift Testing's group goes out: both race with the dispatches on Apple's simulator; here where Apple's runs
        // show them most)
        let busy: std::collections::HashSet<&String> = ev.iter().filter(|e| e.2 == "dispatch").map(|e| &e.1).collect();
        let (mut classes_done, mut asked) = (false, false);
        for (at, pid, what, grp) in &ev {
            match what.as_str() {
                "dispatch" => {
                    let is_class = grp.as_deref().is_some_and(|g| g.contains(", class ["));
                    out.push(format!("{}: Dispatching tests {} to worker: {}", ts(*at), grp.as_deref().unwrap_or("None"), tag(pid, false)));
                    if !asked {
                        for p in pids.iter().skip(1) {
                            out.push(format!("{}: Received worker from worker provider: {}", ts(*at), tag(p, true)));
                        }
                        asked = true;
                    }
                    if !is_class && !classes_done {
                        out.push(format!("{}: Scheduler finished dispatching test classes", ts(*at)));
                        classes_done = true;
                    }
                    if !is_class {
                        // (Swift Testing's group goes out last: the idle workers are let go)
                        for p in pids.iter().filter(|p| !busy.contains(p)) {
                            out.push(format!("{}: Cancelling bootstrapping worker: {}", ts(*at), tag(p, false)));
                        }
                    }
                }
                "finished" => out.push(format!("{}: Worker {} finished successfully.", ts(*at), tag(pid, false))),
                _ => {}
            }
        }
        if !asked {
            for p in pids.iter().skip(1) {
                out.push(format!("{}: Received worker from worker provider: {}", ts(got), tag(p, true)));
            }
        }
        if !classes_done {
            out.push(format!("{}: Scheduler finished dispatching test classes", ts(end)));
        }
        out.extend(pids.iter().filter(|p| busy.contains(p)).map(|p| format!("{}: Telling worker {} to shutdown", ts(end), tag(p, false))));
        out.extend(pids.iter().filter(|p| !busy.contains(p)).map(|p| format!("{}: Worker {} finished with cancellation", ts(end), tag(p, false))));
        out.extend(pids.iter().filter(|p| busy.contains(p)).map(|p| format!("{}: Worker {} finished successfully", ts(end), tag(p, false))));
        out
    }

    /// The build's ActivityLogSection (`xcresulttool get log --type build`'s shape, the stand-in's): its id
    pub fn build_log(&mut self, log: &serde_json::Value) -> Result<String> {
        use serde_json::Value as J;
        let st = |v: &J| -> Option<Val> {
            match v {
                J::Null => None,
                J::String(x) => Some(vs(x)),
                v => Some(vs(super::py_str(v))),
            }
        };
        let message = |m: &J| {
            let lc = &m["location"];
            let loc = lc["path"]
                .as_str()
                .filter(|p| !p.is_empty())
                .map(|p| o! { "DocumentLocation", concreteTypeName = vs("DVTTextDocumentLocation"), url = vs(text_location(p, lc["line"].as_i64(), lc["column"].as_i64(), lc["time"].as_f64())) });
            o! {
                "ActivityLogMessage", r#type = vs(m["type"].as_str().filter(|x| !x.is_empty()).unwrap_or("notice")), title = st(&m["title"]), shortTitle = st(&m["shortTitle"]),
                category = st(&m["category"]), location = loc,
                annotations = m["annotations"].as_array().into_iter().flatten().map(|a| o! { "ActivityLogMessageAnnotation", title = st(&a["title"]) }).collect::<Vec<_>>()
            }
        };
        fn section(n: &J, top: bool, st: &dyn Fn(&J) -> Option<Val>, message: &dyn Fn(&J) -> Val) -> Val {
            let mut v = o! {
                "ActivityLogSection", domainType = st(&n["domainType"]), title = st(&n["title"]), startTime = vto(n["startTime"].as_f64()), duration = vd(n["duration"].as_f64().unwrap_or(0.0)),
                result = st(&n["result"]), subsections = n["subsections"].as_array().into_iter().flatten().map(|x| section(x, false, st, message)).collect::<Vec<_>>(),
                messages = n["messages"].as_array().into_iter().flatten().map(message).collect::<Vec<_>>(),
                // (a task's metrics: Swift Build's, "com.apple.dt.ActivityLogSectionAttachment.TaskMetrics")
                attachments = n["attachments"].as_array().into_iter().flatten().map(|x| o! { "ActivityLogSectionAttachment", identifier = st(&x["uniformTypeIdentifier"]), majorVersion = Val::Leaf("UInt8", x.get("typeMajorVersion").map_or("1".into(), super::py_str)), minorVersion = Val::Leaf("UInt8", x.get("typeMinorVersion").map_or("0".into(), super::py_str)), data = Val::Leaf("Data", x["data"].as_str().unwrap_or("").to_string()) }).collect::<Vec<_>>()
            };
            let c = &n["commandInvocationDetails"];
            if c.as_object().is_some_and(|c| !c.is_empty()) && !top {
                let o = v.obj_mut();
                o.t = "ActivityLogCommandInvocationSection";
                if let Some(x) = st(&c["commandDetails"]) {
                    o.set("commandDetails", x);
                }
                o.set("emittedOutput", vs(c["emittedOutput"].as_str().unwrap_or("")));
                o.set("exitCode", vi(c["exitCode"].as_i64().unwrap_or(0)));
                if let Some(l) = n["location"].as_str().filter(|l| !l.is_empty()) {
                    o.set("location", o! { "DocumentLocation", concreteTypeName = vs("DVTDocumentLocation"), url = vs(format!("file://{}", super::quote(l, "/"))) });
                }
            }
            v
        }
        let v = section(log, true, &st, &message);
        self.st.obj(&v)
    }
}

/// The worker section's output: up to Swift Testing's closing line (Xcode's capture ends with its run-ended event)
pub fn worker_output(out: &str) -> String {
    let ls: Vec<&str> = out.split('\n').collect();
    match ls.iter().position(|l| SWT_RUN_END.is_match(l)) {
        Some(0) => String::new(),
        Some(k) => ls[..k].join("\n") + "\n",
        None => out.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passed_lines() {
        assert_eq!(passed_string([3, 1, 1, 0, 0]), "3 tests total, 1 passed, 1 skipped");
        assert_eq!(passed_string([1, 0, 0, 1, 0]), "1 test total, 0 passed, 1 uncaught exception");
        assert_eq!(passed_string([1, 0, 1, 1, 0]), "1 test total, 0 passed, 1 uncaught exception");
        assert_eq!(passed_string([2, 0, 1, 1, 0]), "2 tests total, 1 passed, 1 uncaught exception");
        assert_eq!(passed_string([3, 0, 2, 1, 0]), "3 tests total, 1 passed, 1 uncaught exception");
        assert_eq!(passed_string([2, 0, 0, 0, 1]), "2 tests total, 1 passed, 1 expected failure");
    }

    #[test]
    fn objc_and_swift_display_names_and_launch_actions() {
        // Obj-C test (no module dot) must not append "()" to testName.
        let objc_out = "Test Suite 'All tests' started at 2026-11-28 10:00:00.000.\nTest Suite 'ObjCTests' started at 2026-11-28 10:00:00.001.\nTest Case '-[ObjCTests testLegacy]' started.\nTest Case '-[ObjCTests testLegacy]' passed (0.005 seconds).\n";
        let objc_test = Test { result: "passed".into(), ..Test::new("ObjCTests", "testLegacy") };
        let tree = log_tree(objc_out, &[objc_test], 0.0, &Default::default());
        let case_node = &tree[0].children[0].children[0];
        assert_eq!(case_node.test.as_deref(), Some("testLegacy"));
        assert_eq!(case_node.title, "Run test case testLegacy");

        // Swift Testing @Suite("My Suite") / @Test("Does stuff") display names match console output.
        let st_out = "◇ Test run started.\n◇ Suite \"My Suite\" started.\n◇ Test \"Does stuff\" started.\n✔ Test \"Does stuff\" passed after 0.002 seconds.\n✔ Suite \"My Suite\" passed after 0.003 seconds.\n";
        let st_test = Test {
            class: "Demo.RawSuite".into(),
            name: "rawFunc()".into(),
            identifier: "RawSuite/rawFunc()".into(),
            result: "passed".into(),
            duration: Some(0.002),
            swift_testing: true,
            suite: Some(vec!["RawSuite".into()]),
            display_name: Some("Does stuff".into()),
            suite_traits: vec![Traits { display: Some(Some("My Suite".into())), ..Default::default() }],
            ..Default::default()
        };
        let st_tree = swift_log_tree(st_out, &[st_test], 100.0);
        assert_eq!(st_tree.len(), 1);
        assert!(st_tree[0].summary.contains("Suite \"My Suite\" passed"));
        assert!(st_tree[0].children[0].summary.contains("Test \"Does stuff\" passed"));

        // launch_actions with launches populated and launch == None must produce finite startTime & duration covering all launches.
        let d = std::env::temp_dir().join(format!("xct-launch-act-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let summary = Summary {
            platform: "ios".into(),
            started_unix: 1_700_000_000.0,
            out: d.display().to_string(),
            targets: vec![Target {
                name: "DemoTests".into(),
                kind: "logic".into(),
                result: "passed".into(),
                launch: None,
                launches: vec![
                    Launch { time: 1_700_000_001.0, duration: 2.0, path: "/bin/xctest".into(), ..Default::default() },
                    Launch { time: 1_700_000_005.0, duration: 3.5, path: "/bin/xctest".into(), ..Default::default() },
                ],
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut w = Writer::new(&summary, &d, None, &d).unwrap();
        let la = w.launch_actions(&summary.targets).expect("Launch actions section");
        let la_obj = la.as_obj().unwrap();
        let dur: f64 = la_obj.text("duration").unwrap().parse().unwrap();
        assert!(dur.is_finite(), "duration must be finite, got {dur}");
        assert!((dur - 7.5).abs() < 1e-6, "expected 7.5s across both launches, got {dur}");
        assert!(la_obj.text("startTime").unwrap().starts_with("2023-11-1"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn xctest_tree() {
        let out = "Running tests...\nTest Suite 'All tests' started at 2026-11-28 10:00:00.000.\nTest Suite 'C' started at 2026-11-28 10:00:00.001.\nTest Case '-[M.C a]' started.\n/p/C.swift:3: error: -[M.C a] : XCTAssertTrue failed\nTest Case '-[M.C a]' failed (0.010 seconds).\nTest Case '-[M.C b]' started.\n";
        let mut a = Test::new("M.C", "a");
        a.failures.push(Issue::new(Some("/p/C.swift".into()), Some(3), "XCTAssertTrue failed"));
        let mut b = Test::new("M.C", "b");
        b.failures.push(Issue::new(None, None, "Crash: xctest at x"));
        let tree = log_tree(out, &[a, b], 0.0, &Default::default());
        assert_eq!(tree.len(), 1);
        let all = &tree[0];
        assert!(all.output.starts_with("Running tests...\n"));
        let c = &all.children[0];
        assert_eq!(c.children.len(), 2);
        assert_eq!(c.children[0].summary, "Test Case '-[M.C a]' failed (0.010 seconds).\n");
        assert_eq!(c.children[0].messages[0].kind, "test failure");
        assert!(c.children[1].messages[0].bare_location);
        assert_eq!(worker_output("a\n✔ Test run with 2 tests in 1 suite passed after 0.1 seconds.\nb"), "a\n");
    }
}
