//! `x86sim test` (x86sim ctl test): its options (xcodebuild test-without-building's, as the xcodebuild stand-in passes
//! them), the run on one device or several (xcodebuild with several -destination), results.json, junit.xml, the result
//! bundle and stream, the closing lines and xcodebuild's exit statuses (0 passed, 1 a test failed, 2 nothing ran, 70 a
//! selection Xcode refuses). The MCP server's xctest_run calls run_json.
use super::model::*;
use super::report::{self, Console};
use super::runner::Runner;
use super::targets;
use crate::exit::fail;
use anyhow::Result;
use clap::Parser;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// What `x86sim tool xcodebuild` (the stand-in, in this process) tells the engine besides its arguments: the
/// project and scheme it ran, the build's place in the bundle, its own progress-notes file. The engine's own children
/// (other destinations, parallel workers, shards) get it on their command line as --xcodebuild-context JSON.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Xcodebuild {
    pub project: Option<String>,
    pub scheme: Option<String>,
    pub plan: Option<String>,
    /// the source root (the directory xcodebuild ran in)
    pub source: Option<String>,
    /// a Swift package built by Swift Build: the bundle's project
    pub package: Option<String>,
    /// how xcodebuild's messages name the container ("project" / "workspace")
    pub container: Option<String>,
    /// the scheme's first test bundle: the title of a run's bundle the engine refuses
    pub first_testable: Option<String>,
    /// build-for-testing test-without-building: the build is its own action in the bundle
    pub separate_build: bool,
    /// the test targets a run whose build failed would have run (each gets Xcode's cancelled scheduling.log)
    pub testables: Vec<String>,
    /// $X86SIM_XCODEBUILD_NOTES: the stand-in's own lines go there (a harness comparing stderr with Xcode's)
    pub notes: Option<String>,
}

