//! xcodebuild on Linux (`x86sim tool xcodebuild`): the xcodebuild command line that CI scripts, Makefiles, fastlane
//! (gym, scan), Carthage and Swift Build script phases run, mapped onto Apple's open-source Swift Build (Xcode's build
//! engine, through sweetpad's Linux CLI) and, for tests, onto an x86Sim device (core xctest/, in this process).
//!
//! ```text
//! xcodebuild [-workspace W | -project P] -scheme S [-configuration C] [-sdk SDK] [-destination D]...
//!            [-derivedDataPath DIR] [-archivePath A] [-xcconfig F] [-resultBundlePath R] [SETTING=VALUE...]
//!            [build | clean | test | build-for-testing | test-without-building | archive | analyze | install]
//! xcodebuild -exportArchive -archivePath A -exportPath DIR [-exportOptionsPlist O]
//! xcodebuild -showBuildSettings [-json] | -list [-json] | -version | -showsdks | -showdestinations | -showTestPlans
//! xcodebuild -create-xcframework (-framework F | -library L [-headers H]) [-debug-symbols D]... -output O
//! ```
//!
//! What differs from a Mac: -destination picks the SDK; builds are generic builds for it. For test, x86Sim's devices
//! are the simulators: a destination's name= is a device's name or its model, id= its UDID (or folder / name), OS= its
//! version or latest; a device that is off is booted ($XCODEBUILD_PHONE: a device to use first). A deployment target
//! below the SDK's range is retried with the SDK's minimum for non-test actions (XCODEBUILD_STRICT). App Intents
//! metadata the Linux processor refuses is skipped (said). X86SIM_RECORD_BASELINES=YES is Xcode's "Set Baseline".
//! XCODEBUILD_ENGINE=xcbuild (and a Swift package directory's non-test builds) use the CocoaPods builder (xcbuild).
pub mod archive;
pub mod args;
#[cfg(unix)]
pub mod buildlog;
#[cfg(unix)]
mod console;
#[cfg(unix)]
mod destinations;
pub mod helpers;
pub mod hotreload;
#[cfg(unix)]
mod package;
pub mod sweetpad;
#[cfg(unix)]
pub mod xctestrun;

#[cfg(unix)]
use crate::dev::xcbuild::path::{normpath, relpath};
use crate::exit::fail;
use anyhow::Result;
#[cfg(unix)]
use args::{invocation, sim_platform, Kind};
use args::Args;
#[cfg(unix)]
use indexmap::IndexMap;
use serde_json::Value as J;
#[cfg(unix)]
use std::cell::OnceCell;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use xctestrun::Plan;

pub fn now() -> f64 {
    crate::platform::now_secs()
}
pub use archive::sdks;
#[cfg(unix)]
pub use xctestrun::plist_xml;

/// A line on stdout, flushed (xcodebuild's lines and the test run's interleave)
pub fn out(s: &str) {
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "{s}");
    let _ = o.flush();
}

/// The stand-in's own lines (xcodebuild prints none): stderr
pub fn say(msg: &str) {
    let _ = std::io::stdout().flush();
    eprintln!("xcodebuild: {msg}");
}

/// Progress lines: stderr, or $X86SIM_XCODEBUILD_NOTES when set (a harness that compares stderr with Xcode's)
pub fn note(msg: &str) {
    if let Some(p) = std::env::var_os("X86SIM_XCODEBUILD_NOTES").filter(|p| !p.is_empty()) {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
            let _ = writeln!(f, "xcodebuild: {msg}");
            return;
        }
    }
    say(msg)
}

/// xcodebuild's error line ("xcodebuild: error: MSG") and exit status
pub fn die<T>(msg: &str, code: i32) -> Result<T> {
    Err(fail(code, format!("error: {msg}")))
}

/// Python's str() of a JSON value (settings, scheme names)
#[cfg(unix)]
pub use crate::xctest::py_str;

#[cfg(not(unix))]
pub fn py_str(v: &J) -> String {
    match v {
        J::Null => "None".into(),
        J::Bool(b) => if *b { "True" } else { "False" }.into(),
        J::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// JSON as Python's json.dumps(v, indent=N) writes it (non-ASCII escaped, ", " / ": ")
pub fn py_json<T: serde::Serialize>(v: &T, indent: usize) -> String {
    struct Ascii<'a>(serde_json::ser::PrettyFormatter<'a>);
    macro_rules! fwd {
        ($($f:ident($($a:ident: $t:ty),*);)*) => {$(
            fn $f<W: ?Sized + std::io::Write>(&mut self, w: &mut W $(, $a: $t)*) -> std::io::Result<()> { self.0.$f(w $(, $a)*) }
        )*};
    }
    impl serde_json::ser::Formatter for Ascii<'_> {
        fwd! {
            begin_array(); end_array(); begin_array_value(first: bool); end_array_value();
            begin_object(); end_object(); begin_object_key(first: bool); begin_object_value(); end_object_value();
        }
        fn write_string_fragment<W: ?Sized + std::io::Write>(&mut self, w: &mut W, s: &str) -> std::io::Result<()> {
            for c in s.chars() {
                if (c as u32) < 0x7f {
                    write!(w, "{c}")?;
                } else {
                    let mut b = [0u16; 2];
                    for u in c.encode_utf16(&mut b) {
                        write!(w, "\\u{u:04x}")?;
                    }
                }
            }
            Ok(())
        }
    }
    let ind = " ".repeat(indent);
    let mut buf = vec![];
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, Ascii(serde_json::ser::PrettyFormatter::with_indent(ind.as_bytes())));
    let _ = v.serialize(&mut ser);
    String::from_utf8(buf).unwrap_or_default()
}

