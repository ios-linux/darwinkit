//! What a run prints at its end: x86sim test's summary, or xcodebuild's own closing lines (Xcode 27.2: the result
//! bundle, "Failing tests:" as it names them, ** TEST [EXECUTE ]SUCCEEDED / FAILED **, on stdout or stderr as it puts
//! them); -enumerate-tests' listing (text or NSJSONSerialization's JSON); junit.xml.
use super::model::*;
use super::parser::{R_CASE_END, R_SUITE};
use std::io::Write;
use std::sync::{LazyLock, Mutex};

/// when this process started (xcodebuild's elapsed time in its debug lines)
pub static STARTED: LazyLock<f64> = LazyLock::new(super::now);

/// Where a run's lines go: stdout (none in --json - mode: everything on stderr) and the parallel workers' lines that
/// xcodebuild prints after its closing block
#[derive(Default)]
pub struct Console {
    /// --json -: the JSON is stdout's only text
    pub json: bool,
    /// a library call (MCP): nothing printed at all
    pub silent: bool,
    /// how xcodebuild's messages name the container ("project" / "workspace"; the stand-in's)
    pub container: Option<String>,
    pub parallel_lines: Mutex<Vec<String>>,
}

impl Console {
    pub fn out(&self, s: &str) {
        if self.silent {
            return;
        }
        if self.json {
            eprintln!("{s}");
        } else {
            let mut o = std::io::stdout().lock();
            let _ = writeln!(o, "{s}");
            let _ = o.flush();
        }
    }

    pub fn err(&self, s: &str) {
        if !self.silent {
            let _ = std::io::stdout().flush();
            eprintln!("{s}");
        }
    }
}

/// an XCTest line as xcodebuild prints it when it tests on several destinations ("Test suite 'X' started on '<where>'",
/// "Test case 'C.t()' passed on '<where>' (0.117 seconds)"); a parallel worker's: the class suites only
pub fn multi_line(s: &str, place: &str, parallel: bool) -> Option<String> {
    if let Some(m) = R_SUITE.captures(s).filter(|m| &m[2] == "started") {
        if parallel && (&m[1] == "Selected tests" || &m[1] == "All tests" || m[1].ends_with(".xctest")) {
            return None;
        }
        return Some(format!("Test suite '{}' started on '{place}'", &m[1]));
    }
    let m = R_CASE_END.captures(s)?;
    let name = if m[2].ends_with(')') { m[2].to_string() } else { format!("{}()", &m[2]) };
    Some(format!("Test case '{}.{name}' {} on '{place}' ({:.3} seconds)", super::short_class(&m[1]), &m[3], m[4].parse::<f64>().unwrap_or(0.0)))
}

fn tid() -> i64 {
    unsafe { libc::syscall(libc::SYS_gettid) as i64 }
}

/// xcodebuild's lines (stderr) when it launches the app a UI test asks for (no debugger on a command line run)
pub fn launch_parameters_lines() {
    let who = format!("{} xcodebuild[{}:{}] [MT] IDELaunchParametersSnapshot: ", super::local_ms(super::now()), std::os::unix::process::parent_id(), tid());
    let _ = std::io::stdout().flush();
    eprintln!("{who}debugger version lookup failed for path '<nil>': noURL\n{who}no debugger version");
}

/// xcodebuild's own debug lines at the end of a test run
fn ide_debug_lines(e: &dyn Fn(&str)) {
    let now = super::now();
    let el = now - *STARTED;
    let who = format!("xcodebuild[{}:{}] [MT] IDETestOperationsObserverDebug: ", std::os::unix::process::parent_id(), tid());
    let stamp = super::local_ms(now);
    e(&format!("{stamp} {who}{el:.3} elapsed -- Testing started completed."));
    e(&format!("{stamp} {who}0.000 sec, +0.000 sec -- start"));
    e(&format!("{stamp} {who}{el:.3} sec, +{el:.3} sec -- end"));
}

