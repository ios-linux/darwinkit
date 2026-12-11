//! What xcodebuild prints for a build (Xcode's log of it, task by task, instead of Swift Build's own lines), the
//! build log a result bundle gets (<bundle>.x86sim/build-log.json, read by the test engine), and xcodebuild's
//! failure blocks.
use super::args::Kind;
use super::{buildlog, out, py_json, sweetpad, Ctx};
use anyhow::Result;
use regex_lite::Regex;
use serde_json::{json, Value as J};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// A build as xcodebuild prints it: Swift Build's lines held back, Xcode's log printed instead; the log also written
/// for a result bundle. keep: the test run's bundle takes the log next (its caller removes it). (ok, data, log)
pub fn logged_build(x: &mut Ctx, cmd: &[&str], rb: Option<&str>, keep: bool) -> Result<(bool, J, Option<PathBuf>)> {
    x.held = (!x.a.quiet() && !x.a.flag("-verbose")).then(Vec::new);
    let r = sweetpad::build_with_retries(x, cmd, None);
    let held = x.held.take();
    derived_data_layout(&x.a);
    let (ok, data) = r?;
    let mut build_log = None;
    if rb.is_some() || held.is_some() {
        let base = rb.map(String::from).unwrap_or_else(|| format!("{}/xcodebuild-{}", std::env::var("TMPDIR").ok().filter(|t| !t.is_empty()).unwrap_or("/tmp".into()), std::process::id()));
        build_log = write_build_log(x, ok, &PathBuf::from(format!("{base}.x86sim")))?;
    }
    if let Some(h) = held {
        build_console(build_log.as_deref(), &h);
        if let (None, Some(bl), false) = (rb, &build_log, keep) {
            let _ = std::fs::remove_dir_all(bl.parent().unwrap());
        }
    }
    Ok((ok, data, build_log))
}

/// What xcodebuild prints for a build: its log, task by task; the build's own lines when there is no log to print
pub fn build_console(build_log: Option<&Path>, held: &[String]) {
    let text = build_log.and_then(|b| std::fs::read(b).ok()).and_then(|b| serde_json::from_slice::<J>(&b).ok()).map(|j| buildlog::console(&j["log"])).unwrap_or_default();
    if text.is_empty() {
        held.iter().for_each(|l| out(l));
    } else {
        let mut o = std::io::stdout().lock();
        let _ = o.write_all(text.as_bytes());
        let _ = o.flush();
    }
}

/// The build as Xcode keeps it in a result bundle (Swift Build's events as the activity log, its errors and warnings
/// as the issues, the commands that failed): <out_dir>/build-log.json for the test engine; its path
pub fn write_build_log(x: &mut Ctx, ok: bool, out_dir: &Path) -> Result<Option<PathBuf>> {
    let a = &x.a;
    let (kind, path) = match &a.package_name {
        Some(p) => (Some(Kind::Workspace), p.clone()),
        None => a.container()?.map_or((None, String::new()), |(k, p)| (Some(k), p)),
    };
    let name = super::args::stem(&path);
    let what = if kind == Some(Kind::Workspace) { "workspace" } else { "project" };
    let scheme = a.scheme().unwrap_or(&name);
    // (build-for-testing's own action, with test-without-building after it on the command line: its build's title)
    let title = if a.chain { format!("Building {what} {name} for testing with scheme {scheme}") } else { format!("Testing {what} {name} with scheme {scheme}") };
    let mut events = buildlog::read_events(x.last.events.as_deref());
    if !events.iter().any(|e| matches!(e["kind"].as_str(), Some("error" | "warning"))) {
        // sweetpad's own errors when the build stopped before Swift Build had a word (the project, its packages)
        static LOC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(.*?):(\d+)(?::(\d+))?$").unwrap());
        for d in &x.last.diagnostics {
            let loc = match &d["location"] {
                J::String(s) => LOC.captures(s).map(|m| {
                    let col = m.get(3).and_then(|c| c.as_str().parse::<i64>().ok()).filter(|c| *c != 0);
                    json!({"path": &m[1], "line": m[2].parse::<i64>().unwrap_or(0), "column": col})
                }),
                l @ J::Object(_) => Some(l.clone()),
                _ => None,
            }
            .unwrap_or(json!({}));
            if let Some(sev @ ("error" | "warning")) = d["severity"].as_str() {
                let location = if loc["path"].as_str().is_some_and(|p| !p.is_empty()) {
                    let mut l = loc;
                    l["locationType"] = "path".into();
                    l
                } else {
                    json!({"locationType": "unknown"})
                };
                events.push(json!({"kind": sev, "message": d["message"].as_str().unwrap_or(""), "_t": d["time"], "locationContext": {"locationType": "global"}, "location": location}));
            }
        }
    }
    let log = buildlog::build_log(&events, &title, x.last.started, x.last.ended, ok);
    let failed = buildlog::failed_commands(&events);
    let doc = json!({"status": if ok { "succeeded" } else { "failed" }, "project": name, "scheme": a.opts.get("-scheme"), "issues": buildlog::issues(&events), "failed": failed, "log": log});
    x.last.failed = failed;
    std::fs::create_dir_all(out_dir)?;
    let f = out_dir.join("build-log.json");
    std::fs::write(&f, py_json(&doc, 1))?;
    Ok(Some(f))
}