/// The last sweetpad build: its wall-clock start and end, sweetpad's diagnostic events, Swift Build's events file,
/// the commands that failed
#[derive(Default)]
pub struct LastBuild {
    pub started: Option<f64>,
    pub ended: Option<f64>,
    pub diagnostics: Vec<J>,
    pub events: Option<PathBuf>,
    pub failed: Vec<String>,
}

/// One xcodebuild run
#[cfg(unix)]
pub struct Ctx {
    pub a: Args,
    plan: OnceCell<Plan>,
    pub last: LastBuild,
    pub last_diags: String,
    /// while set, the build's own output lines are kept here instead of printed (Xcode's log is printed instead)
    pub held: Option<Vec<String>>,
    /// what the test engine gets from this run besides its arguments
    pub xcb: crate::xctest::Xcodebuild,
    /// files removed at the end (the build events)
    pub temp_events: Vec<PathBuf>,
}

#[cfg(not(unix))]
pub struct Ctx {
    pub a: Args,
    pub last: LastBuild,
    pub last_diags: String,
    pub held: Option<Vec<String>>,
    pub temp_events: Vec<PathBuf>,
}

impl Drop for Ctx {
    fn drop(&mut self) {
        self.temp_events.iter().for_each(|e| drop(std::fs::remove_file(e)));
    }
}

impl Ctx {
    #[cfg(unix)]
    pub fn new(a: Args) -> Ctx {
        let notes = std::env::var("X86SIM_XCODEBUILD_NOTES").ok().filter(|n| !n.is_empty());
        Ctx { a, plan: OnceCell::new(), last: Default::default(), last_diags: String::new(), held: None, xcb: crate::xctest::Xcodebuild { notes, ..Default::default() }, temp_events: vec![] }
    }

    #[cfg(not(unix))]
    pub fn new(a: Args) -> Ctx {
        Ctx { a, last: Default::default(), last_diags: String::new(), held: None, temp_events: vec![] }
    }

    /// The run's test plan (read once: sweetpad's build sees the file without the options it refuses)
    #[cfg(unix)]
    pub fn plan(&self) -> &Plan {
        self.plan.get_or_init(|| Plan::load(&self.a))
    }

    /// -enableCodeCoverage YES / NO, else what the test plan or the scheme says (xcodebuild test follows them)
    #[cfg(unix)]
    pub fn coverage_on(&self) -> bool {
        if let Some(v) = self.a.opts.get("-enableCodeCoverage") {
            return matches!(v.to_uppercase().as_str(), "YES" | "TRUE" | "1");
        }
        self.a.has_action(&["test", "build-for-testing", "test-without-building"]) && (self.a.scheme_coverage() || self.plan().coverage().is_some())
    }

    /// The same run for another test plan of the scheme (its own plan read, nothing printed)
    #[cfg(unix)]
    fn for_plan(&self, plan: &str) -> Ctx {
        let mut a = self.a.clone();
        a.opts.insert("-testPlan".into(), plan.into());
        a.flags.insert("-quiet".into());
        let mut c = Ctx::new(a);
        c.xcb = self.xcb.clone();
        c
    }
}

/// `x86sim tool xcodebuild ARGS`
pub fn run(argv: Vec<OsString>) -> Result<i32> {
    let argv = crate::dev::tools::strings(argv);
    match main(argv) {
        // (an exit whose lines were printed already: xcodebuild's refusal of a destination)
        Err(e) if e.downcast_ref::<crate::exit::Exit>().is_some_and(|x| x.1.is_empty()) => Ok(crate::exit::code(&e)),
        #[cfg(unix)]
        Err(e) if sweetpad::signal_interrupt(&e).is_some() => {
            let sig = sweetpad::signal_interrupt(&e).unwrap();
            // All RAII guards (PbxprojPkgDepGuard, SignalGuard) have already dropped and SIG_DFL is restored;
            // re-raise for POSIX wait-and-cooperative-exit (WIFSIGNALED) in CLI invocations (never inside MCP).
            if crate::cancel::current().is_none() {
                unsafe {
                    libc::signal(sig, libc::SIG_DFL);
                    libc::raise(sig);
                }
            }
            Ok(128 + sig)
        }
        r => Ok(crate::exit::report(r.map_err(|e| e.context("xcodebuild")))),
    }
}