/// Run XCTest / XCUITest / Swift Testing bundles on a device, as `xcodebuild test-without-building` does in Apple's
/// simulator; `x86sim test fetch-platform [ios|tvos|watchos|xros] [--platform DIR]` copies XCTest's platform files
/// into sdks/. Exit 0 when no test failed, 1 when one did, 2 when nothing ran, 70 for a selection Xcode refuses.
#[derive(Parser, Clone, Debug, Default)]
#[command(name = "x86sim test", disable_help_subcommand = true)]
pub struct Args {
    /// an .xctestrun from `xcodebuild build-for-testing` (the products next to it)
    #[arg(long)]
    pub xctestrun: Option<String>,
    /// where the .xctestrun's products are when they were moved
    #[arg(long)]
    pub products: Option<String>,
    /// the host app (unit tests) or the app under test (UI tests)
    #[arg(long)]
    pub app: Option<String>,
    /// a test bundle: logic tests alone, or hosted in --app (repeatable)
    #[arg(long = "test-bundle")]
    pub test_bundle: Vec<String>,
    /// an XCUITest runner (<Name>UITests-Runner.app); --app is the app it drives
    #[arg(long)]
    pub ui_test_runner: Option<String>,
    /// a Swift package: its tests built for the device's simulator, then run (--build-only: built alone)
    #[arg(long)]
    pub spm: Option<String>,
    #[arg(long)]
    pub build_only: bool,
    /// Target[/Class[/test]] or Class[/test] (repeatable; also -only-testing:T), as xcodebuild -only-testing:
    #[arg(long)]
    pub only_testing: Vec<String>,
    #[arg(long)]
    pub skip_testing: Vec<String>,
    /// only this test target of the .xctestrun (repeatable)
    #[arg(long)]
    pub target: Vec<String>,
    /// a dir holding <Platform>.platform (Xcode's Contents/Developer/Platforms)
    #[arg(long)]
    pub platform: Option<String>,
    /// logs, results.json, junit.xml (default $X86SIM_SCRATCH/xctest/<phone>-<time>)
    #[arg(long)]
    pub out: Option<String>,
    /// also the JSON summary there ("-": to stdout, nothing else printed)
    #[arg(long)]
    pub json: Option<String>,
    #[arg(long)]
    pub junit: Option<String>,
    /// an Xcode result bundle (.xcresult), as xcodebuild -resultBundlePath
    #[arg(long)]
    pub result_bundle: Option<String>,
    /// with --result-bundle: its result stream (xcodebuild -resultStreamPath)
    #[arg(long)]
    pub result_stream: Option<String>,
    /// end as xcodebuild ACTION does (test / test-without-building): its closing lines and statuses (internal: the
    /// xcodebuild stand-in's)
    #[arg(long, hide = true, value_parser = ["test", "test-without-building"])]
    pub xcodebuild: Option<String>,
    /// the same tests on another device too, at once (repeatable: several -destination)
    #[arg(long)]
    pub also_on: Vec<String>,
    #[arg(long)]
    pub serial_destinations: bool,
    #[arg(long)]
    pub max_concurrent_destinations: Option<usize>,
    #[arg(long, hide = true)]
    pub multi_child: bool,
    #[arg(long, hide = true)]
    pub worker_child: bool,
    #[arg(long, hide = true)]
    pub console_device: Option<String>,
    /// set the performance tests' baselines from this run (Xcode's Set Baseline)
    #[arg(long)]
    pub record_baselines: bool,
    #[arg(long)]
    pub baselines_project: Option<String>,
    /// split each target's classes over worker processes (-parallel-testing-enabled)
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "YES")]
    pub parallel_testing: Option<String>,
    #[arg(long)]
    pub parallel_workers: Option<usize>,
    #[arg(long)]
    pub parallel_clones_only: bool,
    /// on-failure (default) or never: the device's logs in the bundle's diagnostics
    #[arg(long, default_value = "on-failure")]
    pub collect_test_diagnostics: String,
    /// list the tests instead of running them (xcodebuild -enumerate-tests)
    #[arg(long)]
    pub enumerate_tests: bool,
    #[arg(long, default_value = "hierarchical")]
    pub enumeration_style: String,
    #[arg(long, default_value = "text")]
    pub enumeration_format: String,
    #[arg(long, default_value = "-")]
    pub enumeration_output: String,
    #[arg(long)]
    pub test_language: Option<String>,
    #[arg(long)]
    pub test_region: Option<String>,
    #[arg(long)]
    pub only_test_configuration: Vec<String>,
    #[arg(long)]
    pub skip_test_configuration: Vec<String>,
    #[arg(long)]
    pub test_iterations: Option<i64>,
    #[arg(long)]
    pub retry_tests_on_failure: bool,
    #[arg(long)]
    pub run_tests_until_failure: bool,
    #[arg(long)]
    pub test_repetition_relaunch: bool,
    /// YES / NO: XCTest's per-test time limits
    #[arg(long)]
    pub test_timeouts_enabled: Option<String>,
    #[arg(long)]
    pub default_test_execution_time_allowance: Option<f64>,
    #[arg(long)]
    pub maximum_test_execution_time_allowance: Option<f64>,
    /// the products were built for this run (xcodebuild test): the bundle's build action succeeded
    #[arg(long)]
    pub built: bool,
    /// the build's log and issues (the stand-in's build-log.json); a failed build runs nothing
    #[arg(long, hide = true)]
    pub build_log: Option<String>,
    /// the stand-in's [`Xcodebuild`] as JSON (internal: the engine's children)
    #[arg(long, hide = true)]
    pub xcodebuild_context: Option<String>,
    /// a run Xcode refuses before it starts: its message (the bundle's action failed to start)
    #[arg(long, hide = true)]
    pub start_error: Option<String>,
    #[arg(long)]
    pub start_title: Option<String>,
    /// per test target (default 1800, or $X86SIM_TEST_TIMEOUT)
    #[arg(long, default_value_t = default_timeout())]
    pub timeout: f64,
    #[arg(long)]
    pub no_screen_recording: bool,
    /// x86Sim's own: per failed test a capture bundle (screen, video, accessibility, logs) in DIR
    #[arg(long)]
    pub capture_on_failure: Option<String>,
    /// collect code coverage (-enableCodeCoverage YES)
    #[arg(long)]
    pub coverage: bool,
    #[arg(long)]
    pub verbose: bool,
    #[arg(long)]
    pub quiet: bool,
    /// x86Sim's own: the run spread over N pool devices
    #[arg(long)]
    pub shards: Option<usize>,
    /// x86Sim's own: the run spread over these running devices (repeatable)
    #[arg(long)]
    pub shard_on: Vec<String>,
    #[arg(long, default_value = "class", value_parser = ["class", "target"])]
    pub shard_by: String,
    #[arg(long, default_value_t = 0)]
    pub shard_recover: usize,
    #[arg(long, default_value_t = 0)]
    pub shard_rerun_failed: usize,
    #[arg(long)]
    pub shard_timeout: Option<f64>,
    #[arg(long, default_value = "pool")]
    pub shard_pool: String,
    /// dynamic LPT work-stealing across shard devices (eliminates slow-device stragglers)
    #[arg(long)]
    pub shard_work_stealing: bool,
    /// previous results.json / shards.json / flat duration map for duration-weighted sharding
    #[arg(long)]
    pub duration_history: Option<String>,
    /// reset per-class OverlayFS upperdir + flush cfprefsd/Keychain between test classes
    #[arg(long)]
    pub class_reset: bool,
    /// O(log N) order-dependent flake bisector targeting a failing test identifier
    #[arg(long)]
    pub bisect_flake: Option<String>,
    /// discover tests in-process directly from Mach-O symbols without booting a simulator
    #[arg(long)]
    pub discover_macho: bool,
    #[arg(value_name = "XCTESTRUN", hide = true)]
    pub pos: Vec<String>,
    /// the command line as given (parallel workers on clones, shards re-run it)
    #[arg(skip)]
    pub argv: Vec<String>,
    /// one of several destinations, or a worker: reported by the parent
    #[arg(skip)]
    pub multi: bool,
    /// the package's name (the bundle's project)
    #[arg(skip)]
    pub spm_project: Option<String>,
    /// build-for-testing test-without-building: the build failed, what was built runs
    #[arg(skip)]
    pub build_failed: bool,
    #[arg(skip)]
    pub xcb: Xcodebuild,
}

