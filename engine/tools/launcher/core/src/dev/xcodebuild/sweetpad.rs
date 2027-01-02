//! Swift Build through sweetpad's Linux CLI: its environment, the build settings the command line adds, the ndjson
//! build stream (Xcode's lines held back for the log, diagnostics kept), the retries the stand-in makes, `settings
//! show`, `scheme list`.
#[cfg(unix)]
use super::args::Args;
#[cfg(unix)]
use super::{die, helpers, py_json, say, Ctx};
#[cfg(not(unix))]
use super::{die, py_json, say, Ctx};
#[cfg(unix)]
use anyhow::Context;
use anyhow::Result;
use indexmap::IndexMap;
use regex_lite::Regex;
use serde_json::{json, Value as J};
use std::collections::HashSet;
#[cfg(unix)]
use std::io::Read;
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::{Child, Command, ExitStatus, Stdio};
#[cfg(unix)]
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
#[cfg(unix)]
use std::sync::{LazyLock, Mutex};
#[cfg(unix)]
use std::time::{Duration, Instant};

/// The Darwin SDK bundle: $SWEETPAD_DARWIN_SDK / $DARWIN_SDK_BUNDLE, else SwiftPM's (x86sim dev setup sdk)
pub fn sdk_bundle() -> Result<PathBuf> {
    if let Some(b) = ["SWEETPAD_DARWIN_SDK", "DARWIN_SDK_BUNDLE"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty())) {
        return Ok(b.into());
    }
    let b = crate::dev::sdk_bundle();
    if b.is_dir() {
        return Ok(b);
    }
    die("no Darwin SDK bundle (x86sim dev setup sdk registers it in SwiftPM's swift-sdks)", 65)
}

#[cfg(unix)]
pub fn sweetpad() -> Result<PathBuf> {
    match crate::dev::setup::swiftbuild::sweetpad().or_else(|| crate::dev::which("sweetpad")) {
        Some(p) => Ok(p),
        None => die("Swift Build is not installed: x86sim dev setup swiftbuild (or XCODEBUILD_ENGINE=xcbuild)", 65),
    }
}

/// sweetpad's environment: the SDK bundle, non-interactive, the stand-in's ld and the CocoaPods shims first on PATH,
/// TMPDIR off /tmp
#[cfg(unix)]
pub fn build_env() -> Result<Vec<(String, String)>> {
    let b = sdk_bundle()?.display().to_string();
    let mut env = vec![("SWEETPAD_DARWIN_SDK".to_string(), b.clone()), ("DARWIN_SDK_BUNDLE".into(), b), ("SWEETPAD_NONINTERACTIVE".into(), "1".into())];
    // ld (clang links that name no linker: Darwin ones to ld64.lld), then what Podfile scripts ask of a Mac
    let extra = [helpers::ld_dir()?, helpers::cocoapods_shims()?];
    let path = std::env::var("PATH").unwrap_or_default();
    let rest = std::env::split_paths(&path).filter(|p| !p.as_os_str().is_empty() && !extra.contains(p));
    env.push(("PATH".into(), std::env::join_paths(extra.iter().cloned().chain(rest))?.to_string_lossy().into_owned()));
    if std::env::var("TMPDIR").map_or(true, |t| t.is_empty()) {
        // Swift Build stages files in TMPDIR; /tmp is often RAM
        let t = crate::dev::xdg("XDG_CACHE_HOME", ".cache").join("omarchy-apple-dev/tmp");
        std::fs::create_dir_all(&t)?;
        env.push(("TMPDIR".into(), t.display().to_string()));
    }
    Ok(env)
}

#[cfg(unix)]
pub fn tmpdir(env: &[(String, String)]) -> PathBuf {
    env.iter().find(|(k, _)| k == "TMPDIR").map(|(_, v)| v.into()).or_else(|| std::env::var_os("TMPDIR").map(PathBuf::from)).unwrap_or_else(|| "/tmp".into())
}

#[cfg(unix)]
const SANITIZERS: [(&str, &str, &str, &str); 3] = [
    ("-enableAddressSanitizer", "ENABLE_ADDRESS_SANITIZER", "asan", "AddressSanitizer"),
    ("-enableThreadSanitizer", "ENABLE_THREAD_SANITIZER", "tsan", "ThreadSanitizer"),
    ("-enableUndefinedBehaviorSanitizer", "ENABLE_UNDEFINED_BEHAVIOR_SANITIZER", "ubsan", "UndefinedBehaviorSanitizer"),
];

/// A clang for Swift Build's sanitizer builds: the toolchain's, with a resource directory that also has the Darwin
/// SDK's clang runtimes (Swift Build looks for a sanitizer's library next to the clang it runs, which on Linux has
/// none). (clang, the runtimes' dir)
#[cfg(unix)]
fn sanitizer_clang() -> Result<Option<(PathBuf, PathBuf)>> {
    let real = Some(PathBuf::from("/usr/lib/swift/usr/bin/clang")).filter(|p| p.is_file()).or_else(|| crate::dev::which("clang"));
    let darwin = sdk_bundle()?.join("Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/clang/lib/darwin");
    let Some(real) = real.filter(|_| darwin.is_dir()) else { return Ok(None) };
    let out = |a: &str| Command::new(&real).arg(a).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let res = PathBuf::from(out("-print-resource-dir"));
    static VER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"clang version (\d+(?:\.\d+)*)").unwrap());
    let ver = VER.captures(&out("--version")).map(|m| m[1].to_string());
    let root = crate::dev::data_dir("swiftbuild/sanitizer-clang");
    let resname = res.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let rd = root.join("usr/lib/clang").join(&resname);
    std::fs::create_dir_all(rd.join("lib"))?;
    std::fs::create_dir_all(root.join("usr/bin"))?;
    let link = |src: &Path, dst: &Path| {
        if dst.symlink_metadata().is_err() {
            let _ = std::os::unix::fs::symlink(src, dst);
        }
    };
    // the toolchain's own (headers, Linux runtimes) and the SDK's Darwin runtimes
    for e in std::fs::read_dir(&res).into_iter().flatten().flatten().filter(|e| e.file_name() != "lib") {
        link(&e.path(), &rd.join(e.file_name()));
    }
    for e in std::fs::read_dir(res.join("lib")).into_iter().flatten().flatten() {
        link(&e.path(), &rd.join("lib").join(e.file_name()));
    }
    link(&darwin, &rd.join("lib/darwin"));
    if let Some(v) = ver.filter(|v| *v != resname) {
        link(Path::new(&resname), &root.join("usr/lib/clang").join(v)); // (its full version)
    }
    use std::os::unix::fs::PermissionsExt;
    for t in ["clang", "clang++"] {
        let w = root.join("usr/bin").join(t);
        std::fs::write(&w, format!("#!/bin/sh\nexec \"{}\" -resource-dir \"{}\" \"$@\"\n", real.with_file_name(t).display(), rd.display()))?;
        std::fs::set_permissions(&w, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(Some((root.join("usr/bin/clang"), rd.join("lib/darwin"))))
}

/// Xcode's sanitizer options as build settings. UndefinedBehaviorSanitizer runs as on a Mac (its runtime from the
/// Darwin SDK, linked and copied into the products); Address- and ThreadSanitizer start but their shadow memory does
/// not map under x86Sim's translator yet: refused here
#[cfg(unix)]
fn sanitizer_settings(a: &Args, out: &[String]) -> Result<Vec<String>> {
    let mut on: Vec<&(&str, &str, &str, &str)> = SANITIZERS.iter().filter(|s| a.opt(s.0).is_some_and(|v| v.to_uppercase() == "YES")).collect();
    for s in &SANITIZERS {
        if out.iter().any(|x| *x == format!("{}=YES", s.1)) && !on.contains(&s) {
            on.push(s);
        }
    }
    if on.is_empty() {
        return Ok(vec![]);
    }
    let bad: Vec<&str> = on.iter().filter(|s| s.2 != "ubsan").map(|s| s.3).collect();
    if !bad.is_empty() {
        return die(&format!("{}: its runtime starts but its shadow memory does not map under x86Sim's translator yet (-enableUndefinedBehaviorSanitizer YES works)", bad.join(" and ")), 65);
    }
    let Some((cc, darwin)) = sanitizer_clang()? else {
        return die("UndefinedBehaviorSanitizer needs the Darwin SDK's clang runtimes (lib/darwin in its toolchain): x86sim dev setup sdk --xip Xcode.xip", 65);
    };
    let rt = match a.sdk() {
        "appletvsimulator" => "tvossim",
        "watchsimulator" => "watchossim",
        "xrsimulator" => "xrossim",
        _ => "iossim",
    };
    Ok(vec![
        "ENABLE_UNDEFINED_BEHAVIOR_SANITIZER=YES".into(),
        format!("CC={}", cc.display()),
        format!("OTHER_LDFLAGS=$(inherited) -Wl,{}", darwin.join(format!("libclang_rt.ubsan_{rt}_dynamic.dylib")).display()),
    ])
}

/// The build settings and options the command line gives Swift Build
#[cfg(unix)]
pub fn passthrough(x: &Ctx) -> Result<Vec<String>> {
    let a = &x.a;
    let mut out = a.settings.clone();
    let key = |s: &str| s.split('=').next().unwrap_or("").split('[').next().unwrap_or("").to_string();
    // code coverage, as Xcode builds for it: instrumented Swift / C code
    if x.coverage_on() && !out.iter().any(|s| s.starts_with("CLANG_COVERAGE_MAPPING=")) {
        out.push("CLANG_COVERAGE_MAPPING=YES".into());
    }
    let san = sanitizer_settings(a, &out)?;
    out.extend(san);
    // x86Sim phones are arm64: a generic simulator build would also make an x86_64 slice nobody runs
    if a.sdk().ends_with("simulator") && !out.iter().any(|s| s.starts_with("ARCHS=") || s.starts_with("ARCHS[")) {
        out.push("ARCHS=arm64".into());
    }
    // Pass our actool@lines wrapper explicitly so Swift Build invokes the patched actool over SweetPad's cache (#55).
    if !out.iter().any(|s| key(s) == "ACTOOL") {
        if let Some(w) = helpers::actool_wrapper_path() {
            out.push(format!("ACTOOL={}", w.display()));
        }
    }
    // SwiftUI, AppIntents (#58), TipKit (#62), and SwiftData (#46) macros from the SDK bundle's OpenAppleMacrosServer,
    // ahead of sweetpad's: the first plugin named wins
    let oam = sdk_bundle()?.join("OpenAppleMacrosServer");
    if crate::dev::xcrun::command_v(&oam.to_string_lossy()).is_some() && !out.iter().any(|s| s.starts_with("OTHER_SWIFT_FLAGS=")) {
        out.push(format!(
            "OTHER_SWIFT_FLAGS=-load-plugin-executable {}#SwiftUIMacros,AppIntentsMacros,TipKitMacros,SwiftDataMacros $(inherited)",
            oam.display()
        ));
    }
    // E14: Live hot-reload (-enable-implicit-dynamic / -enable-private-imports), merged cleanly
    // with any existing OTHER_SWIFT_FLAGS without coupling to ENABLE_XOJIT_PREVIEWS.
    super::hotreload::inject_passthrough_settings(&mut out, super::hotreload::is_enabled(a));
    // Xcode's previews engine (XOJIT): a Debug app's code in <Name>.debug.dylib loaded by a stub executable, as Xcode
    // 27 builds it (sweetpad asks for the older dynamic-replacement previews); off for optimized builds and archives.
    // ld64.lld cannot yet link .debug.dylib alias symbols (kind 3) in app extensions, so disable debug dylibs when the
    // project contains an app-extension target unless the caller explicitly asked for previews/debug dylibs.
    if !out.iter().any(|s| matches!(key(s).as_str(), "ENABLE_PREVIEWS" | "ENABLE_XOJIT_PREVIEWS" | "ENABLE_DEBUG_DYLIB")) {
        let has_appex = a.project_files().iter().any(|f| std::fs::read_to_string(f).is_ok_and(|s| s.contains("com.apple.product-type.app-extension")));
        if has_appex {
            out.extend(["ENABLE_DEBUG_DYLIB=NO".into(), "ENABLE_XOJIT_PREVIEWS=NO".into(), "ENABLE_PREVIEWS=NO".into()]);
        } else {
            out.extend(["ENABLE_XOJIT_PREVIEWS=YES".into(), "ENABLE_PREVIEWS=NO".into()]);
        }
    }
    match (a.opt("-xcconfig"), std::env::var("XCODE_XCCONFIG_FILE").ok().filter(|v| !v.is_empty())) {
        (Some(c), _) => out.extend(["-xcconfig".into(), c.into()]),
        // (as xcodebuild reads it: Carthage users set it)
        (None, Some(c)) => out.extend(["-xcconfig".into(), c]),
        _ => {}
    }
    if let Some(d) = a.opt("-derivedDataPath") {
        out.extend(["-derivedDataPath".into(), d.into()]);
    }
    if let (Some(p), true) = (a.opt("-testPlan"), a.has_action(&["test", "build-for-testing"])) {
        // Swift Build writes that plan's .xctestrun (not the scheme's default plan's)
        out.extend(["-testPlan".into(), p.into()]);
    }
    Ok(out)
}

/// One sweetpad build's results
#[derive(Default)]
pub struct Run {
    pub ok: bool,
    pub data: J,
    pub diags: String,
}

/// Default idle-output timeout for `sweetpad` builds (`X86SIM_XCODEBUILD_IDLE_TIMEOUT_SECS`, `0` disables).
#[cfg(unix)]
const DEFAULT_SWEETPAD_IDLE_TIMEOUT_SECS: u64 = 1200;

/// Grace period to finish draining buffered pipe bytes after the direct child has exited when a
/// descendant process (e.g. `SWBBuildService` / macro server) still holds the write end open.
#[cfg(unix)]
pub(crate) const ORPHAN_PIPE_EOF_GRACE: Duration = Duration::from_millis(250);

#[cfg(unix)]
fn parse_idle_timeout_secs(raw: Option<&str>) -> Option<Duration> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Some(Duration::from_secs(DEFAULT_SWEETPAD_IDLE_TIMEOUT_SECS)),
        Some(v) => match v.parse::<u64>() {
            Ok(0) => None,
            Ok(secs) => Some(Duration::from_secs(secs)),
            Err(_) => Some(Duration::from_secs(DEFAULT_SWEETPAD_IDLE_TIMEOUT_SECS)),
        },
    }
}