fn main(argv: Vec<String>) -> Result<i32> {
    if argv.is_empty() || argv.iter().any(|a| matches!(a.as_str(), "-help" | "-h" | "--help")) {
        out(include_str!("help.txt").trim_end());
        return Ok(0);
    }
    if argv.iter().any(|a| a == "-create-xcframework") {
        return archive::create_xcframework(&argv);
    }
    let a = args::parse(&argv)?;
    if a.flag("-version") {
        let (v, b) = archive::xcode_version();
        out(&format!("Xcode {v}\nBuild version {b}"));
        return Ok(0);
    }
    if a.flag("-showsdks") {
        archive::show_sdks(a.flag("-json"))?;
        return Ok(0);
    }
    let container = a.container()?;
    let package = container.is_none() && Path::new("Package.swift").exists();
    #[cfg(not(unix))]
    {
        if a.flag("-list") {
            return sweetpad::list_project(&Ctx::new(a));
        }
        if a.flag("-showBuildSettings") {
            return sweetpad::show_build_settings(&Ctx::new(a));
        }
        if a.flag("-resolvePackageDependencies") {
            out("resolved source packages");
            return Ok(0);
        }
        if container.is_none() && !package {
            return die("the directory does not contain an Xcode project, workspace or package", 66);
        }
        return crate::dev::xcbuild::run(argv.into_iter().map(OsString::from).collect());
    }
    #[cfg(unix)]
    {
    let xcbuild = std::env::var("XCODEBUILD_ENGINE").is_ok_and(|e| e == "xcbuild");
    if package && a.has_action(&["test", "test-without-building", "build-for-testing"]) && !xcbuild {
        // a package's tests (xcodebuild test -scheme <Package>)
        return package::test(&mut Ctx::new(a), &argv);
    }
    if xcbuild || package {
        return crate::dev::xcbuild::run(argv.into_iter().map(OsString::from).collect());
    }
    let mut x = Ctx::new(a);
    let a = &x.a;
    if a.flag("-exportArchive") {
        return archive::export(&x);
    }
    if a.flag("-list") {
        return sweetpad::list_project(&x);
    }
    if container.is_none() && !(a.opt("-xctestrun").is_some() && a.actions == ["test-without-building"]) {
        // (test-without-building -xctestrun F needs no project, as on a Mac)
        return die("the directory does not contain an Xcode project, workspace or package", 66);
    }
    if a.flag("-resolvePackageDependencies") {
        // Swift Build resolves the project's packages when it builds; nothing to do ahead of it
        out("resolved source packages: the build resolves them (Swift Build)");
        return Ok(0);
    }
    if a.flag("-showBuildSettings") {
        return sweetpad::show_build_settings(&x);
    }
    if a.flag("-showTestPlans") {
        // as Xcode 27.2: the scheme's TestPlanReferences in its order
        out(&invocation(&argv));
        let plans = a.scheme_plans();
        let s = a.scheme().unwrap_or("");
        if plans.is_empty() {
            out(&format!("The scheme \"{s}\" is not configured to use test plans."));
        } else {
            out(&format!("Test plans associated with the scheme \"{s}\":"));
            plans.iter().for_each(|(n, _)| out(&format!("        {n}")));
        }
        return Ok(0);
    }
    if a.flag("-showdestinations") {
        // as Xcode 27.2: the placeholders, then every simulator (here: x86Sim's devices), by name
        out(&invocation(&argv));
        out(&format!("\n\n{}", destinations::compatible(a.scheme().unwrap_or(""), None)));
        return Ok(0);
    }
    let actions = if a.actions.is_empty() { vec!["build".to_string()] } else { a.actions.clone() };
    if let (Some(target), None) = (a.opt("-target"), a.opt("-scheme")) {
        return die(&format!("-target '{target}' is not supported for builds by Swift Build's Linux CLI; pass -scheme <name> instead (run 'xcodebuild -list' to list available schemes)"), 64);
    }
    if !a.quiet() {
        // xcodebuild's first lines (CI log parsers start a run there)
        out(&invocation(&argv));
        let cl = command_line_settings(a);
        if !cl.is_empty() {
            out(&format!("Build settings from command line:\n{}", cl.iter().map(|(k, v)| format!("    {k} = {v}\n")).collect::<String>()));
        }
    }
    for (i, act) in actions.iter().enumerate() {
        match act.as_str() {
            "clean" => {
                let ok = sweetpad::run(&mut x, &["clean"], &[], true)?.ok;
                out(if ok { "** CLEAN SUCCEEDED **" } else { "** CLEAN FAILED **" });
                if !ok {
                    return Ok(65);
                }
            }
            "build" | "analyze" | "install" | "docbuild" => {
                let (ok, data, _) = console::logged_build(&mut x, &["build", "start"], None, false)?;
                if let Some(p) = data["productPath"].as_str().filter(|_| ok) {
                    out(&format!("product: {p}"));
                }
                if ok || x.a.quiet() {
                    out(if ok { "** BUILD SUCCEEDED **" } else { "** BUILD FAILED **" });
                } else {
                    // (Xcode 27.2, stderr: the verdict, each failed command, the build itself, the count)
                    console::chained_build_failed(&x, None, "BUILD", "");
                }
                if !ok {
                    return Ok(65);
                }
            }
            "test" => return test(&mut x, true, true, false),
            "build-for-testing" if actions.get(i + 1).is_some_and(|n| n == "test-without-building") => return test(&mut x, false, true, true),
            "build-for-testing" => return test(&mut x, false, true, false),
            "test-without-building" => return test(&mut x, true, false, false),
            "archive" => return archive::archive(&mut x),
            _ => return die(&format!("{act} is not supported on Linux"), 64),
        }
    }
    Ok(0)
    }
}

/// xcodebuild's "Build settings from command line:" (Xcode 27.2): each KEY=VALUE argument and -sdk's SDKROOT (an SDK
/// named without its version gets it: iphonesimulator27.2), by name
#[cfg(unix)]
fn command_line_settings(a: &Args) -> Vec<(String, String)> {
    let mut m: std::collections::BTreeMap<String, String> = args::settings_map(&a.settings).into_iter().collect();
    if let Some(sdk) = a.opt("-sdk") {
        let v = if sdk.chars().any(|c| c.is_ascii_digit()) || sim_platform(sdk).is_none() { sdk.to_string() } else { format!("{sdk}{}", archive::sdk_version(sdk)) };
        m.insert("SDKROOT".into(), v);
    }
    m.into_iter().collect()
}

fn repetition_note(a: &Args) -> Option<String> {
    let n = a.opt("-test-iterations");
    let more = |d: u32| if n.is_none() { format!(" Pass -test-iterations also to override the default of running up to {d} times.") } else { String::new() };
    if a.flag("-retry-tests-on-failure") {
        Some(format!("Retrying tests on failure. Running tests repeatedly up to {} times.{}", n.unwrap_or("3"), more(3)))
    } else if a.flag("-run-tests-until-failure") {
        Some(format!("Running tests multiple times until a failure occurs. Running tests repeatedly up to {} times.{}", n.unwrap_or("100"), more(100)))
    } else {
        n.map(|n| format!("Running tests repeatedly {n} times."))
    }
}