fn read_json(p: Option<&Path>) -> Option<J> {
    serde_json::from_slice(&std::fs::read(p?).ok()?).ok()
}

/// A build's failure (Xcode 27.2, stderr): its verdict and "The following build commands failed:" (each failed step,
/// the build itself, the count)
pub fn chained_build_failed(x: &Ctx, build_log: Option<&Path>, verdict: &str, doing: &str) {
    let mut failed: Vec<String> = match read_json(build_log) {
        Some(b) => b["failed"].as_array().into_iter().flatten().filter_map(J::as_str).map(String::from).collect(),
        None => x.last.failed.clone(),
    };
    let (kind, name) = x.a.container().ok().flatten().map_or((None, String::new()), |(k, p)| (Some(k), super::args::stem(&p)));
    let what = if kind == Some(Kind::Workspace) { "workspace" } else { "project" };
    failed.push(format!("Building {what} {name} {doing}with scheme {}", x.a.scheme().unwrap_or(&name)));
    let n = failed.len();
    let list: String = failed.iter().map(|f| format!("\t{f}\n")).collect();
    let _ = std::io::stdout().flush();
    eprintln!("** {verdict} FAILED **\n\n\nThe following build commands failed:\n{}\n({n} failure{})", list.trim_end_matches('\n'), if n == 1 { "" } else { "s" });
}

/// xcodebuild test's closing lines when the build failed (Xcode 27.2): the bundle (stdout), then on stderr "Testing
/// failed:" with the errors and Xcode's cancel, ** TEST FAILED **, and "The following build commands failed:"
pub fn failed_test_build(rb: Option<&str>, build_log: Option<&Path>) {
    let b = read_json(build_log).unwrap_or(json!({}));
    let errors: Vec<&str> = b["issues"].as_array().into_iter().flatten().filter(|i| i["severity"] == "error").map(|i| i["message"].as_str().unwrap_or("None")).collect();
    let failed: Vec<&str> = b["failed"].as_array().into_iter().flatten().filter_map(J::as_str).collect();
    out("");
    if let Some(r) = rb {
        out(&format!("Test session results, code coverage, and logs:\n\t{r}\n"));
    }
    let mut err = vec!["Testing failed:".to_string()];
    err.extend(errors.iter().map(|e| format!("\t{e}")));
    err.extend(["\tTesting cancelled because the build failed.\n".into(), "** TEST FAILED **\n\n".into(), "The following build commands failed:".into()]);
    err.extend(failed.iter().map(|f| format!("\t{f}")));
    if let Some(t) = b["log"]["title"].as_str().filter(|t| !t.is_empty()) {
        err.push(format!("\t{t}"));
    }
    let n = failed.len() + 1;
    err.push(format!("({n} failure{})", if n == 1 { "" } else { "s" }));
    eprintln!("{}", err.join("\n"));
}

/// The derived data folder as Xcode leaves it after a build: its Logs folders, without sweetpad's build lock
fn derived_data_layout(a: &super::args::Args) {
    let Some(dd) = a.opt("-derivedDataPath").map(Path::new).filter(|d| d.is_dir()) else { return };
    for d in ["Build", "Launch", "Localization", "Package", "Test"] {
        let _ = std::fs::create_dir_all(dd.join("Logs").join(d));
    }
    let _ = std::fs::remove_file(dd.join("sweetpad-build.lock"));
}

/// The scheme an .xctestrun was built from (its ContainerInfo)
pub fn xctestrun_scheme(path: &Path) -> Option<String> {
    let d = super::xctestrun::read_json(path)?;
    let ci = [&d["__xctestrun_metadata__"]["ContainerInfo"], &d["ContainerInfo"]].into_iter().find(|c| c.as_object().is_some_and(|o| !o.is_empty()))?;
    ci["SchemeName"].as_str().map(String::from)
}

/// Where xcodebuild writes a test action's bundle without -resultBundlePath:
/// <derived data>/Logs/Test/Test-<Scheme>-<YYYY.MM.DD_HH-MM-SS-zzzz>.xcresult
pub fn default_result_bundle(a: &super::args::Args, derived: &Path, xctestrun: Option<&Path>) -> Result<String> {
    let scheme = a.scheme().map(String::from).or_else(|| xctestrun.and_then(xctestrun_scheme)).filter(|s| !s.is_empty()).unwrap_or("Tests".into());
    let dir = std::path::absolute(derived)?.join("Logs/Test");
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join(format!("Test-{scheme}-{}.xcresult", crate::xctest::strftime(super::now(), "%Y.%m.%d_%H-%M-%S-%z", false))).display().to_string())
}