/// xcodebuild's closing lines: where the result bundle is, the failing tests as it names them (XCTest's "Class.test()",
/// Swift Testing's "<innermost suite>.test()"), its verdict; a passing run's on stdout, a failing one's on stderr after
/// its debug lines
fn xcodebuild_report(s: &Summary, action: &str, c: &Console) {
    let p = |x: &str| c.out(x);
    let e = |x: &str| c.err(x);
    p("");
    p("Test session results, code coverage, and logs:");
    p(&format!("\t{}", s.result_bundle.as_deref().unwrap_or(&s.out)));
    p("");
    let mut names: Vec<String> = vec![];
    let mut seen = std::collections::HashSet::new();
    let system: Vec<String> = s.targets.iter().filter_map(|r| r.system_failure.as_ref()).map(|f| format!("{} ({})", f.name, f.message)).collect();
    // a build that failed before the run (build-for-testing test-without-building): its errors first
    let build_errors: Vec<&str> = if s.build_action.as_deref() == Some("separate") && s.build.as_deref() == Some("failed") {
        s.issues().iter().filter(|i| i.severity() == "error").map(|i| i.message()).collect()
    } else {
        vec![]
    };
    for t in s.tests().filter(|t| t.failed_once() && !t.system) {
        let n = if t.swift_testing { t.suite().last().map_or(t.name.clone(), |x| format!("{x}.{}", t.name)) } else { format!("{}.{}", t.short_class(), t.swift_name()) };
        // (once per failure message: two targets' crashes differ, their hangs do not)
        let key = (n.clone(), t.failures.iter().map(|f| f.message.clone()).collect::<Vec<_>>());
        if seen.insert(key) {
            names.push(n);
        }
    }
    let _ = std::io::stdout().flush();
    ide_debug_lines(&e);
    let failed = s.result != "passed" || !build_errors.is_empty();
    let out = |x: &str| if failed { e(x) } else { p(x) };
    if !build_errors.is_empty() {
        out("Testing failed:");
        build_errors.iter().for_each(|n| out(&format!("\t{n}")));
        out("");
    }
    if !names.is_empty() && failed {
        out("Failing tests:");
        names.iter().for_each(|n| out(&format!("\t{n}")));
        out("");
    }
    if !system.is_empty() {
        out("Testing failed:");
        system.iter().for_each(|n| out(&format!("\t{n}")));
        out("");
    }
    out(&format!("** TEST {}{} **", if action == "test-without-building" { "EXECUTE " } else { "" }, if failed { "FAILED" } else { "SUCCEEDED" }));
    out("");
    if !s.multi {
        p("Testing started");
    }
    for l in c.parallel_lines.lock().unwrap().drain(..) {
        p(&l);
    }
}

