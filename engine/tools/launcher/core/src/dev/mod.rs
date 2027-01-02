//! Develop: build apps on Linux and run them on the phones. The dev toolchain derives from omarchy-apple-dev
//! (credited in NOTICE; tools/dev/UPSTREAM.toml records the upstream commit it matches):
//!   - status (status.rs): every piece of the toolchain, as `x86sim dev status`, MCP dev_status and the hub show it;
//!   - setup (setup/): what `x86sim dev setup` installs (Swift, xtool, the Darwin SDK from Xcode.xip or the no-Xcode
//!     sysroot, rcodesign, ipsw, pymobiledevice3, Swift Build, CocoaPods, Carthage, XcodeGen, Tuist, Rust targets,
//!     .NET), one background job at a time (setup/job.rs) so the hub and MCP see the same progress; never sudo;
//!   - tools (tools.rs): `x86sim tool NAME`, the programs other programs run by name, and their wrappers;
//!   - projects, build() and run() (here): detect a project, build it for a phone's platform under the build lock,
//!     install and launch (the key loop); Metro for React Native (build/pods.rs);
//!   - convert (convert/): an Xcode project as an xtool package; intentbuilder.rs: `x86sim tool intentbuilderc`;
//!   - real iPhones (device/: USB, the tailnet, LLDB, the console, crash reports);
//!   - App Store builds (ship/: signing, provisioning, App Store Connect, offline validation, .xcarchive);
//!   - the no-Xcode mode's builds for a real iPhone (nosdk/);
//!   - macOS apps (shipmac/: the .app, Developer ID signing and provisioning, notarization);
//!   - Flutter's simulator (debug), device and App Store builds (flutter/, build/flutter.rs).
//!
//! The dev toolchain's own non-Rust files (Swift, Ruby, JS, C#, patches, templates) are in tools/dev (assets()); the
//! external tools' versions in tools/dev/pins.toml (pins.rs).
//!
//!   - project.rs: what kind of project a directory is; build/: building it (every kind);
//!   - the SDK tools Swift Build runs: ib/ (ibtool), momc.rs, xcstrings.rs (with py.rs, pyplist.rs, xmltree.rs);
//!   - pbxproj.rs, xcbuild/ (the CocoaPods workspace builder), shims.rs (the PATH shims), xcodebuild/, xcrun.rs.
#[cfg(unix)]
use crate::aot::{repo_root, scratch};
#[cfg(unix)]
use crate::instance::Instance;
#[cfg(unix)]
use anyhow::{bail, Context, Result};
#[cfg(unix)]
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
pub mod build;
pub mod convert;
#[cfg(unix)]
pub mod darwin_exec;
#[cfg(unix)]
pub mod device;
#[cfg(unix)]
pub mod flutter;
pub mod hotreload;
pub mod ib;
pub mod intentbuilder;
#[cfg(unix)]
pub mod metal;
pub mod momc;
#[cfg(unix)]
pub mod nosdk;
pub mod pbxproj;
pub mod pins;
pub mod project;
pub mod py;
pub mod pyplist;
#[cfg(unix)]
pub mod setup;
pub mod shims;
#[cfg(unix)]
pub mod ship;
#[cfg(unix)]
pub mod shipmac;
#[cfg(unix)]
pub mod status;
pub mod tools;
pub mod xcbuild;
pub mod xcodebuild;
pub mod xcrun;
pub mod xcstrings;
pub mod xmltree;

pub use project::{Kind, Project};
#[cfg(unix)]
pub use setup::job::{cancel_job, job, start_job, tail_bytes, Job};
#[cfg(unix)]
pub use setup::{install_swift, run_installer, setup_lldb, swift_url, verify};
#[cfg(unix)]
pub use status::{status, Piece, Status};

/// Recursively sorts dictionary keys inside a plist Value so XML/binary plists are deterministic.
pub fn sorted_plist(v: plist::Value) -> plist::Value {
    match v {
        plist::Value::Dictionary(d) => {
            let mut items: Vec<(String, plist::Value)> = d
                .into_iter()
                .map(|(k, val)| (k, sorted_plist(val)))
                .collect();
            items.sort_by(|a, b| a.0.cmp(&b.0));
            plist::Value::Dictionary(items.into_iter().collect())
        }
        plist::Value::Array(a) => plist::Value::Array(a.into_iter().map(sorted_plist).collect()),
        other => other,
    }
}

/// Cross-platform repo root helper (delegates to `crate::aot::repo_root()` on Unix).
pub fn repo_root_dir() -> PathBuf {
    #[cfg(unix)]
    {
        crate::aot::repo_root()
    }
    #[cfg(not(unix))]
    {
        if let Some(r) = std::env::var_os("X86SIM_ROOT").filter(|v| !v.is_empty()) {
            return PathBuf::from(r);
        }
        crate::canonical_current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."))
    }
}

/// Cross-platform current executable path (delegates to `crate::aot::bin()` on Unix).
pub fn current_bin() -> PathBuf {
    #[cfg(unix)]
    {
        crate::aot::bin()
    }
    #[cfg(not(unix))]
    {
        crate::canonical_current_exe().unwrap_or_else(|_| PathBuf::from("x86sim.exe"))
    }
}

/// The Swift x86Sim installs when there is none: 6.4 matches Xcode 27's SDK
pub const SWIFT_VERSION: &str = "6.4.2";

pub(crate) fn home() -> PathBuf {
    crate::platform::home_dir()
}

/// An environment variable that is set and not empty
pub fn var(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}

pub(crate) fn xdg(var: &str, dflt: &str) -> PathBuf {
    crate::platform::xdg_dir(var, dflt)
}

/// The dev toolchain's own files (tools/dev: Swift packages, Ruby / JS preloads, patches, templates, pins.toml)
pub fn assets() -> PathBuf {
    repo_root_dir().join("tools/dev")
}

/// Where x86Sim keeps what it installs for development itself (the Swift toolchain when the system has none, the
/// tool wrappers' bin and shim dirs)
pub fn dev_home() -> PathBuf {
    std::env::var_os("X86SIM_DEV_HOME").map(PathBuf::from).unwrap_or_else(|| xdg("XDG_DATA_HOME", ".local/share").join("x86sim-dev"))
}