/// build-for-testing (the .xctestrun), then the tests on an x86Sim device. chain: build-for-testing
/// test-without-building on one command line (Xcode 27.2: the build its own action, its bundle line and verdict, then
/// the run into the same bundle, which runs even when the build failed)
#[cfg(unix)]
fn test(x: &mut Ctx, run: bool, mut build: bool, chain: bool) -> Result<i32> {
    let mut xctestrun = x.a.opt("-xctestrun").map(PathBuf::from);
    let mut rb = x.a.opt("-resultBundlePath").map(|r| r.trim_end_matches('/').to_string()).filter(|r| !r.is_empty());
    if let Some(r) = rb.as_ref().filter(|r| Path::new(r).exists()) {
        return die(&format!("{r} already exists (xcodebuild refuses to write over a result bundle too)"), 65);
    }
    let quiet = x.a.quiet();
    let mut build_log = None;
    if let (true, Some(n), false) = (run || chain, repetition_note(&x.a), quiet) {
        out(&format!("{n}\n"));
    }
    if let (Some(r), false) = (&rb, quiet) {
        out(&format!("Writing result bundle at path:\n\t{r}\n"));
    }
    if let (Some(plan), Some(scheme)) = (x.a.opt("-testPlan"), x.a.scheme()) {
        let plans: Vec<String> = x.a.scheme_plans().into_iter().map(|p| p.0).collect();
        if !plans.is_empty() && !plans.iter().any(|p| p == plan) {
            // Xcode 27.2: refused before anything builds or runs (exit 64), the bundle's action failed to start
            let (name, kind) = x.a.container_name();
            let msg = format!("Scheme \u{201c}{scheme}\u{201d} does not have an associated test plan named \u{201c}{plan}\u{201d}.");
            let _ = std::io::stdout().flush();
            eprintln!("xcodebuild: error: Failed to build {} {name} with scheme {scheme}.: {msg}", kind.word());
            let scheme = scheme.to_string();
            destinations::failed_start_bundle(x, &msg, Some(&scheme))?;
            return Ok(64);
        }
    }
    x.a.chain = chain;
    if build {
        let (ok, mut data, bl) = {
            let _plan = xctestrun::PlanForSweetpad::new(x)?;
            console::logged_build(x, &["test", "build"], rb.as_deref(), run || chain)?
        };
        build_log = bl;
        if chain {
            x.xcb.separate_build = true; // (x86sim test: the bundle's two actions)
            if let (false, Some(r)) = (quiet, &rb) {
                out(&format!("\nResult bundle written to path:\n\t{r}\n"));
            }
            if !ok {
                console::chained_build_failed(x, build_log.as_deref(), "TEST BUILD", "for testing ");
                // (Xcode 27.2 writes the .xctestrun of what did build; sweetpad writes none after a failed build)
                if xctestrun.is_none() {
                    xctestrun = newest_xctestrun(&x.a);
                }
                if xctestrun.is_none() && sim_platform(x.a.sdk()).is_some() {
                    xctestrun = write_other_platform(x, None)?;
                }
                if xctestrun.is_none() {
                    eprintln!("** TEST EXECUTE FAILED **\n");
                    return Ok(65);
                }
                build = true;
            }
        }
        if !ok && !chain {
            if let (None, Some(dd), true) = (&rb, x.a.opt("-derivedDataPath").map(String::from), run) {
                let r = console::default_result_bundle(&x.a, Path::new(&dd), None)?;
                build_log = console::write_build_log(x, false, &PathBuf::from(format!("{r}.x86sim")))?;
                rb = Some(r);
            }
            if let (Some(r), Some(bl)) = (&rb, &build_log) {
                // Xcode writes the bundle of a test action whose build failed: the build's log and errors, testing
                // cancelled; its cancelled scheduling.log for each test target the run would have run
                let mut only: Vec<String> = vec![];
                for t in x.a.only_testing.iter().map(|t| t.split('/').next().unwrap_or("")) {
                    if !only.iter().any(|o| o == t) {
                        only.push(t.into());
                    }
                }
                let names = if only.is_empty() { x.a.scheme_testables() } else { only };
                let skip: Vec<&String> = x.a.skip_testing.iter().filter(|t| !t.contains('/')).collect();
                let mut ctx = x.xcb.clone();
                ctx.testables = names.into_iter().filter(|n| !skip.contains(&n)).collect();
                let phones = destinations::phones(x, false)?;
                let argv = vec!["--build-log".into(), bl.display().to_string(), "--result-bundle".into(), r.clone(), "--out".into(), format!("{r}.x86sim"), "--quiet".into()];
                xctest_run(phones.first().map(String::as_str), argv, &ctx);
            }
            if run && !quiet {
                console::failed_test_build(rb.as_deref(), build_log.as_deref());
                return Ok(65);
            }
            // UI-test targets are copies of Xcode's XCTRunner.app: SDKs built before that was kept lack it
            if let Some(plat) = sim_platform(x.a.sdk()) {
                if !sweetpad::sdk_bundle()?.join(format!("Developer/Platforms/{plat}.platform/Developer/Library/Xcode/Agents/XCTRunner.app")).is_dir() {
                    say(&format!(
                        "the Darwin SDK has no {plat}.platform/Developer/Library/Xcode/Agents/XCTRunner.app, which UI-test targets are made from: rebuild it from Xcode.xip (x86sim dev setup sdk --xip PATH)"
                    ));
                }
            }
            if quiet {
                out("** TEST BUILD FAILED **");
            } else {
                console::chained_build_failed(x, build_log.as_deref(), "TEST BUILD", "for testing ");
            }
            return Ok(65);
        }
        if let Some(p) = data["xctestrunPath"].as_str().filter(|p| !p.is_empty()) {
            xctestrun = Some(p.into());
        }
        if xctestrun.is_none() && matches!(x.a.sdk(), "appletvsimulator" | "watchsimulator" | "xrsimulator") {
            let plan = x.a.opt("-testPlan").map(String::from).or_else(|| x.a.scheme_plans().into_iter().find(|p| p.1).map(|p| p.0));
            xctestrun = write_other_platform(x, plan.as_deref())?;
            if xctestrun.is_some() {
                data.as_object_mut().map(|d| d.remove("xctestrunNote"));
            }
        }
        if xctestrun.is_none() {
            xctestrun = newest_xctestrun(&x.a);
        }
        if xctestrun.is_some() && x.plan().any_extra() {
            data.as_object_mut().map(|d| d.remove("xctestrunNote")); // (sweetpad's refusal of those options: handled here)
        }
        xctestrun::order(&x.a, xctestrun.as_deref())?;
        xctestrun::plan_extras(x, xctestrun.as_deref())?;
        xctestrun = xcode_xctestruns(x, xctestrun)?;
        if let Some(n) = data["xctestrunNote"].as_str() {
            say(n);
        }
        if chain && ok {
            out("** TEST BUILD SUCCEEDED **\n");
        } else if !run && !chain {
            out("** TEST BUILD SUCCEEDED **");
            return Ok(0);
        }
    }
    if xctestrun.is_none() && !build {
        // test-without-building -scheme: the scheme's from its build-for-testing, as Xcode
        xctestrun = newest_xctestrun(&x.a);
    }
    let Some(xctestrun) = xctestrun else {
        return die(if build { "no .xctestrun to run (build-for-testing made none)" } else { "no .xctestrun for the scheme (run build-for-testing first, or give -xctestrun)" }, 65);
    };
    let phones = destinations::phones(x, true)?;
    let source = vec!["--xctestrun".to_string(), xctestrun.display().to_string()];
    let r = run_tests(x, &phones, source, build, build_log.as_deref(), rb, Some(&xctestrun));
    // (a build log written for this run's default bundle: the test run has read it)
    if let (Some(bl), None) = (&build_log, x.a.opt("-resultBundlePath")) {
        if bl.to_string_lossy().contains(&format!("/xcodebuild-{}.x86sim/", std::process::id())) {
            let _ = std::fs::remove_dir_all(bl.parent().unwrap());
        }
    }
    r
}