#[cfg(unix)]
pub(super) fn sweetpad_idle_timeout() -> Option<Duration> {
    parse_idle_timeout_secs(std::env::var("X86SIM_XCODEBUILD_IDLE_TIMEOUT_SECS").ok().as_deref())
}

#[cfg(unix)]
fn format_idle_limit(limit: Duration) -> String {
    if limit >= Duration::from_secs(1) {
        format!("{}s", limit.as_secs())
    } else {
        format!("{}ms", limit.as_millis())
    }
}

#[cfg(unix)]
fn poll_timeout_ms(d: Duration, cap: libc::c_int) -> libc::c_int {
    if d.is_zero() {
        0
    } else {
        d.as_millis().clamp(1, cap as u128) as libc::c_int
    }
}

#[cfg(unix)]
struct SignalGenTracker {
    caught: AtomicI32,
    gen: AtomicU64,
}

#[cfg(unix)]
impl SignalGenTracker {
    const fn new() -> Self {
        Self { caught: AtomicI32::new(0), gen: AtomicU64::new(0) }
    }

    fn record(&self, sig: libc::c_int) {
        self.caught.store(sig, Ordering::Relaxed);
        self.gen.fetch_add(1, Ordering::Release);
    }

    fn generation(&self) -> u64 {
        self.gen.load(Ordering::Acquire)
    }

    fn caught_since(&self, start_gen: u64) -> Option<libc::c_int> {
        if self.gen.load(Ordering::Acquire) != start_gen {
            Some(self.caught.load(Ordering::Relaxed))
        } else {
            None
        }
    }
}

#[cfg(unix)]
static TERM_SIGNALS: SignalGenTracker = SignalGenTracker::new();

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SignalInterrupt(pub libc::c_int);

#[cfg(unix)]
impl std::fmt::Display for SignalInterrupt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "interrupted by signal {}", self.0)
    }
}

#[cfg(unix)]
impl std::error::Error for SignalInterrupt {}

#[cfg(unix)]
pub(crate) fn signal_interrupt(err: &anyhow::Error) -> Option<libc::c_int> {
    err.downcast_ref::<SignalInterrupt>().map(|s| s.0)
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct WallTimeoutError;

#[cfg(unix)]
impl std::fmt::Display for WallTimeoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("command timed out")
    }
}

#[cfg(unix)]
impl std::error::Error for WallTimeoutError {}

#[cfg(unix)]
struct SignalState {
    depth: usize,
    old_int: Option<libc::sigaction>,
    old_term: Option<libc::sigaction>,
}

#[cfg(unix)]
static SIGNAL_LOCK: Mutex<SignalState> = Mutex::new(SignalState {
    depth: 0,
    old_int: None,
    old_term: None,
});

#[cfg(unix)]
extern "C" fn on_term_signal(sig: libc::c_int) {
    TERM_SIGNALS.record(sig);
}

/// Ref-counted RAII guard that catches `SIGINT`/`SIGTERM` (without `SA_RESTART`) while an isolated
/// CLI child process group (`process_group(0)`) runs, so Ctrl-C or external cancellation wakes `poll()`,
/// terminates `-pgid`, and lets RAII guards (such as `PbxprojPkgDepGuard`) restore files cleanly.
/// Never installed when `crate::cancel::current().is_some()` (so `x86sim mcp` worker threads never
/// hijack the server process's `SIG_DFL` shutdown signals), and only overrides signals currently at
/// `SIG_DFL` so host server handlers (`x86sim serve`) or intentionally ignored (`SIG_IGN`) signals are
/// never hijacked. Uses a monotonic signal generation counter so overlapping guards never inherit a
/// stale signal, and restores `SIG_DFL` before checking in `finish()` to eliminate drop-window loss.
#[cfg(unix)]
struct SignalGuard {
    start_gen: u64,
    finished: bool,
}

#[cfg(unix)]
impl SignalGuard {
    fn install() -> Self {
        let mut guard = SIGNAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let st = &mut *guard;
        // Capture generation BEFORE installing `on_term_signal` so any signal arriving immediately after
        // `sigaction` cannot be missed (darwinkit#113).
        let start_gen = TERM_SIGNALS.generation();
        if st.depth == 0 {
            unsafe {
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = on_term_signal as *const () as libc::sighandler_t;
                libc::sigemptyset(&mut sa.sa_mask);
                sa.sa_flags = 0;
                for (sig, slot) in [(libc::SIGINT, &mut st.old_int), (libc::SIGTERM, &mut st.old_term)] {
                    let mut cur: libc::sigaction = std::mem::zeroed();
                    if libc::sigaction(sig, std::ptr::null(), &mut cur) == 0 && cur.sa_sigaction == libc::SIG_DFL {
                        let mut prev: libc::sigaction = std::mem::zeroed();
                        if libc::sigaction(sig, &sa, &mut prev) == 0 {
                            *slot = Some(prev);
                        }
                    }
                }
            }
        }
        st.depth += 1;
        Self { start_gen, finished: false }
    }

    fn caught(&self) -> Option<libc::c_int> {
        TERM_SIGNALS.caught_since(self.start_gen)
    }

    fn restore_locked(st: &mut SignalState) {
        st.depth = st.depth.saturating_sub(1);
        if st.depth == 0 {
            unsafe {
                if let Some(prev) = st.old_int.take() {
                    libc::sigaction(libc::SIGINT, &prev, std::ptr::null_mut());
                }
                if let Some(prev) = st.old_term.take() {
                    libc::sigaction(libc::SIGTERM, &prev, std::ptr::null_mut());
                }
            }
        }
    }

    /// Restores previous signal dispositions when this is the last active guard, then checks whether
    /// a signal was caught before `SIG_DFL` was restored (eliminating drop-window signal loss).
    fn finish(mut self) -> Option<libc::c_int> {
        self.finished = true;
        let mut st = SIGNAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        Self::restore_locked(&mut st);
        self.caught()
    }
}

#[cfg(unix)]
impl Drop for SignalGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        let mut st = SIGNAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        Self::restore_locked(&mut st);
    }
}

#[cfg(unix)]
fn set_fd_nonblocking(fd: libc::c_int) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Best-effort Linux `/proc` summary of processes belonging to `pgid` or rooted at `root_pid`,
/// captured immediately before the idle watchdog terminates a wedged build.
#[cfg(unix)]
fn describe_process_tree(pgid: Option<libc::pid_t>, root_pid: u32) -> String {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return String::new();
    };
    let root = root_pid as i32;
    let mut matched: Vec<(i32, String)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        let stat_path = entry.path().join("stat");
        let Ok(stat) = std::fs::read_to_string(&stat_path) else {
            continue;
        };
        let (Some(lp), Some(rp)) = (stat.find('('), stat.rfind(')')) else {
            continue;
        };
        if rp <= lp {
            continue;
        }
        let comm = &stat[lp + 1..rp];
        let mut fields = stat[rp + 1..].split_whitespace();
        let Some(state) = fields.next() else { continue };
        let Some(ppid) = fields.next().and_then(|s| s.parse::<i32>().ok()) else { continue };
        let Some(pgrp) = fields.next().and_then(|s| s.parse::<i32>().ok()) else { continue };
        if pid == root || ppid == root || pgid.is_some_and(|pg| pg > 1 && pgrp == pg) {
            let wchan = std::fs::read_to_string(entry.path().join("wchan"))
                .ok()
                .map(|w| w.trim().to_string())
                .filter(|w| !w.is_empty() && w != "0")
                .unwrap_or_else(|| "-".into());
            matched.push((pid, format!("{comm}(pid={pid},state={state},wchan={wchan})")));
        }
    }
    matched.sort_by_key(|(pid, _)| *pid);
    const MAX_SHOWN: usize = 12;
    let total = matched.len();
    let mut parts: Vec<String> = matched.into_iter().take(MAX_SHOWN).map(|(_, s)| s).collect();
    if total > MAX_SHOWN {
        parts.push(format!("+{} more", total - MAX_SHOWN));
    }
    parts.join(", ")
}