/// Where the dev toolchain's downloads and builds live (unchanged from omarchy-apple-dev: nothing is downloaded again):
/// $XDG_DATA_HOME/omarchy-apple-dev/NAME
pub fn data_dir(name: &str) -> PathBuf {
    xdg("XDG_DATA_HOME", ".local/share").join("omarchy-apple-dev").join(name)
}

/// The setup job's files and build logs
#[cfg(unix)]
pub fn work_dir() -> PathBuf {
    scratch().join("dev")
}

#[cfg(unix)]
fn settings_path() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join("x86sim/develop.json")
}

/// SwiftPM's SDK dir, as SwiftPM picks it: $XDG_CONFIG_HOME/swiftpm when that is set, else ~/.swiftpm. A launcher
/// started from the desktop often has no XDG_CONFIG_HOME while setup ran in a terminal that had it: env() then sets it
/// for the children, so both see the same SDK.
fn swiftpm_dir() -> PathBuf {
    match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(x) => PathBuf::from(x).join("swiftpm"),
        None if !home().join(".swiftpm/swift-sdks").exists() && home().join(".config/swiftpm/swift-sdks").exists() => home().join(".config/swiftpm"),
        None => home().join(".swiftpm"),
    }
}

pub fn sdk_bundle() -> PathBuf {
    swiftpm_dir().join("swift-sdks/darwin.artifactbundle")
}

#[cfg(unix)]
pub use unix_impl_reexports::*;

#[cfg(unix)]
mod unix_impl_reexports {
    use super::*;

/// The environment the toolchain runs with: x86Sim's own Swift (if installed) and ~/.local/bin (xtool, rcodesign,
/// ipsw) first on PATH, XDG_CONFIG_HOME matching sdk_bundle()
pub fn env() -> Vec<(String, String)> {
    let mut path: Vec<PathBuf> = vec![];
    let managed = dev_home().join("swift/usr/bin");
    let own_swift = managed.join("swift").exists();
    if own_swift {
        path.push(managed);
    }
    path.push(home().join(".local/bin"));
    if let Some(p) = std::env::var_os("PATH") {
        path.extend(std::env::split_paths(&p).filter(|d| !d.as_os_str().is_empty()));
    }
    for d in ["/usr/local/bin", "/usr/bin", "/bin"] {
        if !path.iter().any(|p| p == Path::new(d)) {
            path.push(d.into());
        }
    }
    let mut v = vec![("PATH".to_string(), std::env::join_paths(path).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default())];
    if std::env::var_os("XDG_CONFIG_HOME").is_none() && swiftpm_dir() == home().join(".config/swiftpm") {
        v.push(("XDG_CONFIG_HOME".into(), home().join(".config").to_string_lossy().into_owned()));
    }
    // the curses aliases setup makes for a swift.org toolchain (Arch has no narrow ncurses)
    let compat = setup::curses::compat_dir();
    if own_swift && compat.is_dir() {
        let old = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
        v.push(("LD_LIBRARY_PATH".into(), if old.is_empty() { compat.to_string_lossy().into_owned() } else { format!("{}:{old}", compat.display()) }));
    }
    v
}

/// A Command with env()
pub fn command(prog: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut c = Command::new(prog);
    c.envs(env());
    c
}

/// A program on env()'s PATH
pub fn which(cmd: &str) -> Option<PathBuf> {
    let path = env().into_iter().find(|(k, _)| k == "PATH").map(|(_, v)| v).unwrap_or_default();
    std::env::split_paths(&path).map(|d| d.join(cmd)).find(|p| p.is_file())
}

/// A program's stdout when it succeeds (env())
pub(crate) fn output(prog: &Path, args: &[&str]) -> Option<String> {
    let o = command(prog).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).to_string())
}

/// The installed Swift: (path, version) of the swift on env()'s PATH
pub fn swift() -> Option<(PathBuf, String)> {
    let p = which("swift")?;
    let v = output(&p, &["--version"]).unwrap_or_default();
    let ver = v.split_whitespace().skip_while(|w| *w != "version").nth(1).unwrap_or("?").to_string();
    Some((p, ver))
}

/// /etc/os-release's ID, ID_LIKE, VERSION_ID
pub(crate) fn linux_id() -> (String, String, String) {
    let s = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
    let get = |k: &str| s.lines().find_map(|l| l.strip_prefix(&format!("{k}="))).unwrap_or("").trim_matches('"').to_string();
    (get("ID"), get("ID_LIKE"), get("VERSION_ID"))
}

/// Runs a command with its output passed to `say` line by line (stdout and stderr together). Returns the exit code.
pub fn stream(mut cmd: Command, say: &mut dyn FnMut(&str)) -> Result<i32> {
    let (r, w) = std::io::pipe()?;
    let w2 = w.try_clone()?;
    // in an MCP call that can be cancelled: a process group of its own, killed when the call is (a terminal's Ctrl-C
    // still reaches it otherwise)
    let has_cancel = crate::cancel::current().is_some();
    if has_cancel {
        cmd.process_group(0);
    }
    let mut child = cmd.stdout(w).stderr(w2).stdin(Stdio::null()).spawn().with_context(|| format!("running {:?}", cmd.get_program()))?;
    drop(cmd);
    let pgid = has_cancel.then_some(child.id() as libc::pid_t);
    let st = xcodebuild::sweetpad::drain_child_lines(&mut child, r, pgid, None, xcodebuild::sweetpad::ORPHAN_PIPE_EOF_GRACE, |raw_line| {
        let trimmed = raw_line.strip_suffix(b"\n").unwrap_or(raw_line);
        say(&String::from_utf8_lossy(trimmed));
        Ok(())
    })?;
    let rc = st.code().unwrap_or(-1);
    crate::cancel::check()?;
    Ok(rc)
}

// ---------------------------------------------------------------------------------------------------------------
// projects

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Settings {
    /// recently built projects, newest first
    pub recent: Vec<PathBuf>,
    /// the phone the last run used (its folder)
    pub phone: String,
    /// the Xcode.xip path last typed in
    pub xip: String,
}