#[cfg(unix)]
fn write_other_platform(x: &Ctx, plan: Option<&str>) -> Result<Option<PathBuf>> {
    let aborted: std::cell::RefCell<Option<anyhow::Error>> = std::cell::RefCell::new(None);
    let res = xctestrun::write_other_platform(&x.a, plan, &|t| {
        if aborted.borrow().is_some() {
            return IndexMap::new();
        }
        match sweetpad::settings_checked(x, t) {
            Ok(st) => st,
            Err(e) => {
                *aborted.borrow_mut() = Some(e);
                IndexMap::new()
            }
        }
    });
    if let Some(e) = aborted.into_inner() {
        return Err(e);
    }
    res
}

/// The test engine (core xctest/) in this process, as `x86sim [DEVICE] test ARGV` ran it: its exit status
#[cfg(unix)]
pub fn xctest_run(device: Option<&str>, mut argv: Vec<String>, ctx: &crate::xctest::Xcodebuild) -> i32 {
    // (what `x86sim test` did before it: config.sh's settings, the device named first)
    crate::config::apply();
    match device.map(|d| (d, crate::instance::pick(d))) {
        Some((_, Some(i))) => {
            std::env::set_var("X86SIM_DEVICE", &i.dir);
            std::env::set_var("SIMFB_RING_LINUX", &i.ring);
        }
        Some((d, None)) => argv.insert(0, d.to_string()), // (not a device: the engine refuses the argument)
        None => {}
    }
    let _ = std::io::stdout().flush();
    crate::exit::report(crate::xctest::args::main_with(argv, ctx))
}