fn default_timeout() -> f64 {
    std::env::var("X86SIM_TEST_TIMEOUT").ok().and_then(|v| v.parse().ok()).unwrap_or(1800.0)
}

fn yes(v: &str) -> bool {
    ["YES", "1", "TRUE"].contains(&v.to_uppercase().as_str())
}

impl Args {
    pub fn parse_args(argv: &[String]) -> Result<Args> {
        // xcodebuild's forms: -only-testing:T / -skip-testing:T; "help"
        let mut v = vec![];
        for x in argv {
            match (x.strip_prefix("-only-testing:"), x.strip_prefix("-skip-testing:")) {
                (Some(t), _) => v.extend(["--only-testing".to_string(), t.to_string()]),
                (_, Some(t)) => v.extend(["--skip-testing".to_string(), t.to_string()]),
                _ if x == "help" => v.push("--help".into()),
                _ => v.push(x.clone()),
            }
        }
        let mut a: Args = crate::exit::parse("x86sim test", &v)?;
        for p in std::mem::take(&mut a.pos) {
            if p.ends_with(".xctestrun") && a.xctestrun.is_none() {
                a.xctestrun = Some(p);
            } else {
                return Err(fail(2, format!("x86sim test: unknown argument {p}")));
            }
        }
        a.argv = argv.to_vec();
        if let Some(j) = &a.xcodebuild_context {
            a.xcb = serde_json::from_str(j).map_err(|e| fail(2, format!("x86sim test: --xcodebuild-context: {e}")))?;
        }
        a.result_stream = a.result_stream.map(|r| std::path::absolute(&r).map(|p| p.display().to_string()).unwrap_or(r));
        Ok(a)
    }

    pub fn parallel(&self) -> Option<bool> {
        self.parallel_testing.as_deref().map(yes)
    }

    pub fn run_opts(&self) -> super::config::RunOpts {
        super::config::RunOpts {
            iterations: self.test_iterations,
            retry: self.retry_tests_on_failure,
            until_failure: self.run_tests_until_failure,
            relaunch: self.test_repetition_relaunch,
            timeouts: self.test_timeouts_enabled.as_deref().map(yes),
            default_allowance: self.default_test_execution_time_allowance.map(|x| x as i64),
            max_allowance: self.maximum_test_execution_time_allowance.map(|x| x as i64),
            seed: (crate::simctl::rand_hex(8).chars().fold(0u64, |a, c| a * 16 + c.to_digit(16).unwrap_or(0) as u64) % (u32::MAX as u64 - 1) + 1) as i64,
        }
    }

    /// the scheme xcodebuild was given (the stand-in's), the UI test's app environment's XCODE_SCHEME_NAME
    pub fn scheme_env(&self) -> String {
        self.xcb.scheme.clone().unwrap_or_default()
    }
}

/// argv without the options named (and their values)
pub fn strip_args(argv: &[String], with_value: &[&str], drop: &[&str]) -> Vec<String> {
    let mut out = vec![];
    let mut it = argv.iter();
    while let Some(x) = it.next() {
        let k = x.split('=').next().unwrap_or(x);
        if with_value.contains(&k) {
            if !x.contains('=') {
                it.next();
            }
            continue;
        }
        if !drop.contains(&k) {
            out.push(x.clone());
        }
    }
    out
}

fn write_json(path: impl AsRef<Path>, v: &impl serde::Serialize) -> Result<()> {
    std::fs::write(path, serde_json::to_string_pretty(v)? + "\n")?;
    Ok(())
}

/// The result bundle of one run or of several devices' (--result-bundle): its absolute path, or None (why on stderr)
fn write_bundle(sums: &[Summary], rb: &str, products: Option<&Path>) -> Option<String> {
    let r = match sums {
        [s] => super::bundle::write(s, Path::new(rb), products),
        _ => super::bundle::write_many(sums, Path::new(rb), products),
    };
    match r {
        Ok(_) => Some(std::path::absolute(rb).unwrap_or(rb.into()).display().to_string()),
        Err(e) => {
            eprintln!("x86sim test: result bundle not written: {e:#}");
            None
        }
    }
}