pub fn load_settings() -> Settings {
    std::fs::read(settings_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub fn save_settings(s: &Settings) -> Result<()> {
    let p = settings_path();
    std::fs::create_dir_all(p.parent().unwrap())?;
    crate::aot::write_json(&p, s)
}

pub fn remember(dir: &Path, phone: Option<&str>) {
    let mut s = load_settings();
    let dir = dir.canonicalize().unwrap_or(dir.to_path_buf());
    s.recent.retain(|d| d != &dir);
    s.recent.insert(0, dir);
    s.recent.truncate(12);
    if let Some(p) = phone {
        s.phone = p.to_string();
    }
    let _ = save_settings(&s);
}

/// `x86sim dev projects --json`: the recent app projects
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct Projects {
    pub schema: crate::json::Schema<1>,
    pub projects: Vec<Project>,
}

pub fn project(dir: &Path) -> Result<Project> {
    let dir = dir.canonicalize().with_context(|| format!("{} not found", dir.display()))?;
    anyhow::ensure!(dir.is_dir(), "{} is not a directory", dir.display());
    project::describe(&dir)
}

/// The recent projects that still exist
pub fn recent() -> Vec<Project> {
    load_settings().recent.iter().filter_map(|d| d.canonicalize().ok()).filter(|d| d.is_dir()).filter_map(|d| project::describe(&d).ok()).collect()
}

/// `xtool new NAME` in PARENT (a SwiftUI app); its platforms are widened to every simulator x86Sim runs (the template
/// has iOS and macOS only). Returns the project dir.
pub fn new_project(name: &str, parent: &Path, say: &mut dyn FnMut(&str)) -> Result<PathBuf> {
    anyhow::ensure!(
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && name.chars().next().is_some_and(|c| c.is_ascii_alphabetic()),
        "the name must be letters, digits and _ (a Swift identifier)"
    );
    std::fs::create_dir_all(parent)?;
    let dir = parent.join(name);
    anyhow::ensure!(!dir.exists(), "{} already exists", dir.display());
    let xt = home().join(".local/bin/xtool");
    anyhow::ensure!(xt.exists(), "xtool is not installed: x86sim dev setup toolchain");
    let mut c = command(&xt);
    c.args(["new", name, "--skip-setup"]).current_dir(parent);
    anyhow::ensure!(stream(c, say)? == 0, "xtool new failed");
    let pkg = dir.join("Package.swift");
    if let Ok(s) = std::fs::read_to_string(&pkg) {
        if !s.contains(".tvOS(") {
            let s = s.replacen(".macOS(.v14),", ".macOS(.v14),\n        .tvOS(.v17),\n        .watchOS(.v10),\n        .visionOS(.v1),", 1);
            std::fs::write(&pkg, s)?;
        }
    }
    Ok(dir)
}

// ---------------------------------------------------------------------------------------------------------------
// build and run

#[derive(Debug, Clone)]
pub struct BuildOpts {
    /// ios, tvos, watchos, xros (a phone's Instance::platform)
    pub platform: String,
    pub release: bool,
}

/// One Swift build at a time on this computer (they are heavy): an flock on the work dir's build.lock
struct BuildLock(std::fs::File);
impl BuildLock {
    fn take(say: &mut dyn FnMut(&str)) -> Result<BuildLock> {
        std::fs::create_dir_all(work_dir())?;
        let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(work_dir().join("build.lock"))?;
        use std::os::fd::AsRawFd;
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            say("waiting for another build to finish…");
            unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) };
        }
        Ok(BuildLock(f))
    }
}
impl Drop for BuildLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Builds a project for a simulator of the platform (build/: every kind). Output goes to `say` and to
/// work_dir()/build-<name>.log. Returns the .app.
pub fn build(dir: &Path, o: &BuildOpts, say: &mut dyn FnMut(&str)) -> Result<PathBuf> {
    let p = project(dir)?;
    // what x86sim dev setup installs, checked here so the error names the setup step
    match p.kind {
        Kind::Rust if o.platform == "ios" => {
            let mut why = setup::rust::missing();
            why.extend(status().pieces.iter().filter(|x| x.id == "sdk" && x.state != "ok").map(|x| format!("{}: {}", x.title, x.detail)));
            anyhow::ensure!(why.is_empty(), "the Rust iOS build is not ready ({}); see x86sim dev status", why.join("; "));
        }
        Kind::Xtool | Kind::Dotnet => {
            let st = status();
            if !st.ready_sim {
                let why: Vec<String> =
                    st.pieces.iter().filter(|x| matches!(x.id, "swift" | "xtool" | "sdk") && x.state != "ok" && x.state != "warn").map(|x| format!("{}: {}", x.title, x.detail)).collect();
                if !why.is_empty() {
                    bail!("the toolchain is not ready ({}); see x86sim dev status", why.join("; "));
                }
            }
        }
        _ => {}
    }
    let app = logged(&p, say, |say| build::build(&p, &o.platform, false, o.release, say))?;
    remember(&p.dir, None);
    Ok(app)
}

/// An unsigned device build (React Native / Expo: what `x86sim dev device` signs and installs with xtool; Rust, .NET)
pub fn device_build(dir: &Path, release: bool, say: &mut dyn FnMut(&str)) -> Result<PathBuf> {
    let p = project(dir)?;
    logged(&p, say, |say| build::build(&p, "ios", true, release, say))
}

/// A build under the build lock, its output to `say` and to work_dir()/build-<name>.log
fn logged(p: &Project, say: &mut dyn FnMut(&str), f: impl FnOnce(&mut dyn FnMut(&str)) -> Result<PathBuf>) -> Result<PathBuf> {
    let _lock = BuildLock::take(say)?;
    let log_path = work_dir().join(format!("build-{}.log", p.name));
    let mut log = std::fs::File::create(&log_path).ok();
    let r = f(&mut |l: &str| {
        if let Some(f) = log.as_mut() {
            let _ = writeln!(f, "{l}");
        }
        say(l);
    });
    r.map_err(|e| {
        if let Some(f) = log.as_mut() {
            let _ = writeln!(f, "error: {e:#}");
        }
        anyhow::anyhow!("{e:#} (log: {})", log_path.display())
    })
}

#[derive(Debug, Clone)]
pub struct RunOpts {
    pub release: bool,
    /// start the phone when it's off (else an error)
    pub start: bool,
    /// skip the build: install the last one
    pub no_build: bool,
    /// arguments for the app
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunResult {
    pub phone: String,
    pub app: PathBuf,
    pub bundle_id: String,
    pub installed: String,
    pub launched: String,
    pub secs: f64,
}

fn x86sim_cli(args: &[&std::ffi::OsStr]) -> Result<String> {
    let out = crate::cancel::output(Command::new(crate::aot::x86sim_cli()).args(args).current_dir(repo_root()).stdin(Stdio::null())).context("running x86sim")?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("{}", if err.is_empty() { text } else { err });
    }
    Ok(text)
}