/// x86sim test's closing lines (--xcodebuild: xcodebuild's own), -enumerate-tests' listing
pub fn report(s: &Summary, c: &Console, action: Option<&str>) {
    if let Some(e) = &s.enumeration {
        let text = enumeration_text(e);
        let to_stdout = e.output.as_deref().is_none_or(|o| o == "-");
        // xcodebuild writes the list into its buffered stdout (4096-byte blocks go out as they fill) and its closing
        // lines straight to it, then the rest at its exit: a list past 4096 bytes is cut there (Xcode 27.2)
        let listing = (to_stdout && action.is_some() && !c.json && !c.silent).then(|| format!("{text}\n").into_bytes());
        let n = listing.as_ref().map_or(0, |l| l.len() / 4096 * 4096);
        if let Some(l) = &listing {
            let mut o = std::io::stdout().lock();
            let _ = o.write_all(&l[..n]);
            let _ = o.flush();
        }
        if let Some(a) = action {
            c.out("");
            c.out("Test session results, code coverage, and logs:");
            c.out(&format!("\t{}", s.result_bundle.as_deref().unwrap_or(&s.out)));
            c.out("");
            c.out(&format!("** TEST {}SUCCEEDED **", if a == "test-without-building" { "EXECUTE " } else { "" }));
            c.out("");
        }
        if let Some(l) = &listing {
            let mut o = std::io::stdout().lock();
            let _ = o.write_all(&l[n..]);
            let _ = o.flush();
        } else if to_stdout {
            c.out(&text); // (--json -: on stderr, the JSON answer has the tree)
        } else if let Some(o) = &e.output {
            let _ = std::fs::write(o, &text);
        }
        return;
    }
    if let (Some(_), Some(err)) = (action, &s.start_error) {
        // xcodebuild's one line ("project" for -project, "workspace" for -workspace and a package)
        let name = s.scheme_name.clone().flatten().unwrap_or("Tests".into());
        let kind = c.container.clone().filter(|v| !v.is_empty()).unwrap_or("workspace".into());
        c.err(&format!("xcodebuild: error: Failed to build {kind} {} with scheme {name}.: {err}", s.project_name.clone().flatten().unwrap_or(name.clone())));
        return;
    }
    if let Some(a) = action {
        return xcodebuild_report(s, a, c);
    }
    let p = |x: &str| c.out(x);
    let n = &s.counts;
    p(&format!("\nTest session results: {}", s.out));
    let xf = if n.expected_failures != 0 { format!(", {} expected failure{}", n.expected_failures, if n.expected_failures == 1 { "" } else { "s" }) } else { String::new() };
    p(&format!("\t{} tests: {} passed, {} failed, {} skipped{xf} in {:.1} s on {}", n.total, n.passed, n.failed, n.skipped, s.duration, s.phone.as_deref().unwrap_or("None")));
    let fails: Vec<(&Target, &Test)> = s.targets.iter().flat_map(|r| r.tests.iter().filter(|t| t.result == "failed").map(move |t| (r, t))).collect();
    let errs: Vec<&Target> = s.targets.iter().filter(|r| r.error.is_some()).collect();
    if !fails.is_empty() || !errs.is_empty() {
        p("\nFailing tests:");
        for (r, t) in fails {
            if t.swift_testing || t.system {
                p(&format!("\t{}: {}", r.name, t.identifier));
            } else {
                p(&format!("\t{}: {}.{}", r.name, t.short_class(), t.swift_name()));
            }
            for f in &t.failures {
                let place = f.file.as_ref().map(|x| format!("{x}:{}: ", f.line.map_or("None".into(), |l| l.to_string()))).unwrap_or_default();
                p(&format!("\t\t{place}{}", f.message.split('\n').next().unwrap_or("")));
            }
        }
        for r in errs {
            p(&format!("\t{}: {}", r.name, r.error.as_deref().unwrap_or("")));
        }
    }
    p(&format!("\n** TEST {} **", if s.result == "passed" { "SUCCEEDED" } else { "FAILED" }));
}

/// xcodebuild -enumerate-tests' output (Xcode 27.2): text ("Plan P", tab-indented "Target T", "Class C", "Suite S",
/// "Test t()", "(disabled)") or JSON (NSJSONSerialization's pretty print), hierarchical or flat ("T/C/t()")
pub fn enumeration_text(e: &Enumeration) -> String {
    let mut flat = vec![];
    fn leaves(n: &EnumNode, path: String, flat: &mut Vec<(String, bool)>) {
        match &n.children {
            Some(c) if !c.is_empty() => c.iter().for_each(|x| leaves(x, format!("{path}/{}", x.name), flat)),
            _ if n.kind == "test" => flat.push((path, n.disabled == Some(true))),
            _ => {}
        }
    }
    for t in &e.targets {
        leaves(t, t.name.clone(), &mut flat);
    }
    let off = |d: bool| if d { " (disabled)" } else { "" };
    if e.format == "json" {
        use serde_json::{json, Value};
        let v = if e.style == "flat" {
            let ids = |d: bool| Value::Array(flat.iter().filter(|x| x.1 == d).map(|x| json!({"identifier": x.0})).collect());
            json!({"disabledTests": ids(true), "enabledTests": ids(false), "testPlan": e.plan})
        } else {
            fn node(n: &EnumNode) -> Value {
                let mut o = json!({"kind": n.kind, "name": n.name});
                if n.disabled == Some(true) {
                    o["disabled"] = true.into();
                }
                if let Some(c) = &n.children {
                    o["children"] = c.iter().map(node).collect();
                }
                o
            }
            node(&EnumNode { name: e.plan.clone(), kind: "plan".into(), children: Some(e.targets.clone()), disabled: None })
        };
        return ns_json(&json!({"errors": [], "values": [v]}), 0);
    }
    if e.style == "flat" {
        return format!("Plan {}\n{}", e.plan, flat.iter().map(|(i, d)| format!("\t{i}{}", off(*d))).collect::<Vec<_>>().join("\n"));
    }
    let mut out = vec![format!("Plan {}", e.plan)];
    fn text(n: &EnumNode, depth: usize, out: &mut Vec<String>) {
        let label = if depth == 2 {
            "Class"
        } else if n.kind == "suite" {
            "Suite"
        } else {
            "Test"
        };
        out.push(format!("{}{label} {}{}", "\t".repeat(depth), n.name, if n.disabled == Some(true) { " (disabled)" } else { "" }));
        n.children.iter().flatten().for_each(|c| text(c, depth + 1, out));
    }
    for t in &e.targets {
        out.push(format!("\tTarget {}", t.name));
        t.children.iter().flatten().for_each(|c| text(c, 2, &mut out));
    }
    out.join("\n") + "\n"
}