/// x86sim test --start-error MESSAGE: nothing runs; the result bundle is Xcode's for a run it refused
fn failed_start(a: &Args) -> Result<i32> {
    let t0 = super::now();
    let out = a.out.clone().map(PathBuf::from).unwrap_or_else(|| super::scratch(&format!("start-{}", super::strftime(t0, "%Y%m%d-%H%M%S", false))));
    std::fs::create_dir_all(&out)?;
    let x = &a.xcb;
    let set = |v: &Option<String>| v.clone().filter(|v| !v.is_empty());
    let s = Summary {
        platform: "ios".into(),
        started: super::strftime(t0, "%Y-%m-%dT%H:%M:%S", false),
        started_unix: super::round(t0, 3),
        result: "failed".into(),
        out: out.display().to_string(),
        start_error: a.start_error.clone(),
        error: a.start_error.clone(),
        start_title: Some(a.start_title.clone()),
        xctestrun: Some(a.xctestrun.as_ref().map(|x| std::path::absolute(x).unwrap_or(x.into()).display().to_string())),
        project: set(&x.project),
        scheme: set(&x.scheme),
        test_plan: set(&x.plan),
        source_root: set(&x.source),
        ..Default::default()
    };
    write_json(out.join("results.json"), &s)?;
    if let Some(rb) = &a.result_bundle {
        write_bundle(std::slice::from_ref(&s), rb, None);
    }
    Ok(1)
}

/// x86sim test --build-log of a build that failed: no test runs; results.json and the bundle say what Xcode's say then
fn build_failed(a: &Args, blog: &serde_json::Value, quiet: bool) -> Result<i32> {
    let dev = std::env::var("X86SIM_DEVICE").ok().filter(|d| !d.is_empty()).map(PathBuf::from).filter(|d| d.join("runtime").exists());
    let (plat, rt) = dev.as_ref().map(|d| super::device_platform(d)).map_or(("ios".into(), None), |(p, r)| (p, Some(r)));
    let t0 = blog["log"]["startTime"].as_f64().unwrap_or_else(super::now);
    let out = a.out.clone().map(PathBuf::from).unwrap_or_else(|| super::scratch(&format!("build-{}", super::strftime(super::now(), "%Y%m%d-%H%M%S", false))));
    std::fs::create_dir_all(&out)?;
    let s = Summary {
        phone: dev.as_ref().map(|d| super::file_name(d).replacen("device-a64-", "", 1)).filter(|n| !n.is_empty()),
        device: dev.as_ref().map(|d| d.display().to_string()),
        runtime: rt,
        platform: plat,
        started: super::strftime(t0, "%Y-%m-%dT%H:%M:%S", false),
        started_unix: super::round(t0, 3),
        duration: super::round(super::now() - t0, 3),
        result: "failed".into(),
        out: out.display().to_string(),
        build: Some("failed".into()),
        build_log: Some(blog["log"].clone()).filter(|l| !l.is_null()).or(Some(serde_json::json!({}))),
        build_issues: Some(serde_json::from_value(blog["issues"].clone()).unwrap_or_default()),
        error: Some("the build failed".into()),
        source_root: std::env::current_dir().ok().map(|d| d.display().to_string()),
        // (the stand-in: the test targets the run would have run; each gets Xcode's cancelled scheduling.log)
        cancelled_targets: Some(a.xcb.testables.iter().filter(|t| !t.is_empty()).cloned().collect()),
        project: blog["project"].as_str().map(String::from),
        scheme: blog["scheme"].as_str().map(String::from),
        container: blog["container"].as_str().map(String::from),
        ..Default::default()
    };
    write_json(out.join("results.json"), &s)?;
    match a.json.as_deref() {
        Some("-") => println!("{}", serde_json::to_string_pretty(&s)?),
        Some(j) => write_json(j, &s)?,
        None => {}
    }
    if let Some(rb) = &a.result_bundle {
        write_bundle(std::slice::from_ref(&s), rb, None);
    }
    for i in s.issues().iter().filter(|i| i.severity() == "error" && !quiet) {
        let place = i.str("file").map(|f| format!("{f}:{}: ", i.int("line").map_or("None".into(), |l| l.to_string()))).unwrap_or_default();
        eprintln!("x86sim test: build error: {place}{}", i.message());
    }
    Ok(1)
}