/// The phone's state from the monitor: (state, home)
fn phone_state(inst: &Instance) -> (String, bool) {
    crate::instance::summaries_unprobed(0).into_iter().find(|s| s.id == inst.id).map(|s| (s.state, s.home)).unwrap_or(("off".into(), false))
}

/// Waits until the phone runs (its home screen, or for runtimes the detector doesn't know, just running)
pub fn wait_running(inst: &Instance, secs: u64, say: &mut dyn FnMut(&str)) -> Result<()> {
    let t0 = Instant::now();
    let mut said = String::new();
    loop {
        let (state, home) = phone_state(inst);
        if state != said {
            say(&format!("{}: {state}", inst.name));
            said = state.clone();
        }
        if state == "running" && (home || t0.elapsed() > Duration::from_secs(120)) {
            return Ok(());
        }
        if state == "off" && t0.elapsed() > Duration::from_secs(30) {
            bail!("{} did not start (see its boot log in the launcher)", inst.name);
        }
        anyhow::ensure!(t0.elapsed() < Duration::from_secs(secs), "{} not running after {secs} s", inst.name);
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// The key loop: build for the phone's platform, start the phone if asked, install and launch
pub fn run(dir: &Path, inst: &Instance, o: &RunOpts, say: &mut dyn FnMut(&str)) -> Result<RunResult> {
    let t0 = Instant::now();
    let p = project(dir)?;
    let app = if o.no_build {
        p.app.clone().context("no earlier build (xtool/<App>.app, target/ios-sim/<App>.app for Rust): build first")?
    } else {
        build(&p.dir, &BuildOpts { platform: inst.platform.clone(), release: o.release }, say)?
    };
    let bundle_id = crate::apps::bundle_id(&app).unwrap_or(p.bundle_id.clone());
    // a Debug React Native / Expo build loads its JavaScript from Metro
    if p.kind.is_js() && !o.release {
        build::pods::start_metro(&p.dir, p.kind.as_str(), say)?;
    }
    let (state, _) = phone_state(inst);
    if state == "off" {
        anyhow::ensure!(o.start, "{} is off: start it (launcher, MCP sim_start) or pass --start", inst.name);
        say(&format!("== start {}", inst.name));
        crate::sim::start(&inst.dir)?;
        wait_running(inst, 1200, say)?;
    } else if state != "running" {
        wait_running(inst, 1200, say)?;
    }
    say(&format!("== install {} on {}", bundle_id, inst.name));
    // a phone that just started may not answer installs yet: retry for a few minutes (as the fork's sim-run.sh)
    let mut installed = String::new();
    for i in 0..8 {
        match x86sim_cli(&["install".as_ref(), inst.dir.as_os_str(), app.as_os_str()]) {
            Ok(a) => {
                installed = a;
                break;
            }
            Err(e) if i < 7 && format!("{e:#}").contains("no answer") => {
                say("the device does not answer yet; trying again in 20 s");
                std::thread::sleep(Duration::from_secs(20));
            }
            Err(e) => return Err(e.context("install")),
        }
    }
    say(&installed);
    say(&format!("== launch {bundle_id}"));
    let mut a: Vec<&std::ffi::OsStr> = vec!["launch".as_ref(), inst.dir.as_os_str(), "--terminate-running-process".as_ref(), bundle_id.as_ref()];
    a.extend(o.args.iter().map(|s| std::ffi::OsStr::new(s.as_str())));
    let mut launched = String::new();
    for i in 0..6 {
        match x86sim_cli(&a) {
            Ok(l) => {
                launched = l;
                break;
            }
            Err(e) if i < 5 && !format!("{e:#}").contains("unknown to FrontBoard") => {
                say(&format!("launch: {e:#}; trying again in 15 s"));
                std::thread::sleep(Duration::from_secs(15));
            }
            Err(e) => return Err(e.context("launch")),
        }
    }
    say(&launched);
    remember(&p.dir, Some(&inst.id));
    Ok(RunResult { phone: inst.name.clone(), app, bundle_id, installed, launched, secs: t0.elapsed().as_secs_f64() })
}

#[derive(Debug, Clone, Serialize)]
pub struct TestResult {
    pub run: RunResult,
    /// the app's pid after the wait (None: it exited or crashed)
    pub pid: Option<String>,
    pub screenshot: Option<PathBuf>,
    pub passed: bool,
}

/// A smoke test: run, wait `secs`, check the app is still running, take a screenshot
pub fn smoke_test(dir: &Path, inst: &Instance, o: &RunOpts, secs: u64, shot: Option<&Path>, say: &mut dyn FnMut(&str)) -> Result<TestResult> {
    let r = run(dir, inst, o, say)?;
    say(&format!("== wait {secs} s"));
    std::thread::sleep(Duration::from_secs(secs));
    let pid = x86sim_cli(&["pidof".as_ref(), inst.dir.as_os_str(), r.bundle_id.as_ref()]).ok().filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()));
    let out = shot.map(Path::to_path_buf).unwrap_or_else(|| work_dir().join(format!("test-{}-{}.png", r.bundle_id, inst.id)));
    let screenshot = x86sim_cli(&["io".as_ref(), inst.dir.as_os_str(), "screenshot".as_ref(), out.as_os_str()]).ok().map(|_| out).filter(|p| p.exists());
    say(&format!("pid: {}", pid.as_deref().unwrap_or("not running")));
    if let Some(s) = &screenshot {
        say(&format!("screenshot: {}", s.display()));
    }
    Ok(TestResult { passed: pid.is_some(), run: r, pid, screenshot })
}

// ---------------------------------------------------------------------------------------------------------------
// pass-throughs (the CLI runs them on the terminal; MCP captures them)

/// The command for a verb: device / ship / ship-mac -> `x86sim dev VERB` (device/, ship/ (flutter/ for a Flutter
/// app), shipmac/), in their own process: MCP's time limit and output capture
pub fn passthrough(verb: &str, dir: &Path, args: &[String]) -> Result<Command> {
    anyhow::ensure!(matches!(verb, "device" | "ship" | "ship-mac"), "unknown verb {verb}");
    let mut c = command(crate::aot::bin());
    c.args(["dev", verb]).args(args).current_dir(dir);
    Ok(c)
}