/// JSON as NSJSONSerialization pretty-prints it: sorted keys, 2-space indent, " : ", an empty array as "[", a blank
/// line, "]", slashes not escaped
pub fn ns_json(v: &serde_json::Value, ind: usize) -> String {
    use serde_json::Value;
    let (pad, sub) = ("  ".repeat(ind), "  ".repeat(ind + 1));
    let s = |x: &str| serde_json::to_string(x).unwrap_or_default();
    match v {
        Value::Object(m) if m.is_empty() => format!("{{\n\n{pad}}}"),
        Value::Object(m) => {
            let mut ks: Vec<&String> = m.keys().collect();
            ks.sort();
            format!("{{\n{}\n{pad}}}", ks.iter().map(|k| format!("{sub}{} : {}", s(k), ns_json(&m[*k], ind + 1))).collect::<Vec<_>>().join(",\n"))
        }
        Value::Array(a) if a.is_empty() => format!("[\n\n{pad}]"),
        Value::Array(a) => format!("[\n{}\n{pad}]", a.iter().map(|x| format!("{sub}{}", ns_json(x, ind + 1))).collect::<Vec<_>>().join(",\n")),
        Value::String(x) => s(x),
        v => v.to_string(),
    }
}

fn xml_attr(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\n', "&#10;").replace('\r', "&#13;").replace('\t', "&#09;")
}