/// --record-baselines: the run's performance metrics as the project's baselines
fn record_run_baselines(a: &Args, run: &Runner, s: &mut Summary) {
    let mut proj = a.baselines_project.clone();
    if proj.is_none() {
        if let Some(x) = &a.xctestrun {
            if let Ok(d) = targets::read_plist(Path::new(x)) {
                let ci = d.get("__xctestrun_metadata__").and_then(|m| m.as_dictionary()?.get("ContainerInfo")).or(d.get("ContainerInfo")).and_then(|c| c.as_dictionary());
                if let (Some(src), Some(n)) = (super::writer::xctestrun_source_root(Path::new(x), &d), ci.and_then(|c| c.get("ContainerName")?.as_string())) {
                    proj = Some(format!("{src}/{n}.xcodeproj"));
                }
            }
        }
    }
    let Some(proj) = proj.filter(|p| Path::new(p).is_dir()) else {
        eprintln!("x86sim test: --record-baselines needs the project (--baselines-project P.xcodeproj)");
        return;
    };
    let (code, pid) = run.device_ids();
    for t in s.targets.clone() {
        if !t.tests.iter().any(|x| !x.metrics.is_empty()) {
            continue;
        }
        match super::config::record_baselines(Path::new(&proj), &t.name, &t.tests, &code, &pid) {
            Some(d) => {
                if !a.quiet {
                    eprintln!("x86sim test: {}: baselines set in {} (rebuild to use them)", t.name, d.display());
                }
                s.baselines.push(d.display().to_string());
            }
            None => eprintln!("x86sim test: {}: no target of that name in {proj}", t.name),
        }
    }
}

/// The run on one device: its summary (written as results.json and junit.xml) and its products root
fn run_on_device(a: &Args, blog: Option<&serde_json::Value>, dev: &Path, con: &Console) -> Result<std::result::Result<(Summary, Option<PathBuf>), i32>> {
    let mut a = a.clone();
    let mut run = Runner::new(&a, dev, con)?;
    let (root, ts) = if let Some(x) = &a.xctestrun {
        targets::load_xctestrun(Path::new(x), a.products.as_deref().map(Path::new)).map_err(|e| fail(2, format!("x86sim test: {e:#}")))?
    } else if let Some(spm) = &a.spm {
        // (SwiftPM's output: xcodebuild test prints its build on stdout, x86sim test on stderr)
        let mut shown: Box<dyn std::io::Write> = if a.xcodebuild.as_deref() == Some("test") && !con.json { Box::new(std::io::stdout()) } else { Box::new(std::io::stderr()) };
        match targets::spm_targets(spm, run.p, a.platform.as_deref(), a.coverage, &mut shown)? {
            Ok(b) => {
                a.spm_project = Some(b.project.clone());
                run.a.spm_project = Some(b.project);
                if a.build_only {
                    return Ok(Err(0)); // (xcodebuild build-for-testing of a package: built, nothing runs)
                }
                (b.root, b.targets)
            }
            Err(f) if a.xcodebuild.is_some() => {
                // Xcode's end of a test whose build failed: its errors, testing cancelled (bundle on stdout, verdict on stderr)
                let mut q = a.clone();
                q.quiet = true;
                build_failed(&q, &serde_json::json!({"log": {}, "issues": f.issues, "project": f.project, "scheme": f.project, "container": "workspace"}), true)?;
                println!(
                    "\nTest session results, code coverage, and logs:\n\t{}\n",
                    a.result_bundle.as_ref().map(|b| std::path::absolute(b).unwrap_or(b.into()).display().to_string()).unwrap_or(a.out.clone().unwrap_or_default())
                );
                let msgs: String = if f.issues.is_empty() { "\tthe build failed\n".into() } else { f.issues.iter().map(|i| format!("\t{}\n", i.message())).collect() };
                eprintln!("Testing failed:\n{msgs}\tTesting cancelled because the build failed.\n\n** TEST FAILED **");
                return Ok(Err(1));
            }
            Err(_) => return Err(fail(1, "x86sim test: swift build --build-tests failed")),
        }
    } else {
        targets::explicit_targets(a.app.as_deref(), &a.test_bundle, a.ui_test_runner.as_deref(), &a.xcb).map_err(|e| fail(crate::exit::code(&e).max(2), format!("{e:#}")))?
    };
    if a.multi && a.xcodebuild.is_some() && !a.quiet && !a.worker_child {
        con.out("Testing started");
    }
    let mut s = run.run(&root, ts)?;
    s.first_testable = a.xcb.first_testable.clone();
    if s.start_error.is_some() {
        // xcodebuild's error line names the .xctestrun's project and scheme
        let info = a.xctestrun.as_deref().map(|x| super::writer::xctestrun_info(Some(x), Some(&root))).unwrap_or_default();
        s.project_name = Some(info.project);
        s.scheme_name = Some(info.scheme);
    }
    if a.built || blog.is_some() {
        s.build = Some(if a.build_failed { "failed" } else { "succeeded" }.into());
    }
    if let Some(b) = blog {
        s.build_log = Some(b["log"].clone());
        s.build_issues = Some(serde_json::from_value(b["issues"].clone()).unwrap_or_default());
    }
    if s.build.is_some() && a.xcb.separate_build {
        s.build_action = Some("separate".into()); // (the build is its own action in the bundle)
    }
    s.collect_diagnostics = Some(a.collect_test_diagnostics.clone());
    if let Some(p) = &a.spm_project {
        s.container.get_or_insert("workspace".into()); // (Xcode tests a package as a workspace)
        s.project.get_or_insert(p.clone());
        if let Some(sc) = a.xcb.scheme.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            s.scheme.get_or_insert(sc.to_string());
        }
    }
    if a.record_baselines {
        record_run_baselines(&a, &run, &mut s);
    }
    write_json(run.out.join("results.json"), &s)?;
    let x = report::junit(&s);
    std::fs::write(run.out.join("junit.xml"), &x)?;
    if let (Some(j), false) = (&a.junit, a.multi) {
        std::fs::write(j, &x)?;
    }
    if a.multi && a.xcodebuild.is_some() && !a.quiet && !a.worker_child && s.start_error.is_none() {
        con.out(&format!("Testing {} on '{}'", if s.result == "passed" { "passed" } else { "failed" }, s.phone.as_deref().unwrap_or("")));
    }
    Ok(Ok((s, Some(root))))
}