/// The phone a dev command is about: a name / folder / path, else the only running phone, else the one the last run
/// used, else the only phone
pub fn pick_phone(key: Option<&str>) -> Result<Instance> {
    let names = || crate::instance::list().iter().map(|i| i.name.clone()).collect::<Vec<_>>().join(", ");
    if let Some(k) = key.filter(|k| !k.is_empty()) {
        return crate::instance::find(k).ok_or_else(|| anyhow::anyhow!("no device {k:?} (devices: {})", names()));
    }
    let running: Vec<_> = crate::instance::summaries_unprobed(0).into_iter().filter(|s| s.state != "off").collect();
    if running.len() == 1 {
        return crate::instance::find(&running[0].id).context("device vanished");
    }
    if running.is_empty() {
        let last = load_settings().phone;
        if let Some(i) = crate::instance::find(&last).filter(|_| !last.is_empty()) {
            return Ok(i);
        }
        let all = crate::instance::list();
        if all.len() == 1 {
            return Ok(all[0].clone());
        }
    }
    bail!("say which device (--phone NAME; devices: {})", names())
}

// ---------------------------------------------------------------------------------------------------------------
// MCP tools (x86sim mcp merges these into its list and sends dev_* calls here)

pub fn mcp_tools() -> Vec<serde_json::Value> {
    use serde_json::json;
    let phone = json!({"type": "string", "description": "the device: its name, folder (device-a64-qa) or path. Default: the only running device, else the one the last run used"});
    let project =
        json!({"type": "string", "description": "the project directory: an xtool project (Package.swift + xtool.yml), or a React Native / Expo app (package.json; pods, build and Metro are handled)"});
    let args = json!({"type": "array", "items": {"type": "string"}});
    vec![
        json!({"name": "dev_status", "description": "Develop: the app toolchain's state: Swift, xtool, the iOS SDK (and its simulator platforms), device tools; ready_sim says whether simulator builds work. Includes the running / last setup job with its step and log tail, and the recent projects.",
               "inputSchema": {"type": "object", "properties": {}}}),
        json!({"name": "dev_setup", "description": "Start installing a piece of the toolchain in the background (no root needed; poll dev_status for its progress). step: all (Swift if missing, then the installer, then a test build), swift (swift.org's toolchain into the user's data dir), toolchain (xtool built from source ~7 min, rcodesign, ipsw, pymobiledevice3), sdk (needs xip: the path of an Xcode 27 .xip the user downloaded from developer.apple.com), repair (after an x86Sim update or a Swift swap: rewrites the tool files other programs run and re-registers the SDK; downloads nothing), verify (build a new app end to end), lldb (the Swift toolchain's lldb for debug_start: a private libpython, ~75 MB; debug_start also does it on first use), cocoapods (a pinned user-local Ruby and CocoaPods, ~70 MB: pod install for React Native / Expo apps and Flutter plugins with a Podfile), swiftbuild (Apple's open-source Swift Build with sweetpad's Linux front end, ~220 MB: builds Xcode projects and workspaces, and the xcodebuild stand-in), carthage (Carthage built from source: apps with a Cartfile; dev_build / dev_run then bootstrap their dependencies first), xcodegen (XcodeGen built from source: apps with a project.yml; dev_build / dev_run generate the project first), tuist (Tuist's ProjectDescription for Linux: apps with a Tuist Project.swift, generated with XcodeGen; needs xcodegen too), rust (rustup's iOS targets: Rust apps), dotnet (.NET for iOS: its own SDK and the iOS workload, ~1.5 GB), flutter (Flutter's iOS gen_snapshot built for this Linux host from the Dart SDK its DEPS pins, about 7 GB: Flutter apps' device builds).",
               "inputSchema": {"type": "object", "properties": {"step": {"type": "string", "enum": setup::job::STEPS.iter().filter(|s| **s != "xcode").collect::<Vec<_>>()}, "mode": {"type": "string", "enum": ["full", "no-xcode"]}, "xip": {"type": "string"}}, "required": ["step"]}}),
        json!({"name": "dev_setup_cancel", "description": "Stop the running setup job.", "inputSchema": {"type": "object", "properties": {}}}),
        json!({"name": "dev_new", "description": "Make a new SwiftUI app project (xtool new) in parent (default: ~/x86sim-apps), set up for every simulator platform. Returns its directory.",
               "inputSchema": {"type": "object", "properties": {"name": {"type": "string", "description": "a Swift identifier, e.g. HelloApp"}, "parent": {"type": "string"}}, "required": ["name"]}}),
        json!({"name": "dev_projects", "description": "Recently built app projects: name, kind, bundle id, directory, last build.", "inputSchema": {"type": "object", "properties": {}}}),
        json!({"name": "dev_build", "description": "Build an app project for the simulator (xtool: xtool dev build, then the app laid out as Xcode does, icon included; an .xcodeproj / .xcworkspace: Swift Build; React Native / Expo: CocoaPods + xcbuild; a Rust cargo package: cargo for aarch64-apple-ios-sim; .NET for iOS: NativeAOT; Kotlin Multiplatform: the shared framework linked, then the xtool app; Flutter: a debug build with the simulator's JIT engine, as flutter run on a Mac, release refused), for a device's platform (or platform: ios, tvos, watchos, xros). Returns the .app path and the build log's tail.",
               "inputSchema": {"type": "object", "properties": {"project": project, "phone": phone, "platform": {"type": "string", "enum": ["ios", "tvos", "watchos", "xros"]}, "release": {"type": "boolean"}}, "required": ["project"]}}),
        json!({"name": "dev_run", "description": "Build an app project for a device, install it and launch it (the edit-build-run loop). start=true boots the device first when it is off (minutes). args go to the app. Returns the bundle id, the install / launch answers and the log's tail.",
               "inputSchema": {"type": "object", "properties": {"project": project, "phone": phone, "start": {"type": "boolean"}, "release": {"type": "boolean"}, "no_build": {"type": "boolean"}, "args": args}, "required": ["project"]}}),
        json!({"name": "dev_test", "description": "Smoke-test an app project on a device: build, install, launch, wait secs (default 10), check it is still running, take a screenshot (PNG path in the answer). passed=false when the app died.",
               "inputSchema": {"type": "object", "properties": {"project": project, "phone": phone, "start": {"type": "boolean"}, "secs": {"type": "integer"}, "screenshot": {"type": "string"}}, "required": ["project"]}}),
        json!({"name": "dev_device", "description": "x86sim dev device in the project: build, sign, install and launch on a real iPhone over USB or the tailnet (needs a paired iPhone and xtool auth). args are x86sim dev device's (e.g. [\"--rsd\", HOST, PORT, \"App.ipa\", \"--console\", \"20\", \"--symbolicate\"], [\"--over-tailnet\", \"100.x.y.z\", \"App.ipa\"], [\"symbolicate\", \"crash.ips\", \"--binary\", \"App\"]); interactive LLDB is not available here (LLDB_CMDS scripts it). A Flutter app: its release device build (build/ios-linux/Runner.ipa) installed with xtool; args are KEY=VALUE dart defines. Runs up to 30 minutes; returns the output's tail.",
               "inputSchema": {"type": "object", "properties": {"project": project, "args": args}, "required": ["project"]}}),
        json!({"name": "dev_ship", "description": "x86sim dev ship in the project (a Flutter app: its device build from dev_device or x86sim dev flutter build): an App Store .ipa, signed (the local TEST identity unless ASC_KEY_ID is set) and validated offline; args [\"--upload\"] uploads to TestFlight (needs ASC_KEY_ID, ASC_ISSUER_ID, ASC_KEY_PATH in the environment), [\"--device\", TEAMID] a device build, [\"--simulator\"], [\"--xcarchive\"] an .xcarchive too; or a step on its own: [\"validate\", IPA], [\"upload\", IPA], [\"publish\", IPA, NOTES_JSON], [\"xcarchive\", APP], [\"provision-dev\", \"--bundle-id\", ID], [\"sign-dev\", APP, OUT_IPA], [\"fill-team-prefix\", \"--team\", TEAMID, APP] (x86sim dev ship --help lists them). ship_mac=true builds the package's macOS .app instead (x86sim dev ship-mac: signed with the Developer ID identity in DEVELOPER_ID_DIR, else ad hoc, zipped; args [\"--notarize\"] notarizes and staples it (ASC_KEY_ID, ASC_ISSUER_ID, ASC_KEY_PATH); [\"provision\"] makes its Developer ID profiles). Returns the output's tail.",
               "inputSchema": {"type": "object", "properties": {"project": project, "args": args, "ship_mac": {"type": "boolean"}}, "required": ["project"]}}),
        json!({"name": "dev_reload", "description": "Reload the JavaScript of the React Native / Expo apps connected to Metro (what pressing r in Metro does; edits already arrive by Fast Refresh). dev_run starts Metro for a Debug build.",
               "inputSchema": {"type": "object", "properties": {}}}),
        json!({"name": "dev_convert", "description": "Convert an Xcode project to an xtool package (Package.swift, xtool.yml, Info.plist, Sources/ links) in <project dir>/omarchy-xtool. args: x86sim dev convert's options (--out DIR, --target NAME, --configuration NAME, --bundle-id ID).",
               "inputSchema": {"type": "object", "properties": {"xcodeproj": {"type": "string"}, "args": args}, "required": ["xcodeproj"]}}),
    ]
}