fn xml_text(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// The run as JUnit XML (CI tools' reports): a testsuite per target and class, failures with their file:line
pub fn junit(s: &Summary) -> String {
    let c = &s.counts;
    let mut o =
        format!("<?xml version='1.0' encoding='utf-8'?>\n<testsuites name=\"x86sim test\" tests=\"{}\" failures=\"{}\" skipped=\"{}\" time=\"{:.3}\">\n", c.total, c.failed, c.skipped, s.duration);
    for r in &s.targets {
        if let (Some(err), true) = (&r.error, r.tests.is_empty()) {
            o += &format!("  <testsuite name=\"{}\" tests=\"1\" failures=\"0\" errors=\"1\" skipped=\"0\" time=\"{:.3}\">\n    <testcase classname=\"{}\" name=\"(setup)\" time=\"0\">\n      <error message=\"{}\">{}</error>\n    </testcase>\n  </testsuite>\n",
                xml_attr(&r.name), r.duration, xml_attr(&r.name), xml_attr(err), xml_text(err));
            continue;
        }
        let mut by_class: indexmap::IndexMap<&str, Vec<&Test>> = indexmap::IndexMap::new();
        for t in &r.tests {
            by_class.entry(&t.class).or_default().push(t);
        }
        for (cls, ts) in by_class {
            let n = |k: &str| ts.iter().filter(|t| t.result == k).count();
            o += &format!(
                "  <testsuite name=\"{}.{}\" tests=\"{}\" failures=\"{}\" errors=\"0\" skipped=\"{}\" time=\"{:.3}\">\n",
                xml_attr(&r.name),
                xml_attr(super::short_class(cls)),
                ts.len(),
                n("failed"),
                n("skipped"),
                super::fsum(ts.iter().map(|t| t.duration.unwrap_or(0.0)))
            );
            for t in ts {
                let head = format!("    <testcase classname=\"{}\" name=\"{}\" time=\"{:.3}\"", xml_attr(cls), xml_attr(&t.name), t.duration.unwrap_or(0.0));
                let place = |f: &Issue| f.file.as_ref().map(|x| format!("{x}:{}: ", f.line.map_or("None".into(), |l| l.to_string()))).unwrap_or_default();
                match t.result.as_str() {
                    "failed" => {
                        let f0 = t.failures.first().cloned().unwrap_or(Issue::new(None, None, "failed"));
                        let loc = f0.file.as_ref().map(|f| format!(" file=\"{}\" line=\"{}\"", xml_attr(f), f0.line.map_or("None".into(), |l| l.to_string()))).unwrap_or_default();
                        let body: Vec<String> = t.failures.iter().map(|f| format!("{}{}", place(f), f.message)).collect();
                        o += &format!("{head}>\n      <failure message=\"{}\"{loc}>{}</failure>\n    </testcase>\n", xml_attr(f0.message.split('\n').next().unwrap_or("")), xml_text(&body.join("\n")));
                    }
                    "skipped" => o += &format!("{head}>\n      <skipped message=\"{}\" />\n    </testcase>\n", xml_attr(t.skip_message.as_deref().unwrap_or(""))),
                    "expected_failure" => {
                        // (not a failure, Xcode's Expected Failure: said in its output)
                        let body: Vec<String> =
                            t.expected_failures.iter().map(|f| format!("Expected failure{}: {}{}", f.reason().map(|r| format!(" ({r})")).unwrap_or_default(), place(f), f.message)).collect();
                        o += &format!("{head}>\n      <system-out>{}</system-out>\n    </testcase>\n", xml_text(&body.join("\n")));
                    }
                    _ => o += &format!("{head} />\n"),
                }
            }
            o += "  </testsuite>\n";
        }
    }
    o + "</testsuites>\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e() -> Enumeration {
        let t = |n: &str, d: bool| EnumNode { name: n.into(), kind: "test".into(), children: None, disabled: Some(d) };
        let c = |n: &str, d: bool, ch: Vec<EnumNode>| EnumNode { name: n.into(), kind: "class".into(), children: Some(ch), disabled: Some(d) };
        Enumeration {
            plan: "XCTestDemo".into(),
            targets: vec![EnumNode {
                name: "T".into(),
                kind: "target".into(),
                children: Some(vec![c("C", false, vec![t("a()", false), t("b()", true)]), c("D", true, vec![t("c()", true)])]),
                disabled: None,
            }],
            style: "hierarchical".into(),
            format: "text".into(),
            output: None,
        }
    }

    /// row 22: the listing as Xcode 27.2 prints it
    #[test]
    fn enumeration() {
        let mut x = e();
        assert_eq!(enumeration_text(&x), "Plan XCTestDemo\n\tTarget T\n\t\tClass C\n\t\t\tTest a()\n\t\t\tTest b() (disabled)\n\t\tClass D (disabled)\n\t\t\tTest c() (disabled)\n");
        x.style = "flat".into();
        assert_eq!(enumeration_text(&x), "Plan XCTestDemo\n\tT/C/a()\n\tT/C/b() (disabled)\n\tT/D/c() (disabled)");
        x.format = "json".into();
        let j = enumeration_text(&x);
        assert!(j.starts_with("{\n  \"errors\" : [\n\n  ],\n  \"values\" : [\n    {\n      \"disabledTests\" : ["), "{j}");
        assert!(j.ends_with("\"testPlan\" : \"XCTestDemo\"\n    }\n  ]\n}"));
        x.style = "hierarchical".into();
        let h: serde_json::Value = serde_json::from_str(&enumeration_text(&x)).unwrap();
        let c = &h["values"][0]["children"][0]["children"];
        assert!(c[0].get("disabled").is_none());
        assert_eq!((c[1]["disabled"].as_bool(), c[0]["children"][1]["disabled"].as_bool()), (Some(true), Some(true)));
        assert_eq!(multi_line("Test Case '-[M.C t]' passed (0.117 seconds).", "P - xctest (7)", false).unwrap(), "Test case 'C.t()' passed on 'P - xctest (7)' (0.117 seconds)");
    }

    /// row 14: expected failures are not failures in junit.xml
    #[test]
    fn junit_expected_failures() {
        let mut t = Test::new("D.X", "t");
        t.result = "expected_failure".into();
        t.expected_failures.push(Issue { reason: Some(Some("known bug".into())), ..Issue::new(Some("/p/D.swift".into()), Some(45), "XCTAssertEqual failed") });
        let s = Summary { counts: Counts::of([&t].into_iter()), targets: vec![Target { name: "D".into(), tests: vec![t], ..Default::default() }], ..Default::default() };
        let j = junit(&s);
        assert!(j.contains("failures=\"0\"") && !j.contains("<failure"));
        assert!(j.contains("Expected failure (known bug): /p/D.swift:45: XCTAssertEqual failed"));
    }
}