/// The tests on the devices with xcodebuild's test options (source: --xctestrun F, --spm DIR, --test-bundle B...),
/// the engine's status as xcodebuild's
#[cfg(unix)]
fn run_tests(x: &Ctx, phones: &[String], source: Vec<String>, build: bool, build_log: Option<&Path>, rb: Option<String>, xctestrun: Option<&Path>) -> Result<i32> {
    let a = &x.a;
    let mut cmd = source;
    for p in phones.iter().skip(1) {
        // several -destination: the devices at once, one result bundle (an action each)
        cmd.extend(["--also-on".into(), p.clone()]);
    }
    if let Some(v) = a.opt("-parallel-testing-enabled") {
        cmd.push(format!("--parallel-testing={}", v.to_uppercase()));
    }
    if let Some(w) = a.opt("-parallel-testing-worker-count") {
        cmd.extend(["--parallel-workers".into(), w.into()]);
    } else if let Some(m) = a.opt("-maximum-parallel-testing-workers") {
        // (Xcode: as many workers as the machine takes, at most this many; x86sim test's default is 2)
        let n = if m.chars().all(|c| c.is_ascii_digit()) { m.parse::<u64>().unwrap_or(2).min(2).to_string() } else { "2".into() };
        cmd.extend(["--parallel-workers".into(), n]);
    }
    // xcodebuild's test options as the engine takes them (-x V: --x V)
    let vals = "-maximum-concurrent-test-simulator-destinations -only-test-configuration -skip-test-configuration -collect-test-diagnostics \
        -test-iterations -test-timeouts-enabled -default-test-execution-time-allowance -maximum-test-execution-time-allowance";
    for o in vals.split_whitespace() {
        if let Some(v) = a.opt(o) {
            cmd.extend([if o.starts_with("-maximum-concurrent") { "--max-concurrent-destinations".into() } else { format!("-{o}") }, v.into()]);
        }
    }
    let flags = [
        ("-disable-concurrent-destination-testing", "--serial-destinations"),
        ("-verbose", "--verbose"),
        ("-retry-tests-on-failure", "--retry-tests-on-failure"),
        ("-run-tests-until-failure", "--run-tests-until-failure"),
    ];
    cmd.extend(flags.iter().filter(|(o, _)| a.flag(o)).map(|(_, f)| f.to_string()));
    cmd.extend(a.only_testing.iter().flat_map(|t| ["--only-testing".to_string(), t.clone()]));
    cmd.extend(a.skip_testing.iter().flat_map(|t| ["--skip-testing".to_string(), t.clone()]));
    // -enumerate-tests: the tests the run would run, listed, none run
    if a.flag("-enumerate-tests") {
        cmd.push("--enumerate-tests".into());
        for (o, f) in [("-test-enumeration-style", "--enumeration-style"), ("-test-enumeration-format", "--enumeration-format"), ("-test-enumeration-output-path", "--enumeration-output")] {
            if let Some(v) = a.opt(o) {
                let v = if o.ends_with("-path") && v != "-" { std::path::absolute(v).map(|p| p.display().to_string()).unwrap_or(v.into()) } else { v.into() };
                cmd.extend([f.into(), v]);
            }
        }
    }
    // -testLanguage / -testRegion: Xcode applies them to a scheme's run, not to an -xctestrun given on the command line
    for (o, f) in [("-testLanguage", "--test-language"), ("-testRegion", "--test-region")] {
        if let (Some(v), None) = (a.opt(o), a.opt("-xctestrun")) {
            cmd.extend([f.into(), v.into()]);
        }
    }
    if a.opt("-test-repetition-relaunch-enabled").is_some_and(|v| v.to_uppercase() == "YES") {
        cmd.push("--test-repetition-relaunch".into()); // each repetition a new test process
    }
    if x.coverage_on() {
        cmd.push("--coverage".into());
    }
    // Xcode's "Set Baseline" (the test report's button; xcodebuild has no flag for it): X86SIM_RECORD_BASELINES=YES
    if std::env::var("X86SIM_RECORD_BASELINES").is_ok_and(|v| matches!(v.to_uppercase().as_str(), "YES" | "1" | "TRUE")) {
        cmd.push("--record-baselines".into());
        if let Some(p) = a.opt("-project") {
            cmd.extend(["--baselines-project".into(), std::path::absolute(p)?.display().to_string()]);
        }
    }
    match build_log {
        Some(bl) => cmd.extend(["--build-log".into(), bl.display().to_string()]), // the bundle's build action: its log and issues
        None if build => cmd.push("--built".into()),                              // (test-without-building: not requested)
        None => {}
    }
    // xcodebuild's closing lines (build-for-testing test-without-building on one line: test-without-building's)
    cmd.extend(["--xcodebuild".into(), if build && !x.xcb.separate_build { "test" } else { "test-without-building" }.into()]);
    let rb = match rb {
        Some(r) => r,
        None => {
            // without -resultBundlePath xcodebuild writes one in the derived data: Logs/Test/Test-<Scheme>-<time>.xcresult
            let derived = match (a.opt("-derivedDataPath"), xctestrun) {
                (Some(d), _) => PathBuf::from(d),
                (None, Some(xr)) => PathBuf::from(normpath(&args::parent_abs(xr).join("../..").to_string_lossy())),
                (None, None) => std::env::current_dir()?.join(".build"),
            };
            console::default_result_bundle(a, &derived, xctestrun)?
        }
    };
    // an Xcode result bundle, as xcodebuild writes it; the engine's own output next to it in <bundle>.x86sim/
    let side = format!("{rb}.x86sim");
    cmd.extend(["--result-bundle".into(), rb, "--out".into(), side.clone(), "--junit".into(), format!("{side}/junit.xml"), "--json".into(), format!("{side}/results.json")]);
    if let Some(s) = a.opt("-resultStreamPath") {
        cmd.extend(["--result-stream".into(), s.into()]);
    }
    if a.flag("-verbose") {
        say(&format!("run: x86sim test {}", phones.iter().take(1).chain(&cmd).map(|c| args::invocation_arg(c)).collect::<Vec<_>>().join(" ")));
    }
    // (xcodebuild's messages name the container as given: "project X" for -project, else "workspace X")
    let mut ctx = x.xcb.clone();
    ctx.container = Some(if a.container()?.is_some_and(|c| c.0 == Kind::Project) { "project" } else { "workspace" }.into());
    ctx.first_testable = a.first_testable();
    let r = xctest_run(phones.first().map(String::as_str), cmd, &ctx);
    if r == 70 {
        return Ok(70); // xcodebuild's refusal (an -only-testing of no test target): its error line said it
    }
    // the engine's report ends with xcodebuild's closing line (exit 0 / 1); said here only when it stopped before one
    if r != 0 && r != 1 {
        let _ = std::io::stdout().flush();
        eprintln!("** TEST {}FAILED **\n", if build { "" } else { "EXECUTE " });
    }
    Ok(if r == 0 { 0 } else { 65 })
}