/// Last `n` lines of collected output
fn last_lines<S: std::borrow::Borrow<str>>(v: &[S], n: usize) -> String {
    v[v.len().saturating_sub(n)..].join("\n")
}

/// An MCP call's error with the last 40 lines of its output
fn with_tail<T>(r: Result<T>, log: &[String]) -> Result<T> {
    r.map_err(|e| anyhow::anyhow!("{e:#}\n{}", last_lines(log, 40)))
}

/// A pass-through run with a time limit, output collected without blocking on orphan pipe writers or invalid UTF-8
fn captured(mut c: Command, secs: u64) -> Result<(i32, Vec<String>)> {
    c.process_group(0);
    let (r, w) = std::io::pipe()?;
    let w2 = w.try_clone()?;
    let mut child = c.stdout(w).stderr(w2).stdin(Stdio::null()).spawn()?;
    drop(c);
    let pid = child.id() as libc::pid_t;
    let mut lines: Vec<String> = Vec::new();
    match xcodebuild::sweetpad::drain_child_lines_bounded(
        &mut child,
        r,
        Some(pid),
        None,
        Some(Duration::from_secs(secs)),
        xcodebuild::sweetpad::ORPHAN_PIPE_EOF_GRACE,
        |raw_line| {
            let trimmed = raw_line.strip_suffix(b"\n").unwrap_or(raw_line);
            let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
            lines.push(String::from_utf8_lossy(trimmed).into_owned());
            Ok(())
        },
    ) {
        Ok(st) => Ok((st.code().unwrap_or(-1), lines)),
        Err(e) if e.downcast_ref::<xcodebuild::sweetpad::WallTimeoutError>().is_some() || crate::cancel::requested() => Ok((124, lines)),
        Err(e) => Err(e),
    }
}