/// Several devices at once, as xcodebuild tests its destinations (at most --max-concurrent-destinations, default 4):
/// an x86sim test of each in its own process, then one result bundle and the closing lines over all of them
fn concurrent_destinations(a: &Args, devs: Vec<PathBuf>, names: &[String], con: &Console) -> Result<i32> {
    let work = super::scratch(&format!("dests-{}", crate::simctl::rand_hex(8)));
    std::fs::create_dir_all(&work)?;
    let base = strip_args(&a.argv, &["--also-on", "--result-bundle", "--json", "--junit", "--out", "--max-concurrent-destinations"], &[]);
    let limit = a.max_concurrent_destinations.unwrap_or(4).max(1);
    if a.xcodebuild.is_some() && !a.quiet {
        con.out(&format!("Testing on multiple destinations concurrently. Note that it is not possible to run tests in parallel on individual destinations in this mode. Pass -disable-concurrent-destination-testing instead to allow tests to run in parallel on each destination, but have the destinations run serially.Maximum concurrent test device destinations is unlimited. (Adjust this with -maximum-concurrent-test-device-destinations.) Maximum concurrent test simulator destinations is set to {limit}. (Adjust this with -maximum-concurrent-test-simulator-destinations.)"));
    }
    let one = |i: usize| -> Option<Summary> {
        let js = work.join(format!("{i}.json"));
        let mut cmd = base.clone();
        cmd.extend(["--multi-child".into(), "--json".into(), js.display().to_string()]);
        if let Some(o) = &a.out {
            cmd.extend(["--out".into(), if i == 0 { o.clone() } else { format!("{}-{}", o.trim_end_matches('/'), names[i]) }]);
        }
        let _ = crate::aot::tool("ctl").arg("test").args(&cmd).env("X86SIM_DEVICE", &devs[i]).status();
        serde_json::from_slice(&std::fs::read(&js).ok()?).ok()
    };
    let mut res: Vec<Option<Summary>> = vec![];
    for chunk in (0..devs.len()).collect::<Vec<_>>().chunks(limit) {
        res.extend(std::thread::scope(|s| chunk.iter().map(|i| s.spawn(move || one(*i))).collect::<Vec<_>>().into_iter().map(|h| h.join().ok().flatten()).collect::<Vec<_>>()));
    }
    let _ = std::fs::remove_dir_all(&work);
    let missing: Vec<String> = res.iter().zip(names).filter(|(x, _)| x.is_none()).map(|(_, n)| n.clone()).collect();
    let mut sums: Vec<Summary> = res.into_iter().flatten().collect();
    sums.iter_mut().for_each(|s| s.first_testable = a.xcb.first_testable.clone());
    if !missing.is_empty() {
        eprintln!("x86sim test: no results from {}", missing.join(", "));
    }
    if sums.is_empty() {
        return Ok(2);
    }
    if let Some(rb) = &a.result_bundle {
        let products = a.xctestrun.as_deref().and_then(|x| targets::load_xctestrun(Path::new(x), a.products.as_deref().map(Path::new)).ok()).map(|x| x.0);
        let failed = sums.iter().find(|x| x.start_error.is_some()); // (one action, no destination)
        if let Some(p) = write_bundle(failed.map_or(&sums[..], std::slice::from_ref), rb, products.as_deref()) {
            sums.iter_mut().for_each(|x| x.result_bundle = Some(p.clone()));
        }
    }
    let all = Destinations { destinations: sums.clone(), ..Default::default() };
    match a.json.as_deref() {
        Some("-") => println!("{}", serde_json::to_string_pretty(&all)?),
        Some(j) => write_json(j, &all)?,
        None => {}
    }
    if let Some(s) = sums.iter().find(|x| x.start_error.is_some()) {
        report::report(s, con, a.xcodebuild.as_deref());
        return Ok(70);
    }
    let ok = sums.iter().all(|x| x.result == "passed") && missing.is_empty();
    if a.xcodebuild.is_some() {
        report::report(&merged(&sums, ok), con, a.xcodebuild.as_deref());
    } else {
        sums.iter().for_each(|x| report::report(x, con, None));
    }
    Ok(if ok { 0 } else { 1 })
}