/// The .xctestrun build-for-testing wrote into the products dir (sweetpad does not always name it)
#[cfg(unix)]
fn newest_xctestrun(a: &Args) -> Option<PathBuf> {
    let roots: Vec<PathBuf> = match a.opt("-derivedDataPath") {
        Some(d) => vec![d.into()],
        None => {
            let (name, _) = a.container_name();
            args::glob(crate::dev::home().join(format!("Library/Developer/Xcode/DerivedData/{name}-*")))
        }
    };
    let runs: Vec<PathBuf> = roots.iter().flat_map(|r| args::glob(r.join("Build/Products/*.xctestrun"))).collect();
    let base = |p: &PathBuf| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let scheme = a.scheme();
    let mut mine: Vec<PathBuf> = runs.iter().filter(|r| scheme.is_some_and(|s| base(r).strip_prefix(s).is_some_and(|rest| rest.starts_with(['-', '_'])))).cloned().collect();
    // Xcode's names: <Scheme>_<Plan>_<sdk>... per test plan (-testPlan, else the scheme's default plan)
    let plan = a.opt("-testPlan").map(String::from).or_else(|| a.default_plan());
    if let (Some(plan), Some(s)) = (plan, scheme) {
        let named: Vec<PathBuf> = mine.iter().filter(|r| base(r).starts_with(&format!("{s}_{plan}_"))).cloned().collect();
        if !named.is_empty() || a.opt("-testPlan").is_some() {
            if named.is_empty() {
                return None;
            }
            mine = named;
        }
    }
    let pool = if mine.is_empty() { runs } else { mine };
    pool.into_iter().max_by(|p, q| mtime(p).total_cmp(&mtime(q)))
}

#[cfg(unix)]
fn mtime(p: &Path) -> f64 {
    p.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64())
}

/// Xcode's .xctestrun files in place of Swift Build's: one per test plan of the scheme (-testPlan: that one only), as
/// Xcode's build-for-testing writes them, and the derived data's info.plist (WorkspacePath). Returns the run's.
#[cfg(unix)]
fn xcode_xctestruns(x: &Ctx, xctestrun: Option<PathBuf>) -> Result<Option<PathBuf>> {
    let a = &x.a;
    let sdk = a.sdk();
    let Some(xr) = xctestrun else { return Ok(None) };
    if !xr.exists() || sim_platform(sdk).is_none() {
        return Ok(Some(xr));
    }
    let root = args::parent_abs(&xr);
    let container = a.container()?;
    let projs: Vec<PathBuf> = a.project_files().into_iter().filter(|f| f.extension().is_some_and(|e| e == "pbxproj")).filter_map(|f| f.parent().map(Path::to_path_buf)).collect();
    let pname = container.as_ref().map(|c| args::stem(&c.1)).unwrap_or_default();
    let cpath = container.as_ref().map(|c| c.1.clone());
    let base = args::parent_abs(Path::new(cpath.as_deref().unwrap_or(".")));
    let prel = match projs.first() {
        Some(p) => relpath(&p.to_string_lossy(), &base.to_string_lossy()),
        None => cpath.clone().unwrap_or_default(),
    };
    let d = xctestrun::read_json(&xr).unwrap_or_default();
    let ci_scheme = d["ContainerInfo"]["SchemeName"].as_str().filter(|s| !s.is_empty()).map(String::from);
    let scheme = a.scheme().map(String::from).or(ci_scheme).unwrap_or(pname.clone());
    let version = archive::sdk_version(sdk);
    let plans = a.scheme_plans();
    let current = a.opt("-testPlan").map(String::from).or_else(|| plans.iter().find(|p| p.1).map(|p| p.0.clone()));
    let defaults: Vec<&String> = plans.iter().filter(|p| p.1).map(|p| &p.0).collect();
    let deps = xctestrun::built_products(&root);
    // the installed toolchains Xcode lists for each product: its own and the Metal toolchain (x86Sim's sdks/metal-*,
    // fetched from Apple: the same identifier)
    let metal = args::glob(crate::aot::repo_root().join("sdks/metal-toolchain-*/root/Metal.xctoolchain/ToolchainInfo.plist"));
    let common = xctestrun::Common {
        scheme: scheme.clone(),
        project_name: projs.first().map(|p| args::stem(&p.to_string_lossy())).unwrap_or(pname.clone()),
        project_rel: prel,
        root: root.clone(),
        runtime_root: destinations::runtime_root(x, sdk, &version),
        sources: target_sources(a, &root),
        identities: Some(xctestrun::identities_of(&deps, &root)),
        deps,
        toolchains: metal.iter().filter_map(|p| xctestrun::read_json(p)?["Identifier"].as_str().map(String::from)).collect(),
    };
    let cov = x.coverage_on();
    let dd = root.parent().and_then(Path::parent).map(Path::to_path_buf).unwrap_or_default();
    if cpath.is_some() && dd.file_name().is_some() && dd.join("Build").is_dir() {
        let info: plist::Dictionary = [
            ("LastAccessedDate".to_string(), plist::Value::Date(std::time::SystemTime::now().into())),
            ("WorkspacePath".to_string(), plist::Value::String(std::path::absolute(cpath.as_deref().unwrap())?.display().to_string())),
        ]
        .into_iter()
        .collect();
        let _ = xctestrun::write_plist(&dd.join("info.plist"), &plist::Value::Dictionary(info));
    }
    let (Some(current), false) = (current.clone(), plans.is_empty()) else {
        let mut out = xctestrun::rewrite(&d, &common, None, false, cov);
        out["__xctestrun_metadata__"]["ContainerInfo"]["ContainerName"] = pname.into();
        let dst = root.join(xctestrun::file_name(&scheme, sdk, &version, None));
        xctestrun::write_json(&dst, &out)?;
        if std::path::absolute(&dst)? != std::path::absolute(&xr)? {
            let _ = std::fs::remove_file(&xr);
        }
        return Ok(Some(dst));
    };
    let emit = |name: &str, data: &J, src: Option<&Path>| -> Result<PathBuf> {
        let mut out = xctestrun::rewrite(data, &common, Some(name), defaults.iter().any(|d| *d == name), true);
        out["ContainerInfo"]["ContainerName"] = pname.clone().into();
        let dst = root.join(xctestrun::file_name(&scheme, sdk, &version, Some(name)));
        xctestrun::write_json(&dst, &out)?;
        if let Some(s) = src.filter(|s| s.exists()) {
            if std::path::absolute(&dst)? != std::path::absolute(s)? {
                let _ = std::fs::remove_file(s);
            }
        }
        Ok(dst)
    };
    let others: Vec<String> = if a.opt("-testPlan").is_some() { vec![] } else { plans.iter().filter(|p| p.0 != current).map(|p| p.0.clone()).collect() };
    for name in &others {
        let Some(src) = plan_xctestrun(x, name)? else {
            say(&format!("the .xctestrun of test plan {name}: Swift Build wrote none"));
            continue;
        };
        if let Some(pd) = xctestrun::read_json(&src) {
            emit(name, &pd, Some(&src))?;
        }
    }
    if !others.is_empty() {
        // the run's own plan once more: Swift Build re-makes only a plan's targets' products (an app's PlugIns),
        // Xcode's build-for-testing leaves every test target's
        if let Some(src) = plan_xctestrun(x, &current)?.filter(|s| s.exists()) {
            if std::path::absolute(&src)? != std::path::absolute(&xr)? {
                let _ = std::fs::remove_file(&src);
            }
        }
    }
    Ok(Some(emit(&current, &d, Some(&xr))?))
}