/// Terminates an unreaped `child` (and its isolated process group `pgid`, if any) with `SIGTERM` -> 2s -> `SIGKILL`.
/// Callers must only invoke this while `child` has not yet been reaped so PID/PGID reuse cannot occur.
#[cfg(unix)]
pub(crate) fn terminate_stalled_child(child: &mut Child, pgid: Option<libc::pid_t>) {
    let safe_pg = pgid.filter(|&pg| pg > 1);
    let pid = child.id() as libc::pid_t;
    // Signal `-pg` and `pid` BEFORE `try_wait()` so an unreaped zombie leader still reserves its PID/PGID.
    unsafe {
        if let Some(pg) = safe_pg {
            libc::kill(-pg, libc::SIGTERM);
        }
        if pid > 1 {
            libc::kill(pid, libc::SIGTERM);
        }
    }
    let mut reaped = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if !reaped {
            if let Ok(Some(_)) = child.try_wait() {
                reaped = true;
            }
        }
        let group_alive = safe_pg.is_some_and(|pg| unsafe { libc::kill(-pg, 0) == 0 });
        if reaped && !group_alive {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    unsafe {
        if let Some(pg) = safe_pg {
            libc::kill(-pg, libc::SIGKILL);
        }
    }
    if !reaped {
        let _ = child.kill();
        let _ = child.wait();
    }
    if let Some(pg) = safe_pg {
        // Wait briefly for killed grandchildren in `-pg` to be reaped by init/subreaper.
        let settle = Instant::now() + Duration::from_secs(1);
        while Instant::now() < settle && unsafe { libc::kill(-pg, 0) == 0 } {
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

#[cfg(unix)]
const MAX_CAPTURED_STDERR_BYTES: usize = 2 * 1024 * 1024;

#[cfg(unix)]
fn append_bounded_tail(dst: &mut Vec<u8>, chunk: &[u8], max_bytes: usize) {
    if max_bytes == 0 {
        return;
    }
    if chunk.len() >= max_bytes {
        dst.clear();
        dst.extend_from_slice(&chunk[chunk.len() - max_bytes..]);
        return;
    }
    let total = dst.len().saturating_add(chunk.len());
    if total > max_bytes {
        dst.drain(..total - max_bytes);
    }
    dst.extend_from_slice(chunk);
}

/// Drains `\n`-delimited lines (retaining the trailing `\n` when present, matching `BufRead::read_until`)
/// from a child process's pipe without blocking indefinitely if:
/// 1. A detached descendant keeps the pipe write-end open after `child` exits (escapes cleanly after
///    `orphan_eof_grace` of quiet without killing resident daemons), or
/// 2. `child` remains alive while producing zero output for `idle_timeout` — including if `child`
///    closes stdout/stderr early and hangs during teardown (logs `/proc` state, terminates the stalled
///    process group, and returns a diagnostic error), or
/// 3. `SIGINT`/`SIGTERM` (outside MCP worker threads) or MCP cancellation (`crate::cancel::requested()`)
///    arrives while waiting.
#[cfg(unix)]
pub(crate) fn drain_child_lines<R, F>(
    child: &mut Child,
    pipe: R,
    pgid: Option<libc::pid_t>,
    idle_timeout: Option<Duration>,
    orphan_eof_grace: Duration,
    on_line: F,
) -> Result<ExitStatus>
where
    R: Read + AsRawFd,
    F: FnMut(&[u8]) -> Result<()>,
{
    drain_child_io::<R, std::io::PipeReader, F>(child, pipe, None, pgid, idle_timeout, None, orphan_eof_grace, on_line)
}

/// Like [`drain_child_lines`], with an optional overall wall-clock deadline (`wall_timeout`, returning
/// [`WallTimeoutError`] after terminating the stalled process group).
#[cfg(unix)]
pub(crate) fn drain_child_lines_bounded<R, F>(
    child: &mut Child,
    pipe: R,
    pgid: Option<libc::pid_t>,
    idle_timeout: Option<Duration>,
    wall_timeout: Option<Duration>,
    orphan_eof_grace: Duration,
    on_line: F,
) -> Result<ExitStatus>
where
    R: Read + AsRawFd,
    F: FnMut(&[u8]) -> Result<()>,
{
    drain_child_io::<R, std::io::PipeReader, F>(child, pipe, None, pgid, idle_timeout, wall_timeout, orphan_eof_grace, on_line)
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn drain_child_io<R, E, F>(
    child: &mut Child,
    mut pipe: R,
    mut stderr_pipe: Option<(E, &mut Vec<u8>, usize)>,
    pgid: Option<libc::pid_t>,
    idle_timeout: Option<Duration>,
    wall_timeout: Option<Duration>,
    orphan_eof_grace: Duration,
    mut on_line: F,
) -> Result<ExitStatus>
where
    R: Read + AsRawFd,
    E: Read + AsRawFd,
    F: FnMut(&[u8]) -> Result<()>,
{
    // Never install process-wide SIGINT/SIGTERM handlers inside MCP worker threads (`cancel::current().is_some()`),
    // because `x86sim mcp` leaves SIGINT/SIGTERM at SIG_DFL and must exit cleanly when signalled.
    let mut sig_guard = (pgid.is_some() && crate::cancel::current().is_none()).then(SignalGuard::install);
    let fd = pipe.as_raw_fd();
    set_fd_nonblocking(fd)?;
    let err_fd = if let Some((ref ep, _, _)) = stderr_pipe {
        let efd = ep.as_raw_fd();
        set_fd_nonblocking(efd)?;
        Some(efd)
    } else {
        None
    };

    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let mut tmp = [0u8; 8192];
    let started = Instant::now();
    let mut last_activity = Instant::now();
    let mut exited: Option<(ExitStatus, Instant)> = None;
    let mut stdout_eof = false;
    let mut stderr_eof = err_fd.is_none();
    let max_post_exit_grace = orphan_eof_grace.saturating_mul(8);

    // Bounded to 32 chunks (256 KiB) per call so a chatty orphan descendant cannot starve
    // `child.try_wait()`, signal/cancel checks, or `max_post_exit_grace`.
    let drain_stdout = |pipe: &mut R, buf: &mut Vec<u8>, tmp: &mut [u8], last_activity: &mut Instant, on_line: &mut F| -> Result<bool> {
        for _ in 0..32 {
            match pipe.read(tmp) {
                Ok(0) => return Ok(true),
                Ok(n) => {
                    *last_activity = Instant::now();
                    buf.extend_from_slice(&tmp[..n]);
                    let mut start = 0usize;
                    while let Some(rel) = memchr::memchr(b'\n', &buf[start..]) {
                        let end = start + rel + 1;
                        on_line(&buf[start..end])?;
                        start = end;
                    }
                    if start > 0 {
                        buf.drain(..start);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(false),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(false)
    };

    let drain_stderr = |stderr_pipe: &mut Option<(E, &mut Vec<u8>, usize)>, tmp: &mut [u8], last_activity: &mut Instant| -> Result<bool> {
        let Some((ep, err_buf, max_bytes)) = stderr_pipe.as_mut() else {
            return Ok(true);
        };
        for _ in 0..32 {
            match ep.read(tmp) {
                Ok(0) => return Ok(true),
                Ok(n) => {
                    *last_activity = Instant::now();
                    append_bounded_tail(err_buf, &tmp[..n], *max_bytes);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(false),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(false)
    };

    let check_abort = |child: &mut Child, already_exited: bool, sig_guard: &Option<SignalGuard>| -> Result<()> {
        if let Some(sig) = sig_guard.as_ref().and_then(SignalGuard::caught) {
            // If `child` was already reaped during post-exit orphan grace, do not signal its freed PID/PGID.
            if !already_exited {
                terminate_stalled_child(child, pgid);
            }
            return Err(SignalInterrupt(sig).into());
        }
        if crate::cancel::requested() {
            if !already_exited {
                terminate_stalled_child(child, pgid);
            }
            anyhow::bail!("cancelled");
        }
        Ok(())
    };

    let finish_ok = |st: ExitStatus, sig_guard: &mut Option<SignalGuard>| -> Result<ExitStatus> {
        if let Some(sig) = sig_guard.take().and_then(SignalGuard::finish) {
            return Err(SignalInterrupt(sig).into());
        }
        Ok(st)
    };

    loop {
        check_abort(child, exited.is_some(), &sig_guard)?;

        if exited.is_none() {
            if let Some(wlimit) = wall_timeout {
                if started.elapsed() >= wlimit {
                    if let Some(st) = child.try_wait()? {
                        exited = Some((st, Instant::now()));
                        continue;
                    }
                    terminate_stalled_child(child, pgid);
                    return Err(WallTimeoutError.into());
                }
            }
        }

        let mut timeout_ms: libc::c_int = if let Some((_, exited_at)) = exited {
            let rem_quiet = orphan_eof_grace.saturating_sub(last_activity.elapsed());
            let rem_exit = orphan_eof_grace.saturating_sub(exited_at.elapsed());
            let rem_cap = max_post_exit_grace.saturating_sub(exited_at.elapsed());
            poll_timeout_ms(rem_quiet.max(rem_exit).min(rem_cap), 50)
        } else if let Some(limit) = idle_timeout {
            poll_timeout_ms(limit.saturating_sub(last_activity.elapsed()), 100)
        } else {
            100
        };
        if exited.is_none() {
            if let Some(wlimit) = wall_timeout {
                timeout_ms = timeout_ms.min(poll_timeout_ms(wlimit.saturating_sub(started.elapsed()), 100));
            }
        }

        let mut pfds = [
            libc::pollfd { fd: -1, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: -1, events: libc::POLLIN, revents: 0 },
        ];
        let mut nfds: libc::nfds_t = 0;
        let mut out_idx: Option<usize> = None;
        let mut err_idx: Option<usize> = None;
        if !stdout_eof {
            out_idx = Some(nfds as usize);
            pfds[nfds as usize].fd = fd;
            nfds += 1;
        }
        if !stderr_eof {
            if let Some(efd) = err_fd {
                err_idx = Some(nfds as usize);
                pfds[nfds as usize].fd = efd;
                nfds += 1;
            }
        }

        if nfds > 0 {
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, timeout_ms) };
            if rc < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                if exited.is_none() {
                    terminate_stalled_child(child, pgid);
                }
                return Err(e.into());
            }
            if rc > 0 {
                if let Some(i) = out_idx {
                    if pfds[i].revents != 0 {
                        let eof = match drain_stdout(&mut pipe, &mut buf, &mut tmp, &mut last_activity, &mut on_line) {
                            Ok(eof) => eof,
                            Err(e) => {
                                if exited.is_none() {
                                    terminate_stalled_child(child, pgid);
                                }
                                return Err(e);
                            }
                        };
                        if eof {
                            stdout_eof = true;
                            if !buf.is_empty() {
                                let res = on_line(&buf);
                                buf.clear();
                                if let Err(e) = res {
                                    if exited.is_none() {
                                        terminate_stalled_child(child, pgid);
                                    }
                                    return Err(e);
                                }
                            }
                        }
                    }
                }
                if let Some(i) = err_idx {
                    if pfds[i].revents != 0 {
                        match drain_stderr(&mut stderr_pipe, &mut tmp, &mut last_activity) {
                            Ok(true) => stderr_eof = true,
                            Ok(false) => {}
                            Err(e) => {
                                if exited.is_none() {
                                    terminate_stalled_child(child, pgid);
                                }
                                return Err(e);
                            }
                        }
                    }
                }
            }
        }

        if stdout_eof && stderr_eof {
            if !buf.is_empty() {
                let res = on_line(&buf);
                buf.clear();
                if let Err(e) = res {
                    if exited.is_none() {
                        terminate_stalled_child(child, pgid);
                    }
                    return Err(e);
                }
            }
            if let Some((st, _)) = exited {
                return finish_ok(st, &mut sig_guard);
            }
            if idle_timeout.is_none() && wall_timeout.is_none() && sig_guard.is_none() && crate::cancel::current().is_none() {
                return Ok(child.wait()?);
            }
            // All pipes reached EOF before child exited (e.g. child closed stdout/stderr and stalled in
            // teardown): keep enforcing idle_timeout, wall_timeout, signals, and cancellation instead of blocking.
            loop {
                if let Some(st) = child.try_wait()? {
                    return finish_ok(st, &mut sig_guard);
                }
                check_abort(child, false, &sig_guard)?;
                if let Some(wlimit) = wall_timeout {
                    if started.elapsed() >= wlimit {
                        if let Some(st) = child.try_wait()? {
                            return finish_ok(st, &mut sig_guard);
                        }
                        terminate_stalled_child(child, pgid);
                        return Err(WallTimeoutError.into());
                    }
                }
                if let Some(limit) = idle_timeout {
                    if last_activity.elapsed() >= limit {
                        if let Some(st) = child.try_wait()? {
                            return finish_ok(st, &mut sig_guard);
                        }
                        let procs = describe_process_tree(pgid, child.id());
                        terminate_stalled_child(child, pgid);
                        let suffix = if procs.is_empty() { String::new() } else { format!("; stalled processes: {procs}") };
                        anyhow::bail!(
                            "xcodebuild/sweetpad produced no output for {} (idle watchdog; set X86SIM_XCODEBUILD_IDLE_TIMEOUT_SECS to adjust or 0 to disable){suffix}",
                            format_idle_limit(limit)
                        );
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        if exited.is_none() {
            if let Some(st) = child.try_wait()? {
                exited = Some((st, Instant::now()));
            }
        }

        if let Some((st, exited_at)) = exited {
            let quiet_done = exited_at.elapsed() >= orphan_eof_grace && last_activity.elapsed() >= orphan_eof_grace;
            let cap_done = exited_at.elapsed() >= max_post_exit_grace;
            if quiet_done || cap_done {
                if !stdout_eof {
                    let _ = drain_stdout(&mut pipe, &mut buf, &mut tmp, &mut last_activity, &mut on_line)?;
                }
                if !stderr_eof {
                    let _ = drain_stderr(&mut stderr_pipe, &mut tmp, &mut last_activity)?;
                }
                if !buf.is_empty() {
                    on_line(&buf)?;
                    buf.clear();
                }
                return finish_ok(st, &mut sig_guard);
            }
        } else if let Some(limit) = idle_timeout {
            if last_activity.elapsed() >= limit {
                if let Some(st) = child.try_wait()? {
                    exited = Some((st, Instant::now()));
                    continue;
                }
                let procs = describe_process_tree(pgid, child.id());
                terminate_stalled_child(child, pgid);
                let suffix = if procs.is_empty() {
                    String::new()
                } else {
                    format!("; stalled processes: {procs}")
                };
                anyhow::bail!(
                    "xcodebuild/sweetpad produced no output for {} (idle watchdog; set X86SIM_XCODEBUILD_IDLE_TIMEOUT_SECS to adjust or 0 to disable){suffix}",
                    format_idle_limit(limit)
                );
            }
        }
    }
}

/// Runs a `sweetpad` / `swbuild` subprocess in its own process group, polling stdout and stderr
/// concurrently on nonblocking pipes so activity on EITHER stream resets the idle watchdog, orphan
/// pipe writers escape cleanly after `ORPHAN_PIPE_EOF_GRACE`, and stderr memory stays bounded
/// without creating `/tmp` files.
#[cfg(unix)]
pub(super) fn run_with_stderr_file<F>(mut cmd: Command, idle_timeout: Option<Duration>, on_stdout_line: F) -> Result<(ExitStatus, Vec<u8>)>
where
    F: FnMut(&[u8]) -> Result<()>,
{
    use std::os::unix::process::CommandExt;

    let (r_out, w_out) = std::io::pipe()?;
    let (r_err, w_err) = std::io::pipe()?;
    let mut child = {
        cmd.stdin(Stdio::null()).stdout(w_out).stderr(w_err).process_group(0);
        let ch = cmd.spawn()?;
        // Drop `cmd` (owning both `PipeWriter`s) immediately so parent holds no write ends.
        drop(cmd);
        ch
    };
    let pgid = child.id() as libc::pid_t;
    let mut stderr = Vec::new();
    let status = drain_child_io(
        &mut child,
        r_out,
        Some((r_err, &mut stderr, MAX_CAPTURED_STDERR_BYTES)),
        Some(pgid),
        idle_timeout,
        None,
        ORPHAN_PIPE_EOF_GRACE,
        on_stdout_line,
    )?;
    Ok((status, stderr))
}

/// Runs a short-lived `sweetpad` helper command (`settings show`, `scheme list`, package template probe)
/// capturing stdout and stderr separately while retaining orphan-EOF escape, signal forwarding, and
/// idle-watchdog protection.
#[cfg(unix)]
pub(super) fn run_captured_output(cmd: Command, idle_timeout: Option<Duration>) -> Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    let mut stdout = Vec::new();
    let (status, stderr) = run_with_stderr_file(cmd, idle_timeout, |line| {
        stdout.extend_from_slice(line);
        Ok(())
    })?;
    Ok((status, stdout, stderr))
}

/// `sweetpad -o ndjson CMD`: Swift Build's lines shown as they come (or held for the log), diagnostics kept
#[cfg(unix)]
pub fn run(x: &mut Ctx, cmd: &[&str], extra: &[String], stream: bool) -> Result<Run> {
    let a = x.a.clone();
    let mut full: Vec<String> = vec!["-o".into(), "ndjson".into()];
    full.extend(cmd.iter().map(|c| c.to_string()));
    if let Some((k, p)) = a.container()? {
        full.extend([k.opt().into(), p]);
    }
    for (o, f) in [("-scheme", "--scheme"), ("-configuration", "--configuration")] {
        if let Some(v) = a.opt(o) {
            full.extend([f.into(), v.into()]);
        }
    }
    if cmd[0] != "settings" || !a.destinations.is_empty() || a.opt("-sdk").is_some() {
        full.extend(["--destination".into(), a.destination().into()]);
    }
    full.extend(["--non-interactive".into(), "--".into()]);
    full.extend(passthrough(x)?);
    full.extend(extra.iter().cloned());
    let sp = sweetpad()?;
    if a.flag("-verbose") {
        say(&format!("run: {} {}", sp.display(), full.iter().map(|f| super::args::invocation_arg(f)).collect::<Vec<_>>().join(" ")));
    }
    let mut env = build_env()?;
    // Swift Build's build events (x86sim tool swbuild-events between sweetpad and swbuild): Xcode's build log and
    // console (XCODEBUILD_SWBUILD_EVENTS: kept there, for a look)
    let keep = std::env::var("XCODEBUILD_SWBUILD_EVENTS").ok().filter(|v| !v.is_empty());
    let events = keep.clone().map(PathBuf::from).unwrap_or_else(|| tmpdir(&env).join(format!("xcodebuild-{}-swbuild-events.jsonl", std::process::id())));
    let _ = std::fs::remove_file(&events);
    let wrapper = helpers::swbuild_events()?;
    if let Some(real) = std::env::var("SWEETPAD_SWBUILD").ok().filter(|v| !v.is_empty() && Path::new(v) != wrapper) {
        env.push(("X86SIM_SWBUILD_REAL".into(), real));
    }
    env.push(("SWEETPAD_SWBUILD".into(), wrapper.display().to_string()));
    env.push(("X86SIM_SWBUILD_EVENTS".into(), events.display().to_string()));
    // Xcode 27.2 builds with continueBuildingAfterErrors off, as sweetpad does: the first failed task cancels what has
    // not started yet. Xcode's "Continue building after errors" (-IDEBuildingContinueBuildingAfterErrors=YES) turns it on
    if a.continue_after_errors() {
        env.push(("X86SIM_SWBUILD_CONTINUE_AFTER_ERRORS".into(), "1".into()));
    }
    if keep.is_none() {
        x.temp_events.push(events.clone());
    }
    let watch_sdk_missing = (a.sdk() == "iphonesimulator" || a.sdk() == "iphoneos")
        && sdk_bundle().ok().is_some_and(|b| {
            !b.join("Developer/Platforms/WatchOS.platform/Developer/SDKs").is_dir()
                && !b.join("Developer/Platforms/WatchSimulator.platform/Developer/SDKs").is_dir()
        });
    let _pbx_guard = stage_missing_package_product_dependencies(&a.project_files(), watch_sdk_missing);
    let (r, w) = std::io::pipe()?;
    // Scope the Command builder so the parent's `PipeWriter` clones are dropped immediately after spawn;
    // otherwise `r` could never reach EOF.
    let mut child = {
        use std::os::unix::process::CommandExt;
        let mut c = Command::new(&sp);
        c.args(&full).envs(env).stdin(Stdio::null()).stdout(w.try_clone()?).stderr(w).process_group(0);
        c.spawn().with_context(|| sp.display().to_string())?
    };
    let pgid = child.id() as libc::pid_t;
    x.last = super::LastBuild { started: Some(super::now()), events: Some(events), ..Default::default() };
    let (mut result, mut diags): (Option<J>, Vec<String>) = (None, vec![]);
    let mut glue = false;
    // Xcode's layout of the build description step: a blank line after "CreateBuildDescription", and the first task
    // straight after "Build description path:"
    let mut show = |x: &mut Ctx, line: &str| {
        if glue && line.is_empty() {
            glue = false;
            return;
        }
        glue = line.starts_with("Build description path: ");
        let lines: &[&str] = if line == "CreateBuildDescription" { &[line, ""] } else { &[line] };
        for l in lines {
            match &mut x.held {
                Some(h) => h.push(l.to_string()),
                None => super::out(l),
            }
        }
    };
    let quiet = a.quiet();
    let status_res = drain_child_lines(&mut child, r, Some(pgid), sweetpad_idle_timeout(), ORPHAN_PIPE_EOF_GRACE, |raw_line| {
        let raw_line = raw_line.strip_suffix(b"\n").unwrap_or(raw_line);
        let line = String::from_utf8_lossy(raw_line).into_owned();
        let Ok(ev) = serde_json::from_str::<J>(&line).map_err(|_| ()).and_then(|v| if v.is_object() { Ok(v) } else { Err(()) }) else {
            if stream {
                show(x, &line);
            }
            return Ok(());
        };
        match ev["event"].as_str().unwrap_or("") {
            "output" if stream && !quiet => {
                let t = ["line", "text", "data"].iter().find_map(|k| ev[*k].as_str().filter(|s| !s.is_empty())).unwrap_or("");
                show(x, t);
            }
            "scheme_action_output" if stream => show(x, &format!("{}: {}", ev["title"].as_str().unwrap_or("scheme action"), ev["message"].as_str().unwrap_or(""))),
            "task" if stream && !quiet => show(x, format!("{} {}", ev["kind"].as_str().unwrap_or("task"), ev["name"].as_str().unwrap_or("")).trim_end()),
            "diagnostic" => {
                let mut msg = format!("{}: {}", ev["severity"].as_str().unwrap_or("note"), ev["message"].as_str().unwrap_or(""));
                match &ev["location"] {
                    J::Object(l) if l.get("path").and_then(J::as_str).is_some_and(|p| !p.is_empty()) => {
                        let n = |k: &str| l.get(k).map(|v| if v.is_null() { "None".to_string() } else { v.to_string() }).unwrap_or("0".into());
                        msg = format!("{}:{}:{}: {msg}", l["path"].as_str().unwrap(), n("line"), n("column"));
                    }
                    J::String(l) if !l.is_empty() => msg = format!("{l}: {msg}"), // (sweetpad: "path:line:column")
                    _ => {}
                }
                let mut d = ev;
                d["time"] = json!(super::now()); // (when: the issue's Timestamp)
                x.last.diagnostics.push(d);
                if stream {
                    show(x, &msg);
                }
                diags.push(msg);
            }
            "result" => result = Some(ev),
            _ => {}
        }
        Ok(())
    });
    x.last.ended = Some(super::now());
    let status = status_res?;
    let res = result.unwrap_or(J::Null);
    let ok = res["ok"].as_bool().unwrap_or(false) && status.success();
    if !res.is_null() && !ok {
        let err = &res["error"];
        for d in err["diagnostics"].as_array().into_iter().flatten() {
            let m = format!("{}: {}", d["severity"].as_str().unwrap_or("error"), d["message"].as_str().unwrap_or(""));
            if !diags.contains(&m) {
                diags.push(m);
            }
        }
        if let Some(m) = err["message"].as_str().filter(|m| !m.is_empty()) {
            diags.push(format!("error: {m}"));
        }
    }
    let data = res.get("data").filter(|d| d.is_object()).cloned().unwrap_or(json!({}));
    Ok(Run { ok, data, diags: diags.join("\n") })
}

/// KEY=MIN for a deployment-target error, when no target of the project sets KEY above MIN
#[cfg(unix)]
fn deployment_retry(x: &Ctx, diags: &str) -> Option<Vec<String>> {
    static ERR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"deployment target '([A-Z_]+)' is set to ([\d.]+), but the range of supported deployment target versions is ([\d.]+) to").unwrap());
    let fixes: std::collections::BTreeMap<String, String> = ERR.captures_iter(diags).map(|m| (m[1].to_string(), m[3].to_string())).collect();
    if fixes.is_empty() {
        return None;
    }
    let ver = |s: &str| s.split('.').filter(|x| !x.is_empty() && x.chars().all(|c| c.is_ascii_digit())).map(|x| x.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    let res: Vec<(&String, &String, Regex)> = fixes.iter().map(|(k, mn)| (k, mn, Regex::new(&format!(r#"{}\s*=\s*"?([\d.]+)"#, regex_lite::escape(k))).unwrap())).collect();
    for f in x.a.project_files() {
        let Ok(b) = std::fs::read(&f) else { continue };
        let text = String::from_utf8_lossy(&b);
        for (k, mn, re) in &res {
            for v in re.captures_iter(&text) {
                if ver(&v[1]) > ver(mn) {
                    say(&format!("a target sets {k} = {}, others are below the SDK's {mn}: raise those in the project", &v[1]));
                    return None;
                }
            }
        }
    }
    Some(fixes.iter().map(|(k, v)| format!("{k}={v}")).collect())
}

/// A build with the stand-in's retries: deployment targets the SDK no longer supports (not for test actions, as
/// Xcode; XCODEBUILD_STRICT), App Intents metadata the Linux processor refuses, package Clang modules' module maps
/// for transitive importers. (ok, sweetpad's result data)
#[cfg(unix)]
pub fn build_with_retries(x: &mut Ctx, cmd: &[&str], before: Option<&dyn Fn()>) -> Result<(bool, J)> {
    let mut extra: Vec<String> = vec![];
    for _ in 0..3 {
        if let Some(b) = before {
            b();
        }
        let r = run(x, cmd, &extra, true)?;
        x.last_diags = r.diags.clone();
        if r.ok {
            return Ok((true, r.data));
        }
        let mut more = vec![];
        // (a test action is Apple's: tests are a project's check, and Xcode fails the build there)
        let tests = x.a.has_action(&["test", "build-for-testing", "test-without-building"]);
        let strict = std::env::var("XCODEBUILD_STRICT").unwrap_or_else(|_| if tests { "1" } else { "0" }.into());
        let dt = if strict != "1" { deployment_retry(x, &r.diags) } else { None };
        if let Some(dt) = dt.filter(|d| !d.iter().all(|s| extra.contains(s))) {
            say(&format!("raising deployment targets the SDK no longer supports (Xcode stops here; XCODEBUILD_STRICT=1 does too): {}", dt.join(" ")));
            more.extend(dt);
        }
        if (r.diags.contains("appintentsmetadataprocessor")
            || r.diags.contains("appintentsnltrainingprocessor")
            || r.diags.contains("appintents-phrases.json"))
            && !extra.iter().any(|e| e == "LM_SKIP_METADATA_EXTRACTION=YES")
        {
            say("the Linux App Intents processor refused this project's App Intents (above); building without their metadata (LM_SKIP_METADATA_EXTRACTION=YES): the app runs, its App Shortcuts are not registered");
            more.push("LM_SKIP_METADATA_EXTRACTION=YES".into());
        }
        if r.diags.contains("support aliasing to symbols of kind 3") && !extra.iter().any(|e| e.starts_with("ENABLE_DEBUG_DYLIB=")) {
            say("ld64.lld hit unsupported kind-3 alias symbols in a .debug.dylib target; retrying with ENABLE_DEBUG_DYLIB=NO");
            more.extend(["ENABLE_DEBUG_DYLIB=NO".into(), "ENABLE_XOJIT_PREVIEWS=NO".into(), "ENABLE_PREVIEWS=NO".into()]);
        }
        // a Clang module a Swift package builds, needed by importers of the package's Swift modules further down the
        // graph: Xcode finds its generated module map there, Swift Build only for direct dependents
        static MISSING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"missing required module '([A-Za-z0-9_]+)'").unwrap());
        let mods: std::collections::BTreeSet<String> = MISSING.captures_iter(&r.diags).map(|m| m[1].to_string()).collect();
        let have = extra.iter().find(|e| e.starts_with("OTHER_SWIFT_FLAGS=")).cloned().unwrap_or_default();
        let maps: Vec<String> = mods.iter().map(|m| format!("-Xcc -fmodule-map-file=$(OBJROOT)/GeneratedModuleMaps-$(PLATFORM_NAME)/{m}.modulemap")).filter(|m| !have.contains(m.as_str())).collect();
        if !maps.is_empty() {
            say(&format!("passing the module maps of package Clang modules to their transitive importers: {}", mods.iter().cloned().collect::<Vec<_>>().join(", ")));
            extra.retain(|e| *e != have);
            more.push(format!("{} {}", if have.is_empty() { "OTHER_SWIFT_FLAGS=$(inherited)" } else { &have }, maps.join(" ")));
        }
        // Linux ext4 is case-sensitive whereas macOS APFS resolves `#import <openssl/provider.h>`
        // against `OpenSSL.framework/Headers/provider.h` (#47). Create case-alias symlinks outside
        // BUILT_PRODUCTS_DIR and pass `-F<alias_dir>` on retry.
        if let Some((alias_dir, created)) = case_framework_retry(x, &r.diags)? {
            let fflag = format!("-F{}", alias_dir.display());
            let mut added = false;
            for key in ["OTHER_CFLAGS", "OTHER_CPLUSPLUSFLAGS"] {
                let prefix = format!("{key}=");
                let have = extra.iter().chain(more.iter()).find(|e| e.starts_with(&prefix)).cloned().unwrap_or_default();
                if !have.contains(fflag.as_str()) {
                    extra.retain(|e| !e.starts_with(&prefix));
                    more.retain(|e| !e.starts_with(&prefix));
                    let base = if have.is_empty() { format!("{key}=$(inherited)") } else { have };
                    more.push(format!("{base} {fflag}"));
                    added = true;
                }
            }
            let swift_fflag = format!("-Xcc {fflag}");
            let have_swift = extra.iter().chain(more.iter()).find(|e| e.starts_with("OTHER_SWIFT_FLAGS=")).cloned().unwrap_or_default();
            if !have_swift.contains(swift_fflag.as_str()) {
                extra.retain(|e| !e.starts_with("OTHER_SWIFT_FLAGS="));
                more.retain(|e| !e.starts_with("OTHER_SWIFT_FLAGS="));
                let base = if have_swift.is_empty() { "OTHER_SWIFT_FLAGS=$(inherited)".to_string() } else { have_swift };
                more.push(format!("{base} {swift_fflag}"));
                added = true;
            }
            if added {
                say(&format!(
                    "aliasing case-mismatched framework headers on Linux ({}) via -F{}",
                    created.join(", "),
                    alias_dir.display()
                ));
            }
        }
        if more.is_empty() {
            return Ok((false, r.data));
        }
        extra.extend(more);
    }
    Ok((false, json!({})))
}

#[cfg(unix)]
fn extract_missing_framework_headers(diags: &str) -> Vec<(String, String)> {
    static MISSING_HDR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"error: '([A-Za-z0-9_.-]+)/([^']+)' file not found").unwrap());
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for cap in MISSING_HDR.captures_iter(diags) {
        let pair = (cap[1].to_string(), cap[2].to_string());
        if seen.insert(pair.clone()) {
            out.push(pair);
        }
    }
    out
}

#[cfg(unix)]
fn create_case_framework_aliases(derived_data: &Path, missing: &[(String, String)]) -> Option<(PathBuf, Vec<String>)> {
    if missing.is_empty() {
        return None;
    }
    let products_root = derived_data.join("Build/Products");
    if !products_root.is_dir() {
        return None;
    }
    let mut search_dirs: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(&products_root).into_iter().flatten().flatten() {
        let p = entry.path();
        if p.is_dir() {
            let pkg_fw = p.join("PackageFrameworks");
            if pkg_fw.is_dir() {
                search_dirs.push(pkg_fw);
            }
            search_dirs.push(p);
        }
    }
    let alias_dir = derived_data.join("Build/Intermediates.noindex/x86sim-case-frameworks");
    let mut created = Vec::new();
    let mut seen_fw = std::collections::BTreeSet::new();
    for (req_fw, _req_hdr) in missing {
        if !seen_fw.insert(req_fw.clone()) {
            continue;
        }
        let target_name = format!("{req_fw}.framework");
        let mut matched: Option<PathBuf> = None;
        'dirs: for dir in &search_dirs {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let fname = entry.file_name();
                let fname_str = fname.to_string_lossy();
                let Some(actual_fw) = fname_str.strip_suffix(".framework") else { continue };
                if actual_fw.eq_ignore_ascii_case(req_fw) && actual_fw != req_fw {
                    let candidate = entry.path();
                    if candidate.join("Headers").is_dir() {
                        matched = Some(candidate);
                        break 'dirs;
                    }
                }
            }
        }
        if let Some(actual_path) = matched {
            if std::fs::create_dir_all(&alias_dir).is_err() {
                continue;
            }
            let link_path = alias_dir.join(&target_name);
            let _ = std::fs::remove_file(&link_path);
            if std::os::unix::fs::symlink(&actual_path, &link_path).is_ok() {
                let actual_name = actual_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                created.push(format!("{target_name}->{actual_name}"));
            }
        }
    }
    if created.is_empty() {
        None
    } else {
        Some((alias_dir, created))
    }
}

#[cfg(unix)]
fn case_framework_retry(x: &Ctx, diags: &str) -> Result<Option<(PathBuf, Vec<String>)>> {
    let missing = extract_missing_framework_headers(diags);
    if missing.is_empty() {
        return Ok(None);
    }
    let derived_data = match x.a.opt("-derivedDataPath").map(PathBuf::from) {
        Some(p) => p,
        None => {
            let st_map = settings_checked(x, None)?;
            let Some(p) = st_map.values().find_map(|st| {
                let bd = st.get("BUILD_DIR").and_then(J::as_str)?;
                Path::new(bd).parent()?.parent().map(PathBuf::from)
            }) else {
                return Ok(None);
            };
            p
        }
    };
    Ok(create_case_framework_aliases(&derived_data, &missing))
}

/// `sweetpad settings show` (JSON): the targets' resolved settings, or sweetpad's output when it gave none
#[cfg(unix)]
fn settings_show(x: &Ctx, target: Option<&str>) -> Result<std::result::Result<Vec<J>, String>> {
    let a = &x.a;
    let mut full: Vec<String> = vec!["-o".into(), "json".into(), "settings".into(), "show".into()];
    if let Some((k, p)) = a.container()? {
        full.extend([k.opt().into(), p]);
    }
    if let Some(t) = target {
        full.extend(["--target".into(), t.into()]);
    }
    for (o, f) in [("-scheme", "--scheme"), ("-configuration", "--configuration")] {
        if let Some(v) = a.opt(o) {
            full.extend([f.into(), v.into()]);
        }
    }
    full.extend(["--destination".into(), a.destination().into(), "--".into()]);
    full.extend(passthrough(x)?);
    let mut cmd = Command::new(sweetpad()?);
    cmd.args(&full).envs(build_env()?);
    let (_, stdout, stderr) = run_captured_output(cmd, sweetpad_idle_timeout())?;
    let text = String::from_utf8_lossy(&stdout).into_owned();
    match serde_json::from_str::<J>(&text).ok().and_then(|j| j["data"]["targets"].as_array().cloned()) {
        Some(t) => Ok(Ok(t)),
        None => Ok(Err(text + &String::from_utf8_lossy(&stderr))),
    }
}

#[cfg(unix)]
fn target_name(t: &J) -> String {
    ["target", "name"].iter().find_map(|k| t[*k].as_str().filter(|s| !s.is_empty())).or(t["settings"]["TARGET_NAME"].as_str()).unwrap_or("").to_string()
}

fn read_plist_dict(path: &Path) -> Option<plist::Dictionary> {
    plist::Value::from_file(path).ok()?.into_dictionary()
}

fn read_json_obj(path: &Path) -> Option<serde_json::Map<String, J>> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice::<J>(&bytes).ok()?.as_object().cloned()
}

fn plist_str(dict: &Option<plist::Dictionary>, key: &str) -> Option<String> {
    dict.as_ref()?.get(key)?.as_string().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn json_str(obj: &Option<serde_json::Map<String, J>>, key: &str) -> Option<String> {
    obj.as_ref()?.get(key)?.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn parse_sdk_version(s: &str) -> Option<(u32, u32, u32)> {
    let mut parts = s.trim().split('.').map(|p| p.parse::<u32>().ok());
    let major = parts.next()??;
    let minor = match parts.next() {
        Some(Some(m)) => m,
        Some(None) => return None,
        None => 0,
    };
    let patch = match parts.next() {
        Some(Some(p)) => p,
        Some(None) => return None,
        None => 0,
    };
    Some((major, minor, patch))
}

fn as_legal_c_ident(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 1);
    for (i, ch) in s.chars().enumerate() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            if i == 0 && ch.is_ascii_digit() {
                out.push('_');
            }
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    out
}

fn sdk_base_name(canonical: &str) -> Option<&str> {
    let idx = canonical.find(|c: char| c.is_ascii_digit())?;
    (idx > 0).then(|| &canonical[..idx])
}

fn trailing_version(canonical: &str) -> Option<&str> {
    let idx = canonical.find(|c: char| c.is_ascii_digit())?;
    let tail = &canonical[idx..];
    parse_sdk_version(tail).map(|_| tail)
}

fn resolve_short_sdk_path(name: &str) -> Option<PathBuf> {
    const PLATFORMS: [(&str, &str); 9] = [
        ("iphonesimulator", "iPhoneSimulator"),
        ("iphoneos", "iPhoneOS"),
        ("appletvsimulator", "AppleTVSimulator"),
        ("appletvos", "AppleTVOS"),
        ("watchsimulator", "WatchSimulator"),
        ("watchos", "WatchOS"),
        ("xrsimulator", "XRSimulator"),
        ("xros", "XROS"),
        ("macosx", "MacOSX"),
    ];
    let lower = name.to_ascii_lowercase();
    let (_, plat) = PLATFORMS.iter().find(|(p, _)| lower == *p || lower.starts_with(p))?;
    let sdks_dir = sdk_bundle().ok()?.join(format!("Developer/Platforms/{plat}.platform/Developer/SDKs"));
    let alias = sdks_dir.join(format!("{plat}.sdk"));
    if alias.is_dir() {
        return Some(std::fs::canonicalize(&alias).unwrap_or(alias));
    }
    let mut candidates: Vec<PathBuf> = std::fs::read_dir(&sdks_dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(plat) && n.ends_with(".sdk"))
        })
        .collect();
    candidates.sort();
    candidates.pop()
}

/// Fill SDK identity settings (`SDK_DIR`, `SDK_NAME`, `SDK_NAMES`, `SDK_VERSION*`, `SDK_PRODUCT_BUILD_VERSION`,
/// `SDK_DIR_<ident>`) from `SDKROOT` and its `SDKSettings.plist` / `SDKSettings.json` / `SystemVersion.plist`,
/// matching Swift Build's `Settings.swift` when sweetpad's settings dump omits them.
pub(crate) fn fill_sdk_settings(st: &mut IndexMap<String, J>) {
    let Some(sdkroot) = st.get("SDKROOT").and_then(J::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string) else {
        return;
    };
    let (sdk_dir, sdk_path) = if Path::new(&sdkroot).is_dir() || sdkroot.starts_with('/') {
        (sdkroot.clone(), PathBuf::from(&sdkroot))
    } else if let Some(resolved) = resolve_short_sdk_path(&sdkroot) {
        (resolved.display().to_string(), resolved)
    } else {
        return;
    };

    let sdk_plist = read_plist_dict(&sdk_path.join("SDKSettings.plist"));
    let sdk_json = read_json_obj(&sdk_path.join("SDKSettings.json"));
    let sys_ver = read_plist_dict(&sdk_path.join("System/Library/CoreServices/SystemVersion.plist"));

    let mut version_str = plist_str(&sdk_plist, "Version")
        .or_else(|| json_str(&sdk_json, "Version"))
        .or_else(|| plist_str(&sys_ver, "Version"))
        .or_else(|| plist_str(&sys_ver, "ProductVersion"));

    let canonical_name = plist_str(&sdk_plist, "CanonicalName")
        .or_else(|| json_str(&sdk_json, "CanonicalName"))
        .or_else(|| {
            let resolved = std::fs::canonicalize(&sdk_path).unwrap_or_else(|_| sdk_path.clone());
            let fname = resolved.file_name()?.to_string_lossy();
            let stem = fname.strip_suffix(".sdk").or_else(|| fname.strip_suffix(".SDK"))?;
            let lower = stem.to_ascii_lowercase();
            if lower.is_empty() {
                return None;
            }
            if !lower.chars().any(|c| c.is_ascii_digit()) {
                if let Some(ref v) = version_str {
                    return Some(format!("{lower}{v}"));
                }
            }
            Some(lower)
        });

    if version_str.is_none() {
        version_str = canonical_name.as_deref().and_then(trailing_version).map(str::to_string);
    }

    let product_build_version = plist_str(&sys_ver, "ProductBuildVersion")
        .or_else(|| plist_str(&sdk_plist, "ProductBuildVersion"))
        .or_else(|| json_str(&sdk_json, "ProductBuildVersion"));

    let mut set_default = |k: &str, v: String| {
        if !v.is_empty() && st.get(k).is_none_or(|cur| cur.is_null() || cur.as_str().is_some_and(str::is_empty)) {
            st.insert(k.to_string(), J::String(v));
        }
    };

    set_default("SDK_DIR", sdk_dir.clone());
    if let Some(ref canonical) = canonical_name {
        set_default("SDK_NAME", canonical.clone());
        set_default("SDK_NAMES", canonical.clone());
        set_default(&format!("SDK_DIR_{}", as_legal_c_ident(canonical)), sdk_dir.clone());
        if let Some(base) = sdk_base_name(canonical) {
            set_default(&format!("SDK_DIR_{}", as_legal_c_ident(base)), sdk_dir.clone());
        }
    }
    if let Some(pbv) = product_build_version {
        set_default("SDK_PRODUCT_BUILD_VERSION", pbv);
    }
    if let Some((major, minor, patch)) = version_str.as_deref().and_then(parse_sdk_version) {
        set_default("SDK_VERSION", format!("{major}.{minor}"));
        set_default("SDK_VERSION_ACTUAL", format!("{major}{minor:02}{patch:02}"));
        let is_legacy_macos = canonical_name.as_deref().is_some_and(|c| c.starts_with("macosx")) && major <= 10;
        if is_legacy_macos {
            set_default("SDK_VERSION_MAJOR", format!("{major}{minor:02}00"));
            set_default("SDK_VERSION_MINOR", format!("{minor}{patch:02}"));
        } else {
            set_default("SDK_VERSION_MAJOR", format!("{major}0000"));
            set_default("SDK_VERSION_MINOR", format!("{major}{minor:02}00"));
        }
    }
}

/// Resolved build settings: {target name: settings} for the scheme, or for one target, propagating
/// signal interrupts and MCP cancellation while returning an empty map on ordinary `settings show` errors.
#[cfg(unix)]
pub fn settings_checked(x: &Ctx, target: Option<&str>) -> Result<IndexMap<String, IndexMap<String, J>>> {
    let ts = match settings_show(x, target) {
        Ok(Ok(ts)) => ts,
        Ok(Err(_)) => return Ok(IndexMap::new()),
        Err(e) if signal_interrupt(&e).is_some() || crate::cancel::requested() => return Err(e),
        Err(_) => return Ok(IndexMap::new()),
    };
    Ok(ts
        .iter()
        .map(|t| {
            let mut st: IndexMap<String, J> = serde_json::from_value(t["settings"].clone()).unwrap_or_default();
            fill_sdk_settings(&mut st);
            (target_name(t), st)
        })
        .collect())
}

/// Resolved build settings: {target name: settings} for the scheme, or for one target
#[cfg(unix)]
pub fn settings(x: &Ctx, target: Option<&str>) -> IndexMap<String, IndexMap<String, J>> {
    settings_checked(x, target).unwrap_or_default()
}

/// -showBuildSettings [-json]
#[cfg(unix)]
pub fn show_build_settings(x: &Ctx) -> Result<i32> {
    let a = &x.a;
    let targets = match settings_show(x, a.opt("-target"))? {
        Ok(t) => t,
        Err(text) => {
            if text.contains("no target matched scheme") && a.flag("-skipUnavailableActions") {
                return Ok(0); // a scheme that builds nothing (test-only): xcodebuild prints no settings for it
            }
            eprint!("{text}");
            return Ok(65);
        }
    };
    let action = a.actions.first().map(String::as_str).unwrap_or("build");
    let mut out = vec![];
    for t in &targets {
        let mut st: IndexMap<String, J> = serde_json::from_value(t["settings"].clone()).unwrap_or_default();
        // a generic build has no run destination: report the arm64 slice the build makes
        if matches!(st.get("ARCHS").and_then(J::as_str), Some("x86_64" | "")) {
            for k in ["ARCHS", "CURRENT_ARCH", "NATIVE_ARCH"] {
                st.insert(k.into(), "arm64".into());
            }
        }
        st.insert("ACTION".into(), action.into());
        // the SDK's default (SDKSettings DefaultProperties): sweetpad's settings dump leaves it empty
        if st.get("PLATFORM_NAME").and_then(J::as_str).is_some_and(|p| p.ends_with("simulator"))
            && st.get("LLVM_TARGET_TRIPLE_SUFFIX").is_none_or(|v| v.as_str().is_some_and(str::is_empty) || v.is_null())
        {
            st.insert("LLVM_TARGET_TRIPLE_SUFFIX".into(), "-simulator".into());
        }
        fill_sdk_settings(&mut st);
        out.push((target_name(t), st));
    }
    if a.flag("-json") {
        #[derive(serde::Serialize)]
        struct Row<'a> {
            action: &'a str,
            target: &'a str,
            #[serde(rename = "buildSettings")]
            build_settings: &'a IndexMap<String, J>,
        }
        let rows: Vec<Row> = out.iter().map(|(t, st)| Row { action, target: t, build_settings: st }).collect();
        super::out(&py_json(&rows, 2));
    } else {
        for (t, st) in &out {
            super::out(&format!("Build settings for action {action} and target {t}:"));
            let mut keys: Vec<&String> = st.keys().collect();
            keys.sort();
            for k in keys {
                super::out(&format!("    {k} = {}", super::py_str(&st[k])));
            }
            super::out("");
        }
    }
    Ok(0)
}

#[cfg(not(unix))]
pub fn show_build_settings(x: &Ctx) -> Result<i32> {
    let a = &x.a;
    let mut xc_args: Vec<String> = Vec::new();
    for (k, v) in &a.opts {
        if matches!(k.as_str(), "-workspace" | "-project" | "-scheme" | "-target" | "-configuration" | "-sdk" | "-derivedDataPath") {
            xc_args.push(k.clone());
            xc_args.push(v.clone());
        }
    }
    for d in &a.destinations {
        xc_args.push("-destination".into());
        xc_args.push(d.clone());
    }
    xc_args.extend(a.settings.iter().cloned());
    xc_args.push("-showBuildSettings".into());
    // Resolve via our native xcbuild engine and enrich with fill_sdk_settings.
    let out_cmd = std::process::Command::new(crate::dev::current_bin())
        .args(["tool", "xcbuild"])
        .args(&xc_args)
        .output()?;
    if !out_cmd.status.success() {
        eprint!("{}", String::from_utf8_lossy(&out_cmd.stderr));
        return Ok(65);
    }
    let mut st: IndexMap<String, J> = IndexMap::new();
    for line in String::from_utf8_lossy(&out_cmd.stdout).lines() {
        if let Some((k, v)) = line.trim().split_once(" = ") {
            st.insert(k.trim().to_string(), J::String(v.trim().to_string()));
        }
    }
    let action = a.actions.first().map(String::as_str).unwrap_or("build");
    st.insert("ACTION".into(), action.into());
    fill_sdk_settings(&mut st);
    let target = st
        .get("TARGET_NAME")
        .and_then(J::as_str)
        .map(String::from)
        .or_else(|| a.opt("-target").or_else(|| a.scheme()).map(String::from))
        .unwrap_or_else(|| "Target".into());
    if a.flag("-json") {
        #[derive(serde::Serialize)]
        struct Row<'a> {
            action: &'a str,
            target: &'a str,
            #[serde(rename = "buildSettings")]
            build_settings: &'a IndexMap<String, J>,
        }
        let rows = vec![Row { action, target: &target, build_settings: &st }];
        super::out(&py_json(&rows, 2));
    } else {
        super::out(&format!("Build settings for action {action} and target {target}:"));
        let mut keys: Vec<&String> = st.keys().collect();
        keys.sort();
        for k in keys {
            super::out(&format!("    {k} = {}", super::py_str(&st[k])));
        }
        super::out("");
    }
    Ok(0)
}

/// -list [-json]: the schemes (sweetpad scheme list), and a project's targets and configurations (its pbxproj)
pub fn list_project(x: &Ctx) -> Result<i32> {
    let a = &x.a;
    let Some((kind, path)) = a.container()? else { return die("the directory does not contain an Xcode project or workspace", 66) };
    #[cfg(unix)]
    let schemes: Vec<String> = {
        let mut cmd = Command::new(sweetpad()?);
        cmd.args(["-o", "json", "scheme", "list", kind.opt(), &path]).envs(build_env()?);
        let (_, stdout, _) = run_captured_output(cmd, sweetpad_idle_timeout())?;
        let text = String::from_utf8_lossy(&stdout);
        match serde_json::from_str::<J>(&text) {
            Ok(j) => j["data"]["schemes"].as_array().into_iter().flatten().map(|s| s.get("name").and_then(J::as_str).map(String::from).unwrap_or_else(|| super::py_str(s))).collect(),
            Err(_) => text.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect(),
        }
    };
    #[cfg(not(unix))]
    let schemes: Vec<String> = {
        let mut found: Vec<String> = super::args::glob(Path::new(&path).join("xcshareddata/xcschemes/*.xcscheme"))
            .into_iter()
            .filter_map(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
            .collect();
        found.sort();
        found.dedup();
        found
    };
    let name = super::args::stem(&path);
    let (mut targets, mut configs) = (vec![], vec![]);
    if kind == super::args::Kind::Project {
        let p = crate::dev::pbxproj::read(&Path::new(&path).join("project.pbxproj"))?;
        let root = p.root().ok_or_else(|| anyhow::anyhow!("{path}: no rootObject"))?;
        let ids: Vec<&str> = root.get("targets").and_then(plist::Value::as_array).into_iter().flatten().filter_map(plist::Value::as_string).collect();
        targets = ids.iter().map(|id| p.object(id).and_then(|t| crate::dev::pbxproj::str(t, "name")).unwrap_or(id).to_string()).collect();
        configs = p
            .get(root, "buildConfigurationList")
            .map(|l| p.refs(l, "buildConfigurations").iter().map(|(_, c)| crate::dev::pbxproj::str(c, "name").unwrap_or("").to_string()).collect())
            .unwrap_or_default();
    }
    if a.flag("-json") {
        // (keys in xcodebuild's order: name, schemes, targets, configurations)
        let mut body: IndexMap<&str, J> = IndexMap::from([("name", J::from(name)), ("schemes", json!(schemes))]);
        if kind == super::args::Kind::Project {
            body.extend([("targets", json!(targets)), ("configurations", json!(configs))]);
        }
        let top: IndexMap<&str, IndexMap<&str, J>> = IndexMap::from([(kind.word(), body)]);
        super::out(&py_json(&top, 2));
        return Ok(0);
    }
    if kind == super::args::Kind::Project {
        super::out(&format!("Information about project \"{name}\":\n    Targets:"));
        targets.iter().for_each(|t| super::out(&format!("        {t}")));
        super::out("\n    Build Configurations:");
        configs.iter().for_each(|c| super::out(&format!("        {c}")));
        super::out(&format!("\n    If no build configuration is specified and -scheme is not passed then \"{}\" is used.\n", configs.last().map_or("Release", String::as_str)));
        super::out("    Schemes:");
    } else {
        super::out(&format!("Information about workspace \"{name}\":\n    Schemes:"));
    }
    schemes.iter().for_each(|s| super::out(&format!("        {s}")));
    Ok(0)
}

/// RAII guard that temporarily augments `project.pbxproj` files whose `PBXNativeTarget`s link SwiftPM products
/// via `PBXFrameworksBuildPhase` `PBXBuildFile.productRef` without listing them in `packageProductDependencies`
/// (which Apple Xcode supports, e.g. VLC for iOS, but Swift Build / sweetpad PIF generation omits). Restores the
/// exact original bytes on drop so the source checkout is never left dirty.
struct PbxprojPkgDepGuard(Vec<(PathBuf, Vec<u8>)>);

impl Drop for PbxprojPkgDepGuard {
    fn drop(&mut self) {
        for (path, orig) in self.0.drain(..) {
            let _ = std::fs::write(&path, orig);
        }
    }
}

fn find_pbx_object_span(text: &str, id: &str) -> Option<(usize, usize)> {
    let re = Regex::new(&format!(r"(?m)^\s*{}(?:\s*/\*[^*]*\*/)?\s*=\s*\{{", regex_lite::escape(id))).ok()?;
    let m = re.find(text)?;
    let open = m.end() - 1;
    let bytes = text.as_bytes();
    let mut i = open;
    let mut depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'"' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                continue;
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some((open, i + 1));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

pub(crate) fn synthesize_missing_package_product_dependencies(text: &str) -> Option<String> {
    let doc = match crate::dev::pbxproj::parse(text).ok()? {
        plist::Value::Dictionary(d) => d,
        _ => return None,
    };
    let pbx = crate::dev::pbxproj::Pbxproj { doc };
    let mut patches: Vec<(String, Vec<(String, String)>)> = Vec::new();
    for (tid, target) in pbx.of_isa("PBXNativeTarget") {
        let mut existing: std::collections::BTreeSet<String> = target
            .get("packageProductDependencies")
            .and_then(plist::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(plist::Value::as_string)
            .map(String::from)
            .collect();
        let mut missing: Vec<(String, String)> = Vec::new();
        for (_, phase) in pbx.refs(target, "buildPhases") {
            if crate::dev::pbxproj::str(phase, "isa") != Some("PBXFrameworksBuildPhase") {
                continue;
            }
            for (_, bf) in pbx.refs(phase, "files") {
                let Some(pref) = crate::dev::pbxproj::str(bf, "productRef").filter(|s| !s.is_empty()) else {
                    continue;
                };
                let Some(dep) = pbx.object(pref) else { continue };
                if crate::dev::pbxproj::str(dep, "isa") != Some("XCSwiftPackageProductDependency") {
                    continue;
                }
                if existing.insert(pref.to_string()) {
                    let name = crate::dev::pbxproj::str(dep, "productName").unwrap_or("").to_string();
                    missing.push((pref.to_string(), name));
                }
            }
        }
        if !missing.is_empty() {
            patches.push((tid.to_string(), missing));
        }
    }
    if patches.is_empty() {
        return None;
    }
    let mut out = text.to_string();
    let mut applied = false;
    for (tid, missing) in patches {
        let Some((start, end)) = find_pbx_object_span(&out, &tid) else {
            continue;
        };
        let block = &out[start..end];
        let entries: String = missing
            .iter()
            .map(|(id, name)| {
                if name.is_empty() {
                    format!("\t\t\t\t{id},\n")
                } else {
                    format!("\t\t\t\t{id} /* {name} */,\n")
                }
            })
            .collect();
        if let Some(re) = Regex::new(r"packageProductDependencies\s*=\s*\(").ok() {
            if let Some(m) = re.find(block) {
                if let Some(close_rel) = block[m.end()..].find(");") {
                    let ins = start + m.end() + close_rel;
                    let prefix = if ins > 0 && !out.as_bytes()[ins - 1].is_ascii_whitespace() { "\n" } else { "" };
                    out.insert_str(ins, &format!("{prefix}{entries}"));
                    applied = true;
                    continue;
                }
            }
        }
        if let Some(isa_pos) = block.find("isa = PBXNativeTarget;") {
            let line_end = block[isa_pos..].find('\n').map(|o| isa_pos + o + 1).unwrap_or(isa_pos + "isa = PBXNativeTarget;".len());
            let ins = start + line_end;
            out.insert_str(ins, &format!("\t\t\tpackageProductDependencies = (\n{entries}\t\t\t);\n"));
            applied = true;
        }
    }
    applied.then_some(out)
}

/// Neutralizes macOS-only Firebase Crashlytics dSYM upload script phases (`Crashlytics/run` or
/// `Crashlytics/upload-symbols`, which invoke a Darwin Mach-O binary on Linux) with a warning-only
/// script during the build; `PbxprojPkgDepGuard` restores the exact original bytes on drop.
pub(crate) fn skip_macos_crashlytics_script_phases(text: &str) -> Option<String> {
    let doc = match crate::dev::pbxproj::parse(text).ok()? {
        plist::Value::Dictionary(d) => d,
        _ => return None,
    };
    let pbx = crate::dev::pbxproj::Pbxproj { doc };
    let mut phase_ids: Vec<String> = Vec::new();
    for (pid, phase) in pbx.of_isa("PBXShellScriptBuildPhase") {
        let Some(script) = crate::dev::pbxproj::str(phase, "shellScript") else {
            continue;
        };
        if script.contains("Crashlytics/run") || script.contains("Crashlytics/upload-symbols") {
            phase_ids.push(pid.to_string());
        }
    }
    if phase_ids.is_empty() {
        return None;
    }
    let mut out = text.to_string();
    let mut applied = false;
    let field_re = Regex::new(r"shellScript\s*=\s*").ok()?;
    for pid in phase_ids {
        let Some((start, end)) = find_pbx_object_span(&out, &pid) else {
            continue;
        };
        let block = &out[start..end];
        let Some(m) = field_re.find(block) else {
            continue;
        };
        let val_start = start + m.end();
        let bytes = out.as_bytes();
        let mut i = val_start;
        if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
        } else {
            while i < bytes.len() && bytes[i] != b';' {
                i += 1;
            }
        }
        let replacement = "\"echo \\\"warning: x86sim xcodebuild: skipping macOS-only Crashlytics dSYM upload script phase on Linux\\\"\\n\"";
        out.replace_range(val_start..i, replacement);
        applied = true;
    }
    applied.then_some(out)
}

/// Removes references to watchOS companion targets (`watchapp` / `watchapp2` / `watchkit2-extension` or
/// `SDKROOT = watchos`) and `Embed Watch Content` copy-files phases from host iOS targets when the installed
/// slim Darwin SDK omits `WatchOS.platform` / `WatchSimulator.platform`. `PbxprojPkgDepGuard` restores exact
/// original bytes on drop.
pub(crate) fn skip_missing_watchos_targets(text: &str) -> Option<String> {
    let doc = match crate::dev::pbxproj::parse(text).ok()? {
        plist::Value::Dictionary(d) => d,
        _ => return None,
    };
    let pbx = crate::dev::pbxproj::Pbxproj { doc };
    let mut watch_targets: HashSet<String> = HashSet::new();
    for (tid, target) in pbx.of_isa("PBXNativeTarget") {
        let ptype = crate::dev::pbxproj::str(target, "productType").unwrap_or("");
        let is_watch_type = matches!(
            ptype,
            "com.apple.product-type.application.watchapp"
                | "com.apple.product-type.application.watchapp2"
                | "com.apple.product-type.watchkit-extension"
                | "com.apple.product-type.watchkit2-extension"
        );
        let is_watch_sdk = crate::dev::pbxproj::str(target, "buildConfigurationList")
            .and_then(|id| pbx.object(id))
            .and_then(|cl| cl.get("buildConfigurations"))
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_string())
            .filter_map(|id| pbx.object(id))
            .any(|cfg| {
                cfg.get("buildSettings")
                    .and_then(|v| v.as_dictionary())
                    .and_then(|bs| bs.get("SDKROOT"))
                    .and_then(|v| v.as_string())
                    .is_some_and(|s| s.eq_ignore_ascii_case("watchos"))
            });
        if is_watch_type || is_watch_sdk {
            watch_targets.insert(tid.to_string());
        }
    }
    if watch_targets.is_empty() {
        return None;
    }
    let mut drop_dep_ids: HashSet<String> = HashSet::new();
    for (did, dep) in pbx.of_isa("PBXTargetDependency") {
        if crate::dev::pbxproj::str(dep, "target").is_some_and(|t| watch_targets.contains(t)) {
            drop_dep_ids.insert(did.to_string());
        }
    }
    let mut drop_phase_ids: HashSet<String> = HashSet::new();
    for (pid, phase) in pbx.of_isa("PBXCopyFilesBuildPhase") {
        let name = crate::dev::pbxproj::str(phase, "name").unwrap_or("");
        let dst = crate::dev::pbxproj::str(phase, "dstPath").unwrap_or("");
        if name.contains("Embed Watch Content") || dst.contains("$(CONTENTS_FOLDER_PATH)/Watch") {
            drop_phase_ids.insert(pid.to_string());
        }
    }
    if drop_dep_ids.is_empty() && drop_phase_ids.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut applied = false;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let tok = trimmed.split(|c: char| c.is_whitespace() || c == ',' || c == ';').next().unwrap_or("");
        if (!drop_dep_ids.is_empty() && drop_dep_ids.contains(tok) && trimmed.contains(','))
            || (!drop_phase_ids.is_empty() && drop_phase_ids.contains(tok) && trimmed.contains(','))
        {
            applied = true;
            continue;
        }
        out.push_str(line);
    }
    applied.then_some(out)
}

fn stage_missing_package_product_dependencies(project_files: &[PathBuf], watch_sdk_missing: bool) -> PbxprojPkgDepGuard {
    let mut saved = Vec::new();
    for path in project_files {
        let Ok(orig) = std::fs::read(path) else { continue };
        let Ok(text) = std::str::from_utf8(&orig) else { continue };
        let mut current = text.to_string();
        let mut changed = false;
        if let Some(patched) = synthesize_missing_package_product_dependencies(&current) {
            say(&format!(
                "synthesizing missing packageProductDependencies from Frameworks productRef entries in {} (restored after build)",
                path.display()
            ));
            current = patched;
            changed = true;
        }
        if let Some(patched) = skip_macos_crashlytics_script_phases(&current) {
            say(&format!(
                "skipping macOS-only Crashlytics dSYM upload script phase(s) in {} (restored after build)",
                path.display()
            ));
            current = patched;
            changed = true;
        }
        if watch_sdk_missing {
            if let Some(patched) = skip_missing_watchos_targets(&current) {
                say(&format!(
                    "pruning watchOS companion target dependencies in {} because WatchOS SDK is not installed (restored after build)",
                    path.display()
                ));
                current = patched;
                changed = true;
            }
        }
        if changed && std::fs::write(path, current.as_bytes()).is_ok() {
            saved.push((path.clone(), orig));
        }
    }
    PbxprojPkgDepGuard(saved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn case_framework_aliases_symlinks_mismatched_case_outside_products() {
        let diag = "NCEndToEndEncryption.m:12:9: error: 'openssl/provider.h' file not found";
        let missing = extract_missing_framework_headers(diag);
        assert_eq!(missing, vec![("openssl".to_string(), "provider.h".to_string())]);

        let tmp = std::env::temp_dir().join(format!("x86sim-case-fw-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let fw_headers = tmp.join("Build/Products/Debug-iphonesimulator/OpenSSL.framework/Headers");
        std::fs::create_dir_all(&fw_headers).unwrap();
        std::fs::write(fw_headers.join("provider.h"), "// test").unwrap();

        let (alias_dir, created) = create_case_framework_aliases(&tmp, &missing).expect("alias created");
        assert!(alias_dir.ends_with("Build/Intermediates.noindex/x86sim-case-frameworks"));
        assert_eq!(created, vec!["openssl.framework->OpenSSL.framework".to_string()]);
        assert!(alias_dir.join("openssl.framework/Headers/provider.h").is_file());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn synthesizes_missing_package_product_dependencies_from_product_ref() {
        let pbx = r#"// !$*UTF8*$!
{
	archiveVersion = 1;
	objects = {
		BF0001 /* PCloudSDKSwift in Frameworks */ = {isa = PBXBuildFile; productRef = PD0001 /* PCloudSDKSwift */; };
		BF0002 /* MarqueeLabel in Frameworks */ = {isa = PBXBuildFile; productRef = PD0002 /* MarqueeLabel */; };
		FW0001 /* Frameworks */ = {
			isa = PBXFrameworksBuildPhase;
			files = (
				BF0001 /* PCloudSDKSwift in Frameworks */,
				BF0002 /* MarqueeLabel in Frameworks */,
			);
		};
		TG0001 /* App */ = {
			isa = PBXNativeTarget;
			buildPhases = (
				FW0001 /* Frameworks */,
			);
			name = App;
		};
		PD0001 /* PCloudSDKSwift */ = {
			isa = XCSwiftPackageProductDependency;
			productName = PCloudSDKSwift;
		};
		PD0002 /* MarqueeLabel */ = {
			isa = XCSwiftPackageProductDependency;
			productName = MarqueeLabel;
		};
	};
}
"#;
        let patched = synthesize_missing_package_product_dependencies(pbx).expect("should synthesize missing deps");
        assert!(patched.contains("packageProductDependencies = ("));
        assert!(patched.contains("PD0001 /* PCloudSDKSwift */,"));
        assert!(patched.contains("PD0002 /* MarqueeLabel */,"));
        // Parsed output must remain valid OpenStep pbxproj with both product deps on TG0001.
        let doc = match crate::dev::pbxproj::parse(&patched).expect("valid pbxproj") {
            plist::Value::Dictionary(d) => d,
            _ => panic!("expected dictionary"),
        };
        let parsed = crate::dev::pbxproj::Pbxproj { doc };
        let tg = parsed.object("TG0001").expect("target exists");
        let deps: Vec<&str> = tg
            .get("packageProductDependencies")
            .and_then(plist::Value::as_array)
            .unwrap()
            .iter()
            .filter_map(plist::Value::as_string)
            .collect();
        assert_eq!(deps, vec!["PD0001", "PD0002"]);
        // Idempotent on second pass.
        assert!(synthesize_missing_package_product_dependencies(&patched).is_none());
    }

    #[test]
    fn skips_macos_crashlytics_script_phases_preserving_valid_pbxproj() {
        let pbx = r#"// !$*UTF8*$!
{
	archiveVersion = 1;
	objects = {
		SH0001 /* Crashlytics dSYM Upload */ = {
			isa = PBXShellScriptBuildPhase;
			name = "Crashlytics dSYM Upload";
			shellPath = /bin/sh;
			shellScript = "\"${BUILD_DIR%/Build/*}/SourcePackages/checkouts/firebase-ios-sdk/Crashlytics/run\"\n";
		};
		SH0002 /* Other Script */ = {
			isa = PBXShellScriptBuildPhase;
			name = "Other Script";
			shellPath = /bin/sh;
			shellScript = "echo ok\n";
		};
	};
}
"#;
        let patched = skip_macos_crashlytics_script_phases(pbx).expect("should neutralize Crashlytics phase");
        assert!(!patched.contains("Crashlytics/run"));
        assert!(patched.contains("echo ok"));
        let doc = match crate::dev::pbxproj::parse(&patched).expect("valid pbxproj") {
            plist::Value::Dictionary(d) => d,
            _ => panic!("expected dictionary"),
        };
        let parsed = crate::dev::pbxproj::Pbxproj { doc };
        let sh1 = parsed.object("SH0001").expect("SH0001 exists");
        assert!(crate::dev::pbxproj::str(sh1, "shellScript").unwrap().contains("skipping macOS-only Crashlytics"));
        // Idempotent on second pass.
        assert!(skip_macos_crashlytics_script_phases(&patched).is_none());
    }

    #[test]
    fn prunes_missing_watchos_companion_targets_only() {
        let pbx = r#"// !$*UTF8*$!
{
	archiveVersion = 1;
	objects = {
		APP001 /* App */ = {
			isa = PBXNativeTarget;
			productType = "com.apple.product-type.application";
			buildPhases = (
				PH0001 /* Sources */,
				CP0001 /* Embed Watch Content */,
			);
			dependencies = (
				DEP001 /* WatchApp */,
				DEP002 /* WidgetExt */,
			);
		};
		WCH001 /* WatchApp */ = {
			isa = PBXNativeTarget;
			productType = "com.apple.product-type.application.watchapp2";
		};
		WDG001 /* WidgetExt */ = {
			isa = PBXNativeTarget;
			productType = "com.apple.product-type.app-extension";
		};
		DEP001 /* WatchApp */ = {
			isa = PBXTargetDependency;
			target = WCH001;
		};
		DEP002 /* WidgetExt */ = {
			isa = PBXTargetDependency;
			target = WDG001;
		};
		CP0001 /* Embed Watch Content */ = {
			isa = PBXCopyFilesBuildPhase;
			name = "Embed Watch Content";
			dstPath = "$(CONTENTS_FOLDER_PATH)/Watch";
		};
	};
}
"#;
        let patched = skip_missing_watchos_targets(pbx).expect("should prune watchOS dependency and copy phase");
        assert!(!patched.contains("DEP001 /* WatchApp */,"));
        assert!(!patched.contains("CP0001 /* Embed Watch Content */,"));
        assert!(patched.contains("DEP002 /* WidgetExt */,"));
        assert!(patched.contains("PH0001 /* Sources */,"));
        let doc = match crate::dev::pbxproj::parse(&patched).expect("valid pbxproj") {
            plist::Value::Dictionary(d) => d,
            _ => panic!("expected dictionary"),
        };
        let parsed = crate::dev::pbxproj::Pbxproj { doc };
        let app = parsed.object("APP001").expect("APP001 exists");
        assert_eq!(app.get("dependencies").and_then(|v| v.as_array()).map(|a| a.len()), Some(1));
        assert_eq!(app.get("buildPhases").and_then(|v| v.as_array()).map(|a| a.len()), Some(1));
    }

    #[test]
    fn fill_sdk_settings_populates_identity_from_binary_plist_and_system_version() {
        let tmp = std::env::temp_dir().join(format!("x86sim-sdk-settings-plist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let sdk = tmp.join("iPhoneSimulator27.2.sdk");
        std::fs::create_dir_all(sdk.join("System/Library/CoreServices")).unwrap();

        let mut sdk_dict = plist::Dictionary::new();
        sdk_dict.insert("CanonicalName".into(), plist::Value::String("iphonesimulator27.2".into()));
        sdk_dict.insert("Version".into(), plist::Value::String("27.2".into()));
        plist::Value::Dictionary(sdk_dict).to_file_binary(sdk.join("SDKSettings.plist")).unwrap();

        let mut sys_dict = plist::Dictionary::new();
        sys_dict.insert("ProductBuildVersion".into(), plist::Value::String("24B8117".into()));
        sys_dict.insert("ProductVersion".into(), plist::Value::String("27.2".into()));
        plist::Value::Dictionary(sys_dict)
            .to_file_xml(sdk.join("System/Library/CoreServices/SystemVersion.plist"))
            .unwrap();

        let mut st: IndexMap<String, J> = IndexMap::new();
        st.insert("SDKROOT".into(), J::String(sdk.display().to_string()));
        st.insert("PLATFORM_NAME".into(), J::String("iphonesimulator".into()));
        st.insert("SDK_NAME".into(), J::String(String::new())); // empty string must be filled

        fill_sdk_settings(&mut st);

        let get = |k: &str| st.get(k).and_then(J::as_str);
        assert_eq!(get("SDK_DIR"), Some(sdk.to_str().unwrap()));
        assert_eq!(get("SDK_DIR_iphonesimulator"), Some(sdk.to_str().unwrap()));
        assert_eq!(get("SDK_DIR_iphonesimulator27_2"), Some(sdk.to_str().unwrap()));
        assert_eq!(get("SDK_NAME"), Some("iphonesimulator27.2"));
        assert_eq!(get("SDK_NAMES"), Some("iphonesimulator27.2"));
        assert_eq!(get("SDK_VERSION"), Some("27.2"));
        assert_eq!(get("SDK_VERSION_ACTUAL"), Some("270200"));
        assert_eq!(get("SDK_VERSION_MAJOR"), Some("270000"));
        assert_eq!(get("SDK_VERSION_MINOR"), Some("270200"));
        assert_eq!(get("SDK_PRODUCT_BUILD_VERSION"), Some("24B8117"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn fill_sdk_settings_falls_back_to_json_and_preserves_existing_overrides() {
        let tmp = std::env::temp_dir().join(format!("x86sim-sdk-settings-json-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let sdk = tmp.join("MacOSX10.15.sdk");
        std::fs::create_dir_all(&sdk).unwrap();
        std::fs::write(sdk.join("SDKSettings.json"), r#"{"CanonicalName":"macosx10.15","Version":"10.15.4"}"#).unwrap();

        let mut st: IndexMap<String, J> = IndexMap::new();
        st.insert("SDKROOT".into(), J::String(sdk.display().to_string()));
        st.insert("SDK_NAME".into(), J::String("custom-override".into()));

        fill_sdk_settings(&mut st);

        let get = |k: &str| st.get(k).and_then(J::as_str);
        assert_eq!(get("SDK_NAME"), Some("custom-override"));
        assert_eq!(get("SDK_NAMES"), Some("macosx10.15"));
        assert_eq!(get("SDK_DIR"), Some(sdk.to_str().unwrap()));
        assert_eq!(get("SDK_DIR_macosx"), Some(sdk.to_str().unwrap()));
        assert_eq!(get("SDK_DIR_macosx10_15"), Some(sdk.to_str().unwrap()));
        assert_eq!(get("SDK_VERSION"), Some("10.15"));
        assert_eq!(get("SDK_VERSION_ACTUAL"), Some("101504"));
        assert_eq!(get("SDK_VERSION_MAJOR"), Some("101500"));
        assert_eq!(get("SDK_VERSION_MINOR"), Some("1504"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn fill_sdk_settings_derives_from_sdk_directory_basename_without_manifest() {
        let mut st: IndexMap<String, J> = IndexMap::new();
        st.insert("SDKROOT".into(), J::String("/opt/sdks/iPhoneSimulator27.2.sdk".into()));

        fill_sdk_settings(&mut st);

        let get = |k: &str| st.get(k).and_then(J::as_str);
        assert_eq!(get("SDK_DIR"), Some("/opt/sdks/iPhoneSimulator27.2.sdk"));
        assert_eq!(get("SDK_NAME"), Some("iphonesimulator27.2"));
        assert_eq!(get("SDK_NAMES"), Some("iphonesimulator27.2"));
        assert_eq!(get("SDK_VERSION"), Some("27.2"));
        assert_eq!(get("SDK_VERSION_ACTUAL"), Some("270200"));
        assert_eq!(get("SDK_VERSION_MAJOR"), Some("270000"));
        assert_eq!(get("SDK_VERSION_MINOR"), Some("270200"));
    }

    #[cfg(unix)]
    #[test]
    fn parse_idle_timeout_secs_handles_default_override_disable_and_invalid() {
        assert_eq!(parse_idle_timeout_secs(None), Some(Duration::from_secs(DEFAULT_SWEETPAD_IDLE_TIMEOUT_SECS)));
        assert_eq!(parse_idle_timeout_secs(Some("")), Some(Duration::from_secs(DEFAULT_SWEETPAD_IDLE_TIMEOUT_SECS)));
        assert_eq!(parse_idle_timeout_secs(Some("0")), None);
        assert_eq!(parse_idle_timeout_secs(Some(" 45 ")), Some(Duration::from_secs(45)));
        assert_eq!(parse_idle_timeout_secs(Some("not-a-number")), Some(Duration::from_secs(DEFAULT_SWEETPAD_IDLE_TIMEOUT_SECS)));
    }

    #[cfg(unix)]
    #[test]
    fn drain_child_lines_streams_complete_and_unterminated_lines() {
        let (r, w) = std::io::pipe().unwrap();
        let mut child = {
            let mut c = Command::new("/bin/sh");
            c.args(["-c", "printf 'first\\nsecond\\ntrailing'"])
                .stdin(Stdio::null())
                .stdout(w.try_clone().unwrap())
                .stderr(w);
            c.spawn().unwrap()
        };
        let mut lines = Vec::new();
        let st = drain_child_lines(&mut child, r, None, Some(Duration::from_secs(5)), Duration::from_millis(100), |line| {
            lines.push(String::from_utf8_lossy(line).into_owned());
            Ok(())
        })
        .unwrap();
        assert!(st.success());
        assert_eq!(lines, vec!["first\n", "second\n", "trailing"]);
    }

    #[cfg(unix)]
    #[test]
    fn drain_child_lines_escapes_when_grandchild_holds_pipe_open() {
        use std::os::unix::process::CommandExt;

        struct PgidGuard(libc::pid_t);
        impl Drop for PgidGuard {
            fn drop(&mut self) {
                if self.0 > 1 {
                    unsafe {
                        libc::kill(-self.0, libc::SIGKILL);
                    }
                }
            }
        }

        let (r, w) = std::io::pipe().unwrap();
        let mut child = {
            let mut c = Command::new("/bin/sh");
            c.args(["-c", "(sleep 30) & printf '{\"event\":\"result\",\"ok\":true}\\n'; exit 0"])
                .stdin(Stdio::null())
                .stdout(w.try_clone().unwrap())
                .stderr(w)
                .process_group(0);
            c.spawn().unwrap()
        };
        let pgid = child.id() as libc::pid_t;
        let _cleanup = PgidGuard(pgid);
        let started = Instant::now();
        let mut lines = Vec::new();
        let st = drain_child_lines(&mut child, r, Some(pgid), Some(Duration::from_secs(10)), Duration::from_millis(150), |line| {
            lines.push(String::from_utf8_lossy(line).into_owned());
            Ok(())
        })
        .unwrap();
        assert!(st.success());
        assert_eq!(lines, vec!["{\"event\":\"result\",\"ok\":true}\n"]);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "expected prompt exit despite orphan pipe writer, took {:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn drain_child_lines_terminates_stalled_process_group_with_diagnostics() {
        use std::os::unix::process::CommandExt;

        let (r, w) = std::io::pipe().unwrap();
        let mut child = {
            let mut c = Command::new("/bin/sh");
            c.args(["-c", "sleep 30"])
                .stdin(Stdio::null())
                .stdout(w.try_clone().unwrap())
                .stderr(w)
                .process_group(0);
            c.spawn().unwrap()
        };
        let pgid = child.id() as libc::pid_t;
        let started = Instant::now();
        let err = drain_child_lines(&mut child, r, Some(pgid), Some(Duration::from_millis(350)), Duration::from_millis(100), |_| Ok(()))
            .expect_err("stalled child should trigger idle watchdog");
        let msg = err.to_string();
        assert!(msg.contains("350ms"), "unexpected error: {msg}");
        assert!(msg.contains("idle watchdog"), "unexpected error: {msg}");
        assert!(msg.contains("X86SIM_XCODEBUILD_IDLE_TIMEOUT_SECS"), "unexpected error: {msg}");
        #[cfg(target_os = "linux")]
        assert!(msg.contains("stalled processes:"), "expected /proc diagnostics in: {msg}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "watchdog took too long to terminate stalled group: {:?}",
            started.elapsed()
        );
        assert_ne!(unsafe { libc::kill(-pgid, 0) }, 0, "stalled process group {pgid} should no longer be alive");
    }

    #[cfg(unix)]
    #[test]
    fn drain_child_lines_enforces_idle_timeout_after_early_pipe_eof() {
        use std::os::unix::process::CommandExt;

        let (r, w) = std::io::pipe().unwrap();
        let mut child = {
            let mut c = Command::new("/bin/sh");
            // Close stdout/stderr immediately so the parent sees pipe EOF while the child hangs.
            c.args(["-c", "exec >/dev/null 2>&1; sleep 30"])
                .stdin(Stdio::null())
                .stdout(w.try_clone().unwrap())
                .stderr(w)
                .process_group(0);
            c.spawn().unwrap()
        };
        let pgid = child.id() as libc::pid_t;
        let started = Instant::now();
        let err = drain_child_lines(&mut child, r, Some(pgid), Some(Duration::from_millis(350)), Duration::from_millis(100), |_| Ok(()))
            .expect_err("child hanging after closing stdout/stderr must trigger idle watchdog");
        assert!(err.to_string().contains("idle watchdog"), "unexpected error: {err}");
        assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
        assert_ne!(unsafe { libc::kill(-pgid, 0) }, 0, "stalled process group {pgid} should no longer be alive");
    }

    #[cfg(unix)]
    #[test]
    fn run_captured_output_separates_stdout_and_stderr() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "printf '{\"ok\":true}\\n'; printf 'warn-line\\n' >&2"]);
        let (st, stdout, stderr) = run_captured_output(cmd, Some(Duration::from_secs(5))).unwrap();
        assert!(st.success());
        assert_eq!(String::from_utf8_lossy(&stdout), "{\"ok\":true}\n");
        assert_eq!(String::from_utf8_lossy(&stderr), "warn-line\n");
    }

    #[cfg(unix)]
    #[test]
    fn run_captured_output_counts_stderr_activity_and_escapes_orphan_stderr_writer() {
        // Stderr-only progress (common for `sweetpad -o json settings show`) must keep the idle watchdog alive:
        // total runtime (~750ms) exceeds idle_timeout (600ms), while each 250ms interval has 350ms CI slack.
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "printf 'step1\\n' >&2; sleep 0.25; printf 'step2\\n' >&2; sleep 0.25; printf 'step3\\n' >&2; sleep 0.25; printf '{\"ok\":true}\\n'",
        ]);
        let (st, stdout, stderr) = run_captured_output(cmd, Some(Duration::from_millis(600))).unwrap();
        assert!(st.success());
        assert_eq!(String::from_utf8_lossy(&stdout), "{\"ok\":true}\n");
        assert!(String::from_utf8_lossy(&stderr).contains("step3"));

        // An orphan grandchild holding BOTH stdout and stderr open must still escape promptly after child exit.
        let started = Instant::now();
        let mut cmd2 = Command::new("/bin/sh");
        cmd2.args(["-c", "(sleep 4) & printf 'out\\n'; printf 'err\\n' >&2; exit 0"]);
        let (st2, stdout2, stderr2) = run_captured_output(cmd2, Some(Duration::from_secs(5))).unwrap();
        assert!(st2.success());
        assert_eq!(String::from_utf8_lossy(&stdout2), "out\n");
        assert_eq!(String::from_utf8_lossy(&stderr2), "err\n");
        assert!(started.elapsed() < Duration::from_secs(2), "took {:?}", started.elapsed());
    }

    #[cfg(unix)]
    #[test]
    fn signal_guard_generations_do_not_leak_across_overlapping_guards_or_mcp_cancel() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        // Overlapping guards (tested via isolated SignalGenTracker so parallel cargo tests never interfere):
        // a signal delivered while g1+g2 are active is seen by both, NOT inherited as stale by a fresh guard
        // g3 installed before g2 drops (darwinkit#113).
        let tracker = SignalGenTracker::new();
        let g1_gen = tracker.generation();
        let g2_gen = tracker.generation();
        assert_eq!(tracker.caught_since(g1_gen), None);
        assert_eq!(tracker.caught_since(g2_gen), None);
        tracker.record(libc::SIGTERM);
        assert_eq!(tracker.caught_since(g1_gen), Some(libc::SIGTERM));
        assert_eq!(tracker.caught_since(g2_gen), Some(libc::SIGTERM));
        let g3_gen = tracker.generation();
        assert_eq!(tracker.caught_since(g3_gen), None, "fresh guard must not inherit prior signal generation");
        assert_eq!(tracker.caught_since(g2_gen), Some(libc::SIGTERM));

        // Inside MCP (`cancel::current().is_some()`), drain_child_lines must NOT install SignalGuard
        // and must abort promptly when the cancel token flips (darwinkit#113).
        let flag = Arc::new(AtomicBool::new(false));
        crate::cancel::set(Some(flag.clone()));
        let f2 = flag.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            f2.store(true, Ordering::Relaxed);
        });
        let (r, w) = std::io::pipe().unwrap();
        let mut child = {
            use std::os::unix::process::CommandExt;
            let mut c = Command::new("/bin/sh");
            c.args(["-c", "sleep 30"])
                .stdin(Stdio::null())
                .stdout(w.try_clone().unwrap())
                .stderr(w)
                .process_group(0);
            c.spawn().unwrap()
        };
        let pgid = child.id() as libc::pid_t;
        let err = drain_child_lines(&mut child, r, Some(pgid), Some(Duration::from_secs(10)), Duration::from_millis(100), |_| Ok(()))
            .expect_err("MCP cancellation must abort drain_child_lines");
        crate::cancel::set(None);
        assert!(err.to_string().contains("cancelled"), "unexpected error: {err}");
        assert!(signal_interrupt(&err).is_none());
        assert_ne!(unsafe { libc::kill(-pgid, 0) }, 0, "cancelled process group {pgid} must be terminated");
    }

    #[cfg(unix)]
    #[test]
    fn drain_child_lines_escapes_chatty_orphan_grandchild_at_max_post_exit_grace() {
        use std::os::unix::process::CommandExt;

        struct PgidGuard(libc::pid_t);
        impl Drop for PgidGuard {
            fn drop(&mut self) {
                if self.0 > 1 {
                    unsafe {
                        libc::kill(-self.0, libc::SIGKILL);
                    }
                }
            }
        }

        let (r, w) = std::io::pipe().unwrap();
        let mut child = {
            let mut c = Command::new("/bin/sh");
            // Grandchild emits continuously while direct child exits immediately.
            c.args(["-c", "(while true; do printf 'spam\\n'; sleep 0.02; done) & printf 'main-done\\n'; exit 0"])
                .stdin(Stdio::null())
                .stdout(w.try_clone().unwrap())
                .stderr(w)
                .process_group(0);
            c.spawn().unwrap()
        };
        let pgid = child.id() as libc::pid_t;
        let _cleanup = PgidGuard(pgid);
        let started = Instant::now();
        let mut saw_main = false;
        let st = drain_child_lines(&mut child, r, Some(pgid), Some(Duration::from_secs(10)), Duration::from_millis(80), |line| {
            if line == b"main-done\n" {
                saw_main = true;
            }
            Ok(())
        })
        .unwrap();
        assert!(st.success());
        assert!(saw_main);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "chatty orphan must escape at 8x grace cap, took {:?}",
            started.elapsed()
        );
    }
}