/// Several destinations' runs as one, for xcodebuild's closing lines
fn merged(sums: &[Summary], ok: bool) -> Summary {
    Summary { targets: sums.iter().flat_map(|x| x.targets.clone()).collect(), multi: true, result: if ok { "passed" } else { "failed" }.into(), ..sums[0].clone() }
}

/// The run: summaries per device and the exit status
fn run(argv: &[String], dev0: &Path, con: &Console) -> Result<(Vec<Summary>, i32)> {
    let mut a = Args::parse_args(argv)?;
    if a.bisect_flake.is_some() {
        return Ok((vec![], super::bisect::main(&a, dev0, con)?));
    }
    if a.shards.is_some() || !a.shard_on.is_empty() {
        return Ok((vec![], super::shard::main(&a, con)?));
    }
    if a.discover_macho && a.enumerate_tests {
        let ids = targets::discover_args_tests(&a)?;
        match a.json.as_deref() {
            Some("-") => println!("{}", serde_json::to_string_pretty(&serde_json::json!({"mode": "macho", "tests": ids}))?),
            Some(j) => write_json(j, &serde_json::json!({"mode": "macho", "tests": ids}))?,
            None => {
                for id in &ids {
                    println!("{id}");
                }
            }
        }
        return Ok((vec![], if ids.is_empty() { 2 } else { 0 }));
    }
    if a.spm_project.is_none() {
        // (the stand-in's package built by Swift Build, its bundles run: the package names the bundle's project)
        a.spm_project = a.xcb.package.clone().filter(|v| !v.is_empty());
    }
    if a.start_error.is_some() {
        return Ok((vec![], failed_start(&a)?));
    }
    let mut blog = None;
    if let Some(bl) = &a.build_log {
        let v: serde_json::Value = std::fs::read(bl).map_err(anyhow::Error::from).and_then(|b| Ok(serde_json::from_slice(&b)?)).map_err(|e| fail(2, format!("x86sim test: --build-log {bl}: {e}")))?;
        if v["status"] == "failed" {
            if !a.xcb.separate_build {
                return Ok((vec![], build_failed(&a, &v, a.quiet)?));
            }
            a.build_failed = true; // (build-for-testing test-without-building: what was built runs)
        }
        blog = Some(v);
    }
    if a.xctestrun.is_none() && a.app.is_none() && a.test_bundle.is_empty() && a.ui_test_runner.is_none() && a.spm.is_none() {
        return Err(fail(2, "x86sim test: nothing to run (x86sim test --help)"));
    }
    let mut devs = vec![dev0.to_path_buf()];
    for p in &a.also_on {
        devs.push(super::device_path(p).ok_or_else(|| fail(2, format!("x86sim test: no device {p}")))?);
    }
    a.multi = devs.len() > 1 || a.multi_child || a.worker_child;
    if devs.len() > 1 && !a.serial_destinations {
        let names: Vec<String> = std::iter::once("the first device".to_string()).chain(a.also_on.clone()).collect();
        return Ok((vec![], concurrent_destinations(&a, devs, &names, con)?));
    }
    let mut results = vec![];
    for (k, d) in devs.iter().enumerate() {
        let mut b = a.clone();
        if let (true, Some(o)) = (k > 0, &a.out) {
            b.out = Some(format!("{}-{}", o.trim_end_matches('/'), a.also_on[k - 1]));
        }
        match run_on_device(&b, blog.as_ref(), d, con)? {
            Ok(x) => results.push(x),
            Err(code) => return Ok((vec![], code)),
        }
    }
    let mut sums: Vec<Summary> = results.iter().map(|r| r.0.clone()).collect();
    if a.result_stream.is_some() && sums.len() == 1 {
        sums[0].result_stream = a.result_stream.clone(); // (xcodebuild -resultStreamPath: written with the bundle)
    }
    if let Some(rb) = &a.result_bundle {
        if let Some(p) = write_bundle(&sums, rb, results[0].1.as_deref()) {
            sums.iter_mut().for_each(|x| x.result_bundle = Some(p.clone()));
        }
    }
    // the summary, or one per device
    let answer = || match &sums[..] {
        [s] => serde_json::to_string_pretty(s),
        _ => serde_json::to_string_pretty(&Destinations { destinations: sums.clone(), ..Default::default() }),
    };
    match a.json.as_deref() {
        Some("-") if !con.silent => println!("{}", answer()?),
        Some(j) if j != "-" => std::fs::write(j, answer()? + "\n")?,
        _ => {}
    }
    if a.multi_child || a.worker_child {
        // one of several destinations / a parallel worker on a clone: the parent reports
    } else if sums.len() == 1 {
        report::report(&sums[0], con, a.xcodebuild.as_deref());
    } else if a.xcodebuild.is_some() {
        report::report(&merged(&sums, sums.iter().all(|x| x.result == "passed")), con, a.xcodebuild.as_deref());
    } else {
        sums.iter().for_each(|x| report::report(x, con, None));
    }
    let code = if sums.iter().any(|x| x.start_error.is_some()) {
        70 // xcodebuild's exit status for it
    } else if sums.iter().all(|x| x.enumeration.is_some()) {
        0 // (-enumerate-tests: nothing ran)
    } else if !sums.iter().all(|x| !x.targets.is_empty()) {
        2
    } else if sums.iter().all(|x| x.result == "passed") {
        0
    } else {
        1
    };
    Ok((sums, code))
}