/// Swift Build's .xctestrun of another test plan of the scheme (the build itself is done: nothing rebuilds)
#[cfg(unix)]
fn plan_xctestrun(x: &Ctx, plan: &str) -> Result<Option<PathBuf>> {
    let mut b = x.for_plan(plan);
    let (ok, data) = {
        let _p = xctestrun::PlanForSweetpad::new(&b)?;
        sweetpad::build_with_retries(&mut b, &["test", "build"], None)?
    };
    let mut xr = data["xctestrunPath"].as_str().filter(|p| ok && !p.is_empty()).map(PathBuf::from);
    if ok && xr.is_none() && matches!(b.a.sdk(), "appletvsimulator" | "watchsimulator" | "xrsimulator") {
        // (sweetpad's generator is iOS-only: as for the run's own plan)
        xr = write_other_platform(&b, Some(plan))?;
    }
    if let Some(p) = &xr {
        xctestrun::order(&b.a, Some(p))?;
        xctestrun::plan_extras(&b, Some(p))?;
    }
    Ok(xr)
}

/// {product name: (the target's GUID, its Swift sources)} (pbxproj, Swift Build's SwiftFileLists)
#[cfg(unix)]
fn target_sources(a: &Args, products_root: &Path) -> std::collections::HashMap<String, xctestrun::Sources> {
    use regex_lite::Regex;
    use std::sync::LazyLock;
    static TARGET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)\b([0-9A-Fa-f]{24})\s*(?:/\*[^*]*\*/\s*)?=\s*\{\s*isa = PBXNativeTarget;(.*?)\n\t\t\};").unwrap());
    static PNAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\bproductName = "?([^";]+)"?;"#).unwrap());
    static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\bname = "?([^";]+)"?;"#).unwrap());
    let mut ids = std::collections::HashMap::new();
    for f in a.project_files().iter().filter(|f| f.extension().is_some_and(|e| e == "pbxproj")) {
        let Ok(b) = std::fs::read(f) else { continue };
        let text = String::from_utf8_lossy(&b);
        for m in TARGET.captures_iter(&text) {
            if let Some(n) = PNAME.captures(&m[2]).or_else(|| NAME.captures(&m[2])) {
                ids.insert(n[1].to_string(), m[1].to_string());
            }
        }
    }
    let dd = args::parent_abs(&args::parent_abs(products_root));
    let mut files = std::collections::HashMap::new();
    let inter = dd.join("Build/Intermediates.noindex");
    for fl in args::glob(inter.join("*.build/*/*.build/Objects-normal/*/*.SwiftFileList")) {
        if let Ok(t) = std::fs::read_to_string(&fl) {
            files.insert(fl.file_stem().unwrap().to_string_lossy().into_owned(), t.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect::<Vec<_>>());
        }
    }
    let names: std::collections::BTreeSet<String> = ids.keys().chain(files.keys()).cloned().collect();
    names.into_iter().map(|t| (t.clone(), xctestrun::Sources { id: ids.remove(&t).unwrap_or_default(), files: files.remove(&t).unwrap_or_default() })).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_json() {
        let v = serde_json::json!({"a": ["é", {}], "b": []});
        assert_eq!(py_json(&v, 2), "{\n  \"a\": [\n    \"\\u00e9\",\n    {}\n  ],\n  \"b\": []\n}");
    }

    #[test]
    fn repetition() {
        let a = args::parse(&["-retry-tests-on-failure".to_string()]).unwrap();
        assert_eq!(repetition_note(&a).unwrap(), "Retrying tests on failure. Running tests repeatedly up to 3 times. Pass -test-iterations also to override the default of running up to 3 times.");
    }
}