pub fn mcp_call(name: &str, a: &serde_json::Value) -> Result<serde_json::Value> {
    use serde_json::json;
    let s = |k: &str| -> String { a[k].as_str().unwrap_or("").to_string() };
    let strs = |k: &str| -> Vec<String> { a[k].as_array().map(|v| v.iter().filter_map(|x| x.as_str().map(String::from)).collect::<Vec<_>>()).unwrap_or_default() };
    let mut log: Vec<String> = vec![];
    Ok(match name {
        "dev_status" => {
            let st = status();
            let tail = st.job.as_ref().map(|j| last_lines(&tail_bytes(&j.log, 6000).lines().collect::<Vec<_>>(), 30));
            json!({"status": st, "job_log_tail": tail, "recent": recent()})
        }
        "dev_setup" => {
            let mut args = vec![];
            if !s("mode").is_empty() {
                args.extend(["--mode".to_string(), s("mode")]);
            }
            if !s("xip").is_empty() {
                args.extend(["--xip".to_string(), s("xip")]);
            }
            let j = start_job(&s("step"), &args)?;
            json!({"job": j, "note": "runs in the background: poll dev_status (job.step, job.progress, job_log_tail)"})
        }
        "dev_setup_cancel" => {
            cancel_job()?;
            json!({"cancelled": true})
        }
        "dev_new" => {
            let parent = if s("parent").is_empty() { home().join("x86sim-apps") } else { PathBuf::from(s("parent")) };
            let d = new_project(&s("name"), &parent, &mut |l| log.push(l.to_string()))?;
            remember(&d, None);
            json!({"project": project(&d)?, "log": last_lines(&log, 20)})
        }
        "dev_projects" => json!({"projects": recent()}),
        "dev_build" => {
            let platform = if !s("platform").is_empty() {
                s("platform")
            } else if !s("phone").is_empty() {
                pick_phone(Some(&s("phone")))?.platform
            } else {
                "ios".into()
            };
            let r = build(Path::new(&s("project")), &BuildOpts { platform, release: a["release"].as_bool().unwrap_or(false) }, &mut |l| log.push(l.to_string()));
            let app = with_tail(r, &log)?;
            json!({"app": app, "bundle_id": crate::apps::bundle_id(&app), "log_tail": last_lines(&log, 25)})
        }
        "dev_run" | "dev_test" => {
            let inst = pick_phone(a["phone"].as_str())?;
            let o = RunOpts { release: a["release"].as_bool().unwrap_or(false), start: a["start"].as_bool().unwrap_or(false), no_build: a["no_build"].as_bool().unwrap_or(false), args: strs("args") };
            let dir = PathBuf::from(s("project"));
            let mut say = |l: &str| log.push(l.to_string());
            let r = if name == "dev_run" {
                run(&dir, &inst, &o, &mut say).map(|r| json!(r))
            } else {
                let shot = a["screenshot"].as_str().map(PathBuf::from);
                smoke_test(&dir, &inst, &o, a["secs"].as_u64().unwrap_or(10), shot.as_deref(), &mut say).map(|t| json!(t))
            };
            json!({"result": with_tail(r, &log)?, "log_tail": last_lines(&log, 25)})
        }
        "dev_device" | "dev_ship" => {
            let verb = if name == "dev_device" {
                "device"
            } else if a["ship_mac"].as_bool().unwrap_or(false) {
                "ship-mac"
            } else {
                "ship"
            };
            let (rc, out) = captured(passthrough(verb, Path::new(&s("project")), &strs("args"))?, 1800)?;
            json!({"exit": rc, "ok": rc == 0, "output_tail": last_lines(&out, 60)})
        }
        "dev_reload" => {
            build::pods::reload()?;
            json!({"reloaded": true})
        }
        "dev_convert" => {
            let mut args = vec![s("xcodeproj")];
            args.extend(strs("args"));
            let (lines, r) = convert::main(&args);
            let mut out: Vec<String> = lines
                .into_iter()
                .map(|l| match l {
                    convert::Line::Out(s) | convert::Line::Err(s) => s,
                })
                .collect();
            let rc = r.as_ref().map_or_else(crate::exit::code, |_| 0);
            if let Err(e) = r {
                out.push(format!("{e:#}"));
            }
            json!({"exit": rc, "ok": rc == 0, "output_tail": last_lines(&out, 60)})
        }
        _ => bail!("unknown tool {name}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_escapes_orphan_pipe_writer_and_handles_invalid_utf8_and_wall_timeout() {
        // Orphan grandchild holding stdout/stderr + raw invalid UTF-8 bytes must return promptly without hanging or aborting.
        let started = Instant::now();
        let mut c = Command::new("/bin/sh");
        c.args(["-c", "(sleep 4) & printf 'ok\\n\\377bad\\n'; exit 0"]);
        let (rc, lines) = captured(c, 5).unwrap();
        assert_eq!(rc, 0);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(lines[0], "ok");
        assert!(lines[1].ends_with("bad"), "{lines:?}");
        assert!(started.elapsed() < Duration::from_secs(2), "took {:?}", started.elapsed());

        // Wall-clock timeout returns 124 and terminates the stalled process group.
        let t0 = Instant::now();
        let mut c2 = Command::new("/bin/sh");
        c2.args(["-c", "sleep 30"]);
        let (rc2, _) = captured(c2, 1).unwrap();
        assert_eq!(rc2, 124);
        assert!(t0.elapsed() < Duration::from_secs(5), "took {:?}", t0.elapsed());
    }
}
}

#[cfg(not(unix))]
pub fn which(cmd: &str) -> Option<PathBuf> {
    crate::platform::find_on_path(cmd)
}

#[cfg(not(unix))]
pub use win_dev_dispatch::*;

#[cfg(not(unix))]
mod win_dev_dispatch {
    use super::*;
    use anyhow::{Context, Result};

    /// Locates a bundled or PATH-installed Windows native tool (e.g. `OpenAppleMacrosServer.exe`,
    /// `SWBBuildService.exe`, `xtool.exe`, `actool.exe`, `rcodesign.exe`, `darwinkit-pkgtools.exe`).
    pub fn find_win_tool(name: &str) -> Option<PathBuf> {
        let exe_name = if name.ends_with(".exe") {
            name.to_string()
        } else {
            format!("{name}.exe")
        };
        if let Ok(cur) = crate::canonical_current_exe() {
            if let Some(bin_dir) = cur.parent() {
                let sib = bin_dir.join(&exe_name);
                if sib.is_file() {
                    return Some(sib);
                }
            }
        }
        #[cfg(windows)]
        {
            let home_bin = crate::sim_backend::workstation::darwinkit_home()
                .join("bin")
                .join(&exe_name);
            if home_bin.is_file() {
                return Some(home_bin);
            }
        }
        crate::platform::find_on_path(&exe_name)
    }

    /// Describes an Apple/iOS/macOS app project directory natively on Windows.
    pub fn project(dir: &Path) -> Result<Project> {
        let canon = dir
            .canonicalize()
            .with_context(|| format!("{} not found", dir.display()))?;
        let clean = crate::strip_win_verbatim_prefix(&canon);
        anyhow::ensure!(clean.is_dir(), "{} is not a directory", clean.display());
        super::project::describe(&clean)
    }

    /// Builds the native Windows `dev status` JSON report (zero WSL spawn required).
    pub fn windows_dev_status() -> serde_json::Value {
        let bundle = super::sdk_bundle();
        let mut platforms: Vec<String> = std::fs::read_dir(bundle.join("Developer/Platforms"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                e.file_name()
                    .to_string_lossy()
                    .strip_suffix(".platform")
                    .map(String::from)
            })
            .collect();
        platforms.sort();
        let swiftc = find_win_tool("swiftc");
        let clang = find_win_tool("clang");
        let ninja = super::xcbuild::find_ninja().map(PathBuf::from);
        let xtool = find_win_tool("xtool");
        let actool = find_win_tool("actool");
        let pkgtools = find_win_tool("darwinkit-pkgtools");
        let rcodesign = find_win_tool("rcodesign");
        let macros_server = find_win_tool("OpenAppleMacrosServer");
        let swb_service = find_win_tool("SWBBuildService");
        let sdk_ready = bundle.is_dir() && !platforms.is_empty();
        let ready_sim = swiftc.is_some() && xtool.is_some() && sdk_ready;

        serde_json::json!({
            "platform": "windows",
            "arch": std::env::consts::ARCH,
            "sdk_bundle": bundle.display().to_string(),
            "sdk_ready": sdk_ready,
            "platforms": platforms,
            "ready_sim": ready_sim,
            "tools": {
                "swiftc": swiftc.map(|p| p.display().to_string()),
                "clang": clang.map(|p| p.display().to_string()),
                "ninja": ninja.map(|p| p.display().to_string()),
                "xtool": xtool.map(|p| p.display().to_string()),
                "actool": actool.map(|p| p.display().to_string()),
                "pkgtools": pkgtools.map(|p| p.display().to_string()),
                "rcodesign": rcodesign.map(|p| p.display().to_string()),
                "open_apple_macros_server": macros_server.map(|p| p.display().to_string()),
                "swb_build_service": swb_service.map(|p| p.display().to_string()),
            }
        })
    }

    /// Un-gated native Windows `x86sim dev ...` dispatch: runs `status`, `project`, `convert`,
    /// and `tools` natively in-process (zero WSL latency), and delegates simulator-coupled actions
    /// cleanly via `SimBackend`.
    pub fn run_windows_dev(args: &[String]) -> Result<i32> {
        let sub = args.first().map(String::as_str).unwrap_or("status");
        match sub {
            "-h" | "--help" | "help" => {
                println!("Usage: x86sim dev <status|project|convert|tools|build|run|test|ship|ship-mac> [ARGS]");
                println!();
                println!("Native Windows subcommands (zero WSL):");
                println!("  status [--json]           Inspect Windows Swift/LLVM/xtool/SDK/win-tools readiness");
                println!("  project <DIR>             Detect Apple project kind, bundle ID, and built .app");
                println!("  convert <App.xcodeproj>   Convert Xcode project to xtool package natively");
                println!("  tools                     List native Windows dev tool shims");
                println!();
                println!("Simulator-coupled subcommands (build/run/test/device/ship/ship-mac) route via SimBackend.");
                Ok(0)
            }
            "status" => {
                let st = windows_dev_status();
                if args.iter().any(|a| a == "--json") {
                    println!("{}", serde_json::to_string_pretty(&st)?);
                } else {
                    println!("darwinkit dev status (Windows native {})", std::env::consts::ARCH);
                    println!("  SDK bundle : {} (ready={})", st["sdk_bundle"].as_str().unwrap_or(""), st["sdk_ready"]);
                    println!("  ready_sim  : {}", st["ready_sim"]);
                    if let Some(tools) = st["tools"].as_object() {
                        for (k, v) in tools {
                            println!("  {k:<24}: {}", v.as_str().unwrap_or("missing"));
                        }
                    }
                }
                Ok(0)
            }
            "project" => {
                let dir = args.get(1).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
                let p = project(&dir)?;
                println!("{}", serde_json::to_string_pretty(&p)?);
                Ok(0)
            }
            "convert" => Ok(super::convert::cli(&args[1..])),
            "tools" => {
                for t in super::tools::TOOLS {
                    println!("{}", t.name);
                }
                Ok(0)
            }
            _ => {
                #[cfg(windows)]
                {
                    let mut fwd = Vec::with_capacity(args.len() + 1);
                    fwd.push("dev".to_string());
                    fwd.extend(args.iter().cloned());
                    crate::sim_backend::dispatch_guest_x86sim(&fwd)
                }
                #[cfg(not(windows))]
                {
                    anyhow::bail!("unsupported dev subcommand '{sub}'")
                }
            }
        }
    }

    /// Translates Windows `ocr` / `snapshot --ocr` arguments for `SimBackend` execution.
    pub fn build_windows_ocr_args(args: &[String]) -> Vec<String> {
        let mut fwd = Vec::with_capacity(args.len() + 2);
        if args.first().map(String::as_str) == Some("snapshot") {
            fwd.extend(args.iter().map(|a| crate::sim_backend::win_to_guest_path(a)));
            if !fwd.iter().any(|a| a == "--ocr") {
                fwd.push("--ocr".to_string());
            }
        } else {
            fwd.push("snapshot".to_string());
            fwd.push("--ocr".to_string());
            fwd.extend(args.iter().map(|a| crate::sim_backend::win_to_guest_path(a)));
        }
        fwd
    }

    /// Un-gated Windows `x86sim ocr ...` dispatch routing through `SimBackend` with transparent
    /// Windows->guest path normalization.
    pub fn run_windows_ocr(args: &[String]) -> Result<i32> {
        if args.iter().any(|a| matches!(a.as_str(), "-h" | "--help" | "help")) {
            println!("Usage: x86sim ocr [DEVICE] [SNAPSHOT_ARGS...]");
            println!("Captures and runs OCR over the simulator screen via SimBackend (`snapshot --ocr`).");
            return Ok(0);
        }
        #[cfg(windows)]
        {
            let fwd = build_windows_ocr_args(args);
            crate::sim_backend::dispatch_guest_x86sim(&fwd)
        }
        #[cfg(not(windows))]
        {
            let _ = build_windows_ocr_args(args);
            Ok(0)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn windows_dev_status_and_ocr_args_work_without_wsl() {
            let st = windows_dev_status();
            assert_eq!(st["platform"], "windows");
            assert!(st["tools"].is_object());

            let ocr_args = build_windows_ocr_args(&[
                "--phone".into(),
                "dev1".into(),
                r"--out=D:\dk\ocr.json".into(),
            ]);
            assert_eq!(
                ocr_args,
                vec!["snapshot", "--ocr", "--phone", "dev1", "--out=/mnt/d/dk/ocr.json"]
            );
        }
    }
}