/// x86sim ctl test ARGS (the device: $X86SIM_DEVICE)
pub fn main(argv: Vec<String>) -> Result<i32> {
    let _ = *report::STARTED;
    if argv.first().map(String::as_str) == Some("fetch-platform") {
        return targets::fetch_platform(&argv[1..]);
    }
    let ctx: Xcodebuild = argv.iter().position(|a| a == "--xcodebuild-context").and_then(|i| serde_json::from_str(argv.get(i + 1)?).ok()).unwrap_or_default();
    let con = Console { json: argv.iter().zip(argv.iter().skip(1)).any(|(a, b)| a == "--json" && b == "-") || argv.iter().any(|x| x == "--json=-"), container: ctx.container, ..Default::default() };
    Ok(run(&argv, &crate::devlife::configured_device(), &con)?.1)
}

/// The engine for the xcodebuild stand-in in this process: `ctx` rides on the command line for its children
pub fn main_with(mut argv: Vec<String>, ctx: &Xcodebuild) -> Result<i32> {
    if *ctx != Xcodebuild::default() {
        argv.extend(["--xcodebuild-context".into(), serde_json::to_string(ctx)?]);
    }
    main(argv)
}

/// The MCP server's xctest_run: the run on a device in this process (nothing printed), its JSON answer (the summary,
/// or one per device)
pub fn run_json(argv: &[String], dev: &Path) -> Result<serde_json::Value> {
    let con = Console { json: true, silent: true, ..Default::default() };
    let mut argv = argv.to_vec();
    argv.extend(["--json".into(), "-".into()]);
    let (sums, code) = run(&argv, dev, &con)?;
    match sums.len() {
        0 => anyhow::bail!("x86sim test: exit {code}"),
        1 => Ok(serde_json::to_value(&sums[0])?),
        _ => Ok(serde_json::to_value(&sums)?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_lines() {
        let v = |x: &[&str]| x.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let a = Args::parse_args(&v(&["-only-testing:T/C", "--skip-testing=T/D", "x.xctestrun", "--parallel-testing=NO", "--timeout", "30"])).unwrap();
        assert_eq!((a.only_testing.clone(), a.skip_testing.clone(), a.xctestrun.as_deref(), a.parallel(), a.timeout), (v(&["T/C"]), v(&["T/D"]), Some("x.xctestrun"), Some(false), 30.0));
        assert_eq!(Args::parse_args(&v(&["--parallel-testing"])).unwrap().parallel(), Some(true));
        let nextgen = Args::parse_args(&v(&[
            "--shard-work-stealing",
            "--duration-history",
            "prev.json",
            "--class-reset",
            "--bisect-flake",
            "T/C/testFlaky",
            "--discover-macho",
        ]))
        .unwrap();
        assert!(nextgen.shard_work_stealing);
        assert_eq!(nextgen.duration_history.as_deref(), Some("prev.json"));
        assert!(nextgen.class_reset);
        assert_eq!(nextgen.bisect_flake.as_deref(), Some("T/C/testFlaky"));
        assert!(nextgen.discover_macho);
        assert!(Args::parse_args(&v(&["bogus"])).is_err());
        assert_eq!(strip_args(&v(&["--out", "o", "--json=x", "-a", "--quiet"]), &["--out", "--json"], &["--quiet"]), v(&["-a"]));
    }
}
