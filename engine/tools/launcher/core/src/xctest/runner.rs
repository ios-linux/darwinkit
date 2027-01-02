//! The test processes in the device, as Xcode runs them: logic tests in Xcode's xctest agent (simctl spawn), hosted
//! tests in their app with libXCTestBundleInject inserted, UI tests' runner with the app under test, each with its
//! XCTestConfiguration and, by default, an IDE session with testmanagerd (host/ideagent). Their output is followed
//! (XCTest's log, Swift Testing's events), a crashed or hung process relaunched with the tests left, repetitions in new
//! processes, parallel workers (logic tests at once, IDE-driven; hosted and UI ones on clones of the device).
use super::args::Args;
use super::config::{self, Config, Scheme};
use super::model::*;
use super::parser::{self, Ev, Parser, SwtRuns};
use super::report::{self, Console};
use super::symbols::{self, Llvm};
use super::targets::Spec;
use super::{dv, file_name, safe_name, undv, Platform, DV};
use anyhow::{anyhow, bail, Result};
use regex_lite::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// (file, line) of an issue of -[class name] recorded with no location (expected or not): where it was thrown
type Locate<'a> = dyn Fn(&str, &str, bool) -> Option<(String, i64)> + 'a;

/// a test process alive but silent this long after its launch is stuck (x86sim test's own limit)
fn start_silence() -> f64 {
    std::env::var("X86SIM_TEST_START_SILENCE").ok().and_then(|v| v.parse().ok()).unwrap_or(300.0)
}

/// s after XCTest's top suite ended with no Swift Testing run (an app that stays up) / after Swift Testing's runs ended
const DONE_GRACE: f64 = 20.0;
const RUN_END_GRACE: f64 = 2.0;

/// The device did not answer a request (its message): the target's run stops, what it finished is kept
#[derive(Debug)]
struct NoAnswer(String);

impl std::fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NoAnswer {}

/// A test process's output without XCTest's IDE marks (XCTestOutputBarrier: Xcode takes them out)
struct Unmarked<W: std::io::Write> {
    f: W,
    keep: Vec<u8>,
}

const MARK: &[u8] = b"XCTestOutputBarrier";

impl<W: std::io::Write> Unmarked<W> {
    fn write(&mut self, b: &[u8]) {
        let mut d = std::mem::take(&mut self.keep);
        d.extend_from_slice(b);
        let mut out = Vec::with_capacity(d.len());
        let mut i = 0;
        while i < d.len() {
            if d[i..].starts_with(MARK) {
                i += MARK.len();
            } else {
                out.push(d[i]);
                i += 1;
            }
        }
        let k = (1..=out.len().min(MARK.len() - 1)).rev().find(|n| MARK.starts_with(&out[out.len() - n..])).unwrap_or(0);
        self.keep = out.split_off(out.len() - k);
        let _ = self.f.write_all(&out);
    }

    fn finish(&mut self) {
        let _ = self.f.write_all(&std::mem::take(&mut self.keep));
    }
}

/// UI tests' screen recordings, as Xcode makes them (each test case's screen from the device's frame ring; kept when
/// its lifetime says so)
struct Recorder {
    ring: PathBuf,
    folder: PathBuf,
    /// the recording going on: its stop flag, its thread, its test, its file
    cur: Option<(Arc<AtomicBool>, std::thread::JoinHandle<()>, TestKey, PathBuf)>,
    done: Vec<(TestKey, PathBuf)>,
}

/// (class, name) of a test
type TestKey = (String, String);

impl Recorder {
    fn start(&mut self, key: TestKey) {
        self.stop();
        let path = self.folder.join(format!("{}.mp4", self.done.len()));
        let (stop, ring, out) = (Arc::new(AtomicBool::new(false)), self.ring.clone(), path.clone());
        let s2 = stop.clone();
        let h = std::thread::spawn(move || {
            let o = crate::simctl::Record { fps: 30, ..Default::default() };
            let _ = crate::simctl::record(&ring, &out, &o, &|| s2.load(Relaxed), &mut |_| {});
        });
        self.cur = Some((stop, h, key, path));
    }

    fn stop(&mut self) {
        let Some((stop, h, key, path)) = self.cur.take() else { return };
        stop.store(true, Relaxed); // (the recording finishes its mp4)
        let _ = h.join();
        if path.metadata().is_ok_and(|m| m.len() > 0) {
            self.done.push((key, path));
        }
    }

    /// The recordings to keep moved into attachments/<Class>.<test>/ and listed on their tests
    fn keep(&mut self, base: &Path, lifetime: &str, tests: &mut [Test]) {
        self.stop();
        for (key, mp4) in std::mem::take(&mut self.done) {
            let Some(t) = tests.iter_mut().find(|t| t.class == key.0 && t.name == key.1) else { continue };
            if !(lifetime == "keepAlways" || (lifetime != "keepNever" && t.result == "failed")) {
                continue;
            }
            let dst = base.join(format!("{}.{}", t.short_class(), t.name)).join("Screen_Recording.mp4");
            let _ = std::fs::create_dir_all(dst.parent().unwrap());
            if super::move_file(&mp4, &dst).is_ok() {
                t.attachments.push(Attachment {
                    name: Some("Screen Recording".into()),
                    path: dst.display().to_string(),
                    kind: Some("public.mpeg-4".into()),
                    from: Some("x86sim".into()),
                    ..Default::default()
                });
            }
        }
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

type Job = Arc<Mutex<(Option<PathBuf>, bool)>>;
/// a capture to take: its options, the test's output so far, its job, its folder's name
type Queued = (crate::capture::BundleOpts, Option<PathBuf>, Job, String);

/// --capture-on-failure DIR (x86Sim's own, never in the result bundle or results.json): the device's last seconds of
/// screen kept while the tests run (core capture.rs); each failed XCTest test gets a capture bundle in
/// DIR/<Class>.<test>/, taken in a thread from its first failure line (a UI test's app is still on screen then); a test
/// that does not end failed has its bundle removed
struct Captures {
    dir: PathBuf,
    inst: crate::instance::Instance,
    keeper: bool,
    /// test -> its job: (taken dir, discarded)
    started: HashMap<TestKey, Job>,
    queue: Arc<Mutex<Vec<Queued>>>,
    taken: Arc<Mutex<Vec<PathBuf>>>,
    thread: Option<std::thread::JoinHandle<()>>,
    app: Option<String>,
    n: usize,
}

impl Captures {
    fn new(dir: &str, dev: &Path, phone: &str) -> Option<Captures> {
        let dir = std::path::absolute(dir).ok()?;
        let _ = std::fs::create_dir_all(&dir);
        let mut inst = crate::instance::load(dev);
        inst.name = phone.into();
        let keeper = match crate::capture::ring_start(&inst, crate::capture::DEFAULT_SECS, crate::capture::DEFAULT_FPS, Some(std::process::id()), crate::capture::DEFAULT_LIFE) {
            Ok(v) => v.started,
            Err(e) => {
                eprintln!("x86sim test: no video in failure captures: {e:#}");
                false
            }
        };
        Some(Captures { dir, inst, keeper, started: HashMap::new(), queue: Default::default(), taken: Default::default(), thread: None, app: None, n: 0 })
    }

    fn ended(&mut self, t: &Test, log: &Path) {
        let key = (t.class.clone(), t.name.clone());
        let job = self.started.remove(&key);
        if t.result == "failed" {
            if job.is_none() {
                self.failed(t, log);
                self.started.remove(&key);
            }
            return;
        }
        if let Some(j) = job {
            let mut j = j.lock().unwrap();
            j.1 = true; // (discarded: removed when taken, or not taken)
            if let Some(d) = j.0.take() {
                let _ = std::fs::remove_dir_all(&d);
                self.taken.lock().unwrap().retain(|x| *x != d);
            }
        }
    }

    fn failed(&mut self, t: &Test, log: &Path) {
        let key = (t.class.clone(), t.name.clone());
        if self.started.contains_key(&key) {
            return;
        }
        let note = t.failures.iter().map(|f| format!("{}:{}: {}", f.file.as_deref().unwrap_or("<unknown>"), f.line.unwrap_or(0), f.message)).collect::<Vec<_>>().join("\n");
        // the test's output so far (the file grows on)
        let snap = log
            .exists()
            .then(|| {
                self.n += 1;
                let p = self.dir.join(format!(".log-{}-{}", self.n, std::process::id())).join("test.log");
                (std::fs::create_dir_all(p.parent().unwrap()).is_ok() && std::fs::copy(log, &p).is_ok()).then_some(p)
            })
            .flatten();
        let o = crate::capture::BundleOpts {
            app: self.app.clone(),
            label: Some(format!("-[{} {}]", t.class, t.name)),
            note: Some(if note.is_empty() { "failed".into() } else { note }),
            attach: snap.iter().cloned().collect(),
            ..Default::default()
        };
        let job: Job = Arc::new(Mutex::new((None, false)));
        self.started.insert(key, job.clone());
        self.queue.lock().unwrap().push((o, snap, job, format!("{}.{}", t.short_class(), t.name)));
        if self.thread.as_ref().is_none_or(|h| h.is_finished()) {
            let (q, taken, inst, dir) = (self.queue.clone(), self.taken.clone(), self.inst.clone(), self.dir.clone());
            self.thread = Some(std::thread::spawn(move || loop {
                let next = {
                    let mut q = q.lock().unwrap();
                    (!q.is_empty()).then(|| q.remove(0))
                };
                let Some((o, log, job, base)) = next else { return };
                let rm_log = || {
                    if let Some(l) = &log {
                        let _ = std::fs::remove_dir_all(l.parent().unwrap());
                    }
                };
                if job.lock().unwrap().1 {
                    rm_log();
                    continue;
                }
                // (a name taken: by another device's capture of it, or a repetition)
                let base = safe_name(&base);
                let mut d = dir.join(&base);
                for k in 1..100 {
                    if std::fs::create_dir(&d).is_ok() {
                        break;
                    }
                    d = dir.join(format!("{base}-{}{}", safe_name(&inst.name), if k > 1 { format!("-{k}") } else { String::new() }));
                }
                if let Err(e) = crate::capture::bundle(&inst, &d, &o) {
                    eprintln!("x86sim test: capture of {} failed: {e:#}", o.label.as_deref().unwrap_or(""));
                }
                rm_log();
                let mut j = job.lock().unwrap();
                if j.1 {
                    let _ = std::fs::remove_dir_all(&d); // (the test passed after all while it was taken)
                } else {
                    j.0 = Some(d.clone());
                    taken.lock().unwrap().push(d);
                }
            }));
        }
    }

    /// Waits for the captures still being taken (bounded), writes the index, stops the keeper it started
    fn finish(&mut self) {
        if let Some(h) = self.thread.take() {
            let end = Instant::now() + Duration::from_secs(60 + 60 * self.queue.lock().unwrap().len() as u64);
            while !h.is_finished() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(200));
            }
        }
        let n = self.taken.lock().unwrap().len();
        if n > 0 {
            let _ = crate::capture::index(&self.dir);
            eprintln!("x86sim test: {n} failure capture{}: {}", if n == 1 { "" } else { "s" }, self.dir.join("index.html").display());
        }
        if self.keeper {
            let _ = crate::capture::ring_stop(&self.inst);
        }
    }
}

/// IDE mode, UI tests: the apps XCUIApplication has the IDE launch and terminate (host/ideagent's requests
/// <dir>/<kind>-<n>.json, answered in <kind>-<n>.done: the app's pid, the launch's token, 0 if it failed)
struct IdeLaunches {
    stop: Arc<AtomicBool>,
    launches: Arc<Mutex<Vec<IdeLaunch>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl IdeLaunches {
    fn start(dev: PathBuf, dir: PathBuf, log: PathBuf) -> IdeLaunches {
        let (stop, launches) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(vec![])));
        let (s2, l2) = (stop.clone(), launches.clone());
        let thread = std::thread::spawn(move || {
            let d = crate::simctl::Dev::new(&dev);
            let data = dev.join("data");
            let note = |s: String| {
                use std::io::Write;
                if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&log) {
                    let _ = writeln!(f, "{s}");
                }
            };
            let mut apps: HashMap<i64, String> = HashMap::new();
            let mut done = std::collections::HashSet::new();
            let launch = |req: &Value, base: &Path, url: Option<&str>, apps: &mut HashMap<i64, String>| -> i64 {
                let bid = req["bundleID"].as_str().unwrap_or("").to_string();
                let args: Vec<String> = req["arguments"].as_array().into_iter().flatten().map(super::py_str).collect();
                let env: Env = req["environment"].as_object().into_iter().flatten().map(|(k, v)| (k.clone(), super::py_str(v))).collect();
                let t0 = super::now();
                let out = base.with_extension("out").strip_prefix(&data).map(|p| p.display().to_string()).unwrap_or_default();
                let mut kw = json!({"bundle": bid, "env": env, "args": args, "stdout": out, "stderr": out});
                match url {
                    Some(u) => kw["url"] = u.into(),
                    None => kw["terminate"] = true.into(),
                }
                let r = crate::simctl::request(&d, "launch", kw, 50).unwrap_or_else(|e| json!({"ok": false, "error": e.to_string()}));
                let pid = if r["ok"] == true { r["pid"].as_i64().unwrap_or(0) } else { 0 };
                note(format!("launch {bid}{}: {r}", url.map(|u| format!(" with {u}")).unwrap_or_default()));
                if pid > 0 {
                    apps.insert(pid, bid.clone());
                    l2.lock().unwrap().push(IdeLaunch { bid: Some(bid), pid, args, env, time: t0, shown_env: None });
                }
                pid
            };
            while !s2.load(Relaxed) {
                let mut names: Vec<String> =
                    std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".json") && !done.contains(n)).collect();
                names.sort();
                for n in names {
                    done.insert(n.clone());
                    let base = dir.join(n.trim_end_matches(".json"));
                    let req: Value = std::fs::read(base.with_extension("json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(json!({}));
                    let ans = if n.starts_with("launch-") {
                        launch(&req, &base, None, &mut apps)
                    } else if n.starts_with("openurl-") {
                        // XCUIApplication.open(_:) on an app the IDE manages: launched again (a running copy ended first)
                        // with the URL in the launch, as Xcode 27.2 does it
                        match (req["bundleID"].as_str(), req["url"].as_str()) {
                            (Some(b), Some(u)) => {
                                if let Ok(r) = crate::simctl::request(&d, "terminate", json!({"bundle": b}), 30) {
                                    if r["ok"] == true {
                                        note(format!("terminate {b}: {r}"));
                                    }
                                }
                                launch(&req, &base, Some(u), &mut apps)
                            }
                            _ => {
                                note(format!("{n}: openurl: no bundle id or URL"));
                                0
                            }
                        }
                    } else {
                        match req["token"].as_f64().and_then(|t| apps.get(&(t as i64)).cloned()) {
                            Some(b) => {
                                let r = crate::simctl::request(&d, "terminate", json!({"bundle": b}), 30).unwrap_or_default();
                                note(format!("terminate {b}: {r}"));
                                (r["ok"] == true) as i64
                            }
                            None => 0,
                        }
                    };
                    let tmp = base.with_extension("done.tmp");
                    let _ = std::fs::write(&tmp, ans.to_string());
                    let _ = std::fs::rename(&tmp, base.with_extension("done"));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        IdeLaunches { stop, launches, thread: Some(thread) }
    }

    fn finish(mut self) -> Vec<IdeLaunch> {
        self.stop.store(true, Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        std::mem::take(&mut *self.launches.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

impl Drop for IdeLaunches {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// An IDE session with the device's testmanagerd (host/ideagent)
struct Ide {
    uuid: String,
    events: PathBuf,
    pidfile: PathBuf,
    log: PathBuf,
    launch_dir: PathBuf,
    pid: Option<i64>,
}

/// Atomically publishes the test runner's Darwin PID for `ideagent`'s `--pidfile` poller so `ideagent`
/// can never read a truncated prefix mid-write (darwinkit#110).
fn write_pidfile(path: &Path, pid: i64) -> Result<()> {
    let tmp = path.with_extension("pid.tmp");
    std::fs::write(&tmp, format!("{pid}\n"))?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Returns up to the last `max_lines` non-empty trimmed lines of `path`, joined by ` | `, for compact CI diagnostics.
fn tail_nonempty_lines(path: &Path, max_lines: usize) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if lines.is_empty() {
        return None;
    }
    if lines.len() > max_lines {
        lines = lines.split_off(lines.len() - max_lines);
    }
    Some(lines.join(" | "))
}

/// Returns true when `text` contains any non-empty line beyond known benign shim/dyld startup banners
/// (so `simshim: XCTest records to ...` does not mask a silent pre-connection exit, while any real
/// `arm64host: signal ...`, `dyld:`, `NSException`, or XCTest output counts as substantive, darwinkit#110).
fn has_substantive_runner_log(text: &str) -> bool {
    text.lines().map(str::trim).filter(|l| !l.is_empty()).any(|l| {
        !(l.starts_with("simshim: XCTest records to ")
            || l.starts_with("simshim: direct vkmtl ")
            || l == "DYLD_SHARED_REGION=avoid not supported for simulator")
    })
}

#[derive(Debug, Clone, Default)]
struct PreConnectDiag {
    has_exit_code: bool,
    has_abort_reason: bool,
    has_substantive_log: bool,
    launchd_how: Option<String>,
    ide_exited: bool,
}

/// Returns true only when an IDE-attached UI/hosted test runner ended before establishing connection
/// with zero substantive output, zero explicit exit code, and zero in-process abort/crash signature —
/// the transient cold-boot `runningboardd`/`testmanagerd` handshake drop (darwinkit#110). Never retries
/// explicit `exit(N)` failures, fatal crash signals (`SIGSEGV`/`SIGABRT`/etc.), dyld/translator aborts,
/// substantive output, logic tests, or more than once.
fn should_retry_pre_connect_failure(kind: &str, prior_retries: usize, has_ide_session: bool, diag: &PreConnectDiag) -> bool {
    if prior_retries >= 1 || !has_ide_session || kind == "logic" {
        return false;
    }
    if diag.has_exit_code || diag.has_abort_reason || diag.has_substantive_log {
        return false;
    }
    diag.ide_exited
        || diag
            .launchd_how
            .as_deref()
            .is_none_or(|h| h.contains("SIGKILL") || h.contains("SIGTERM"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdeAuthState {
    Pending,
    Authorized,
    Failed,
}

fn parse_ide_auth_state(log_text: &str) -> IdeAuthState {
    // Line-anchored `authorized <pid>` avoids false matches on `"not authorized "` or `"unauthorized "` errors (darwinkit#115).
    let explicit_ok = log_text.lines().any(|l| {
        l.trim()
            .strip_prefix("authorized ")
            .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
    });
    if explicit_ok {
        return IdeAuthState::Authorized;
    }
    if log_text.contains("authorize failed for pid ")
        || log_text.contains("pidfile timed out")
        || log_text.contains("control connection closed before ")
        || log_text.contains("control connection closed during authorize")
    {
        return IdeAuthState::Failed;
    }
    // Backward compatibility with pre-rebuild ideagent binaries that emit only `authorize -> <value>`
    // (never treat empty, `0`, failed, or timed-out attempt lines as success).
    let legacy_ok = log_text.lines().any(|l| {
        let Some(rest) = l.trim().strip_prefix("authorize -> ").map(str::trim) else {
            return false;
        };
        !rest.is_empty()
            && !rest.starts_with('0')
            && !rest.contains("Error")
            && !rest.contains("(null)")
            && !rest.contains("timed out")
    });
    if legacy_ok {
        IdeAuthState::Authorized
    } else {
        IdeAuthState::Pending
    }
}

/// Waits briefly after writing `ide.pidfile` for `ideagent` to confirm `_IDE_authorizeTestSessionWithProcessID:`,
/// returning early as soon as authorization succeeds/fails, `ideagent` exits, or the runner disappears.
/// Throttles `/proc` `alive()` scans to every 500 ms while polling `ide.log` every 50 ms.
fn wait_ide_authorized(ide: &Ide, alive: &dyn Fn() -> Result<bool>, max_wait: Duration) -> bool {
    let exitf = ide.log.with_extension("log.exit");
    let end = Instant::now() + max_wait;
    let mut last_alive = Instant::now() - Duration::from_secs(1);
    while Instant::now() < end {
        if let Ok(txt) = std::fs::read_to_string(&ide.log) {
            match parse_ide_auth_state(&txt) {
                IdeAuthState::Authorized => return !exitf.exists(),
                IdeAuthState::Failed => return false,
                IdeAuthState::Pending => {}
            }
        }
        if exitf.exists() {
            return false;
        }
        if last_alive.elapsed() >= Duration::from_millis(500) {
            last_alive = Instant::now();
            if !alive().unwrap_or(true) {
                return false;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    !exitf.exists()
}

/// Canonical OverlayFS data mount path shared with the device clone runtime (Seam C).
pub const CANONICAL_DEVICE_DATA_MOUNT: &str = "/var/x86sim/device/data";

/// Canonical userns fallback OverlayFS data mount path shared with M3 `boot::overlay` (Seam C).
pub const CANONICAL_DATA_MOUNT_USERNS_FALLBACK: &str = "/opt/x86sim/device/data";

/// Simulator daemons whose in-memory caches must be flushed on per-class state reset (aligned with
/// M3 `boot::overlay::LIVE_DAEMONS_NEEDING_FLUSH`).
pub const LIVE_DAEMONS_NEEDING_FLUSH: &[&str] = &[
    "cfprefsd",
    "securityd",
    "lsd",
    "containermanagerd",
];

/// On-disk metadata persisted by M3 `boot::overlay` at `<dev>/overlay/meta.json` (Seam C).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OverlayMeta {
    pub lowerdir: PathBuf,
    pub upperdir: PathBuf,
    pub workdir: PathBuf,
    pub merged: PathBuf,
    #[serde(default)]
    pub host_data: Option<PathBuf>,
    #[serde(default)]
    pub canonical_mount: Option<PathBuf>,
    #[serde(default)]
    pub userxattr: bool,
    #[serde(default)]
    pub created_at_epoch: u64,
}

/// System preference domains preserved during per-class resets so SpringBoard/UIKit/Accessibility
/// remain healthy across test classes.
const PRESERVED_SYSTEM_PREFS: [&str; 5] = [
    ".GlobalPreferences.plist",
    "com.apple.SpringBoard.plist",
    "com.apple.UIKit.plist",
    "com.apple.Accessibility.plist",
    "com.apple.Preferences.plist",
];

/// Configuration for per-class OverlayFS state reset and daemon cache flush (Seam C).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClassResetConfig {
    /// Device mutable data directory on the host (`<dev>/data`) or canonical mount target.
    pub data_root: PathBuf,
    /// Canonical in-namespace mount target (`/var/x86sim/device/data` or userns fallback `/opt/x86sim/device/data`).
    pub canonical_mount: PathBuf,
    /// Read-only M3 golden clone OverlayFS lowerdir (NEVER mutated by per-class reset!).
    pub overlay_lower: Option<PathBuf>,
    /// Isolated writable per-class OverlayFS upperdir (cleared & recreated ONLY when unmounted).
    pub overlay_upper: Option<PathBuf>,
    /// Isolated writable per-class OverlayFS workdir (cleared & recreated ONLY when unmounted).
    pub overlay_work: Option<PathBuf>,
    /// Active OverlayFS merged mountpoint (`meta.json` `merged` or `canonical_mount`).
    pub overlay_merged: Option<PathBuf>,
    /// Whether the OverlayFS mount uses `userxattr` (unprivileged userns mode).
    pub overlay_userxattr: bool,
    /// Whether `reset_between_classes` may attempt to unmount an active OverlayFS mount before
    /// wiping `upperdir`/`workdir`. Defaults to `false` so live booted SpringBoard mounts are
    /// scrubbed safely through `merged` instead of corrupting mounted OverlayFS inodes.
    pub unmount_for_full_reset: bool,
    pub flush_cfprefsd: bool,
    pub flush_keychain: bool,
    pub flush_lsd: bool,
    pub flush_containermanagerd: bool,
    pub preserve_system_prefs: bool,
}

impl ClassResetConfig {
    fn default_canonical_mount() -> PathBuf {
        if Path::new(CANONICAL_DEVICE_DATA_MOUNT).is_dir() {
            PathBuf::from(CANONICAL_DEVICE_DATA_MOUNT)
        } else if Path::new(CANONICAL_DATA_MOUNT_USERNS_FALLBACK).is_dir() {
            PathBuf::from(CANONICAL_DATA_MOUNT_USERNS_FALLBACK)
        } else {
            PathBuf::from(CANONICAL_DEVICE_DATA_MOUNT)
        }
    }

    /// Derives a safe [`ClassResetConfig`] for a simulator device directory aligned with M3
    /// `boot::overlay`: reads `<dev>/overlay/meta.json` when present (supporting external golden
    /// `lowerdir`, optional `host_data`, nullable `canonical_mount`, and `/opt/x86sim/device/data`
    /// userns fallback) and falls back cleanly to legacy `<dev>/overlay/{lower,class-upper,class-work}` layouts.
    pub fn for_device(dev: &Path) -> Self {
        let data_root = dev.join("data");
        let meta_path = dev.join("overlay/meta.json");
        if let Ok(raw) = std::fs::read_to_string(&meta_path) {
            if let Ok(meta) = serde_json::from_str::<OverlayMeta>(&raw) {
                return Self {
                    data_root: meta.host_data.unwrap_or(data_root),
                    canonical_mount: meta.canonical_mount.unwrap_or_else(Self::default_canonical_mount),
                    overlay_lower: Some(meta.lowerdir),
                    overlay_upper: Some(meta.upperdir),
                    overlay_work: Some(meta.workdir),
                    overlay_merged: Some(meta.merged),
                    overlay_userxattr: meta.userxattr,
                    unmount_for_full_reset: false,
                    flush_cfprefsd: true,
                    flush_keychain: true,
                    flush_lsd: true,
                    flush_containermanagerd: true,
                    preserve_system_prefs: true,
                };
            }
        }
        let lower = dev.join("overlay/lower");
        let upper = dev.join("overlay/class-upper");
        let work = dev.join("overlay/class-work");
        let has_class_overlay = lower.is_dir() && upper.is_dir() && work.is_dir();
        let canonical_mount = Self::default_canonical_mount();
        Self {
            data_root,
            canonical_mount,
            overlay_lower: has_class_overlay.then_some(lower),
            overlay_upper: has_class_overlay.then_some(upper),
            overlay_work: has_class_overlay.then_some(work),
            overlay_merged: None,
            overlay_userxattr: false,
            unmount_for_full_reset: false,
            flush_cfprefsd: true,
            flush_keychain: true,
            flush_lsd: true,
            flush_containermanagerd: true,
            preserve_system_prefs: true,
        }
    }
}

/// Summary of actions performed by [`reset_between_classes`].
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClassResetReport {
    pub mode: String,
    pub overlay_unmounted: bool,
    pub overlay_remounted: bool,
    pub flushed_daemons: Vec<String>,
    pub cfprefsd_flushed: bool,
    pub keychain_flushed: bool,
    pub lsd_flushed: bool,
    pub containermanagerd_flushed: bool,
    pub removed_files: usize,
    pub removed_dirs: usize,
}

/// Platform hooks for daemon cache flushing (`cfprefsd`, `securityd`, `lsd`, `containermanagerd`)
/// and safe OverlayFS unmount/remount checks (Seam C).
pub trait ClassResetDriver {
    fn flush_daemon(&self, daemon: &str) -> Result<bool>;
    fn is_mounted(&self, target: &Path) -> bool;
    fn unmount_overlay(&self, target: &Path) -> Result<bool>;
    fn remount_overlay(
        &self,
        lower: &Path,
        upper: &Path,
        work: &Path,
        target: &Path,
        userxattr: bool,
    ) -> Result<bool>;
}

/// Checks `/proc/self/mountinfo` text to determine whether `target` is currently an active
/// `overlay` mount (matching M3 `boot::overlay::is_mounted_in_mountinfo`).
pub fn is_overlay_mounted_in_mountinfo(mountinfo: &str, target: &Path) -> bool {
    let want = target.to_string_lossy();
    let want = want.trim_end_matches('/');
    let want = if want.is_empty() { "/" } else { want };
    for line in mountinfo.lines() {
        let Some((left, right)) = line.split_once(" - ") else { continue };
        let Some(mp) = left.split(' ').nth(4) else { continue };
        let unescaped = mp
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\134", "\\");
        let norm = unescaped.trim_end_matches('/');
        let norm = if norm.is_empty() { "/" } else { norm };
        if norm != want {
            continue;
        }
        if right.split(' ').next() == Some("overlay") {
            return true;
        }
    }
    false
}

/// Maps short simulator daemon names from [`LIVE_DAEMONS_NEEDING_FLUSH`] to launchd `system/` job labels.
fn launchd_labels_for_daemon(daemon: &str) -> &'static [&'static str] {
    match daemon {
        "cfprefsd" | "com.apple.cfprefsd.xpc.agent" => {
            &["com.apple.cfprefsd.xpc.agent", "com.apple.cfprefsd.xpc.daemon"]
        }
        "securityd" | "com.apple.securityd" => &["com.apple.securityd"],
        "lsd" | "com.apple.lsd" => &["com.apple.lsd"],
        "containermanagerd" | "com.apple.containermanagerd" => {
            &["com.apple.containermanagerd", "com.apple.containermanagerd_system"]
        }
        _ => &[],
    }
}

/// Live simulator driver that kickstarts `cfprefsd`/`securityd`/`lsd`/`containermanagerd` via
/// `launchctl kickstart -k system/<label>` and verifies both live-simulator state (protecting
/// Darling's child userns OverlayFS invisible in host `/proc/self/mountinfo`) and mountinfo state.
struct LiveClassResetDriver<'a> {
    dev: &'a Path,
    rtroot: &'a Path,
    d: &'a crate::simctl::Dev,
    data: &'a Path,
    work: &'a Path,
}

impl LiveClassResetDriver<'_> {
    fn simulator_active(&self) -> bool {
        crate::devlife::running(self.dev) || crate::boot::booting(self.dev) || self.d.running()
    }
}

impl ClassResetDriver for LiveClassResetDriver<'_> {
    fn flush_daemon(&self, daemon: &str) -> Result<bool> {
        let lc = self.rtroot.join("bin/launchctl");
        if !lc.is_file() {
            return Ok(false);
        }
        let labels = launchd_labels_for_daemon(daemon);
        let fallback_owned;
        let candidates: Vec<&str> = if !labels.is_empty() {
            labels.to_vec()
        } else {
            fallback_owned = daemon.to_string();
            vec![fallback_owned.as_str()]
        };
        let _ = std::fs::create_dir_all(self.work);
        let mut flushed = false;
        let mut last_err: Option<anyhow::Error> = None;
        for (idx, label) in candidates.iter().enumerate() {
            let out = self.work.join(format!(
                "class-reset-flush-{}-{idx}-{}.txt",
                safe_name(daemon),
                crate::simctl::rand_hex(6)
            ));
            let resp = crate::simctl::request(
                self.d,
                "spawn",
                json!({
                    "path": dv(&lc),
                    "args": ["kickstart", "-k", format!("system/{label}")],
                    "env": {},
                    "stdout": rel(&out, self.data),
                    "stderr": rel(&out, self.data),
                }),
                15,
            );
            let checked = resp.and_then(|r| crate::simctl::check(r, &format!("launchctl kickstart system/{label}")));
            match checked {
                Ok(_) => {
                    let exit_path = out.with_extension("txt.exit");
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !exit_path.exists() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    let code = std::fs::read_to_string(&exit_path)
                        .ok()
                        .and_then(|s| s.trim().parse::<i32>().ok());
                    let _ = std::fs::remove_file(&out);
                    let _ = std::fs::remove_file(&exit_path);
                    match code {
                        Some(0) => {
                            flushed = true;
                            break;
                        }
                        Some(rc) => {
                            last_err = Some(anyhow!(
                                "launchctl kickstart -k system/{label} exited with code {rc}"
                            ));
                        }
                        None => {
                            last_err = Some(anyhow!(
                                "launchctl kickstart -k system/{label} timed out waiting for exit status"
                            ));
                        }
                    }
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&out);
                    last_err = Some(e);
                }
            }
        }
        if flushed {
            return Ok(true);
        }
        if let Some(e) = last_err {
            return Err(e);
        }
        Ok(false)
    }

    fn is_mounted(&self, target: &Path) -> bool {
        // Darling mounts OverlayFS inside a child user+mount namespace invisible in host
        // `/proc/self/mountinfo`. Treat any running or booting simulator as live/mounted so
        // `reset_between_classes` NEVER wipes `upperdir`/`workdir` underneath live inodes.
        if self.simulator_active() {
            return true;
        }
        let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        is_overlay_mounted_in_mountinfo(&mountinfo, target)
    }

    fn unmount_overlay(&self, target: &Path) -> Result<bool> {
        if self.simulator_active() {
            bail!(
                "refusing to unmount overlay while simulator {} is running/booting",
                self.dev.display()
            );
        }
        if !self.is_mounted(target) {
            return Ok(false);
        }
        // Never use lazy `umount -l` before wiping upperdir: a lazily detached overlay still holds
        // live kernel references to upperdir inodes. Require a clean synchronous unmount.
        let out = std::process::Command::new("umount").arg(target).output()?;
        if !out.status.success() {
            bail!(
                "umount {} failed: {}",
                target.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        if self.is_mounted(target) {
            bail!("overlay target {} remained mounted after umount", target.display());
        }
        Ok(true)
    }

    fn remount_overlay(
        &self,
        lower: &Path,
        upper: &Path,
        work: &Path,
        target: &Path,
        userxattr: bool,
    ) -> Result<bool> {
        if self.is_mounted(target) {
            bail!(
                "refusing to remount overlay at {}: target is still mounted",
                target.display()
            );
        }
        let mut opts = format!(
            "lowerdir={},upperdir={},workdir={}",
            lower.display(),
            upper.display(),
            work.display()
        );
        if userxattr {
            opts.push_str(",userxattr");
        }
        let out = std::process::Command::new("mount")
            .args(["-t", "overlay", "overlay", "-o", &opts])
            .arg(target)
            .output()?;
        if !out.status.success() {
            bail!(
                "mount -t overlay on {} failed: {}",
                target.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(true)
    }
}

fn path_has_parent_traversal(p: &Path) -> bool {
    p.components().any(|c| matches!(c, std::path::Component::ParentDir))
}

fn clear_dir_contents(dir: &Path, report: &mut ClassResetReport) -> Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if p.is_dir() && !p.is_symlink() {
            std::fs::remove_dir_all(&p)?;
            report.removed_dirs += 1;
        } else {
            std::fs::remove_file(&p)?;
            report.removed_files += 1;
        }
    }
    Ok(())
}

fn scrub_mutable_device_root(root: &Path, cfg: &ClassResetConfig, report: &mut ClassResetReport) -> Result<()> {
    if !root.is_dir() {
        return Ok(());
    }
    // Scrub Keychain databases (preserving directory structure).
    if cfg.flush_keychain {
        let kc_dir = root.join("Library/Keychains");
        if kc_dir.is_dir() {
            for entry in std::fs::read_dir(&kc_dir)? {
                let p = entry?.path();
                let name = file_name(&p);
                if name.starts_with("keychain-2") || name.starts_with("trust-store") {
                    if p.is_file() || p.is_symlink() {
                        std::fs::remove_file(&p)?;
                        report.removed_files += 1;
                    }
                }
            }
        }
    }

    // Scrub non-system preference plists so NSUserDefaults state resets between classes.
    if cfg.flush_cfprefsd {
        let pref_dir = root.join("Library/Preferences");
        if pref_dir.is_dir() {
            for entry in std::fs::read_dir(&pref_dir)? {
                let p = entry?.path();
                let name = file_name(&p);
                if cfg.preserve_system_prefs && PRESERVED_SYSTEM_PREFS.contains(&name.as_str()) {
                    continue;
                }
                if name.ends_with(".plist") && (p.is_file() || p.is_symlink()) {
                    std::fs::remove_file(&p)?;
                    report.removed_files += 1;
                }
            }
        }
    }

    // Scrub per-app mutable data containers while leaving Containers/Bundle/Application untouched.
    for container_group in ["Containers/Data/Application", "Containers/Shared/AppGroup"] {
        let base = root.join(container_group);
        if !base.is_dir() {
            continue;
        }
        for app_entry in std::fs::read_dir(&base)? {
            let app_dir = app_entry?.path();
            if !app_dir.is_dir() {
                continue;
            }
            for sub in [
                "Documents",
                "tmp",
                "Library/Caches",
                "Library/Preferences",
                "Library/Application Support",
            ] {
                clear_dir_contents(&app_dir.join(sub), report)?;
            }
        }
    }
    Ok(())
}

fn flush_configured_daemons(
    cfg: &ClassResetConfig,
    driver: &dyn ClassResetDriver,
    report: &mut ClassResetReport,
) -> Result<()> {
    for &daemon in LIVE_DAEMONS_NEEDING_FLUSH {
        let enabled = match daemon {
            "cfprefsd" => cfg.flush_cfprefsd,
            "securityd" => cfg.flush_keychain,
            "lsd" => cfg.flush_lsd,
            "containermanagerd" => cfg.flush_containermanagerd,
            _ => false,
        };
        if !enabled {
            continue;
        }
        let ok = driver.flush_daemon(daemon)?;
        if ok {
            report.flushed_daemons.push(daemon.to_string());
        }
        match daemon {
            "cfprefsd" => report.cfprefsd_flushed = ok,
            "securityd" => report.keychain_flushed = ok,
            "lsd" => report.lsd_flushed = ok,
            "containermanagerd" => report.containermanagerd_flushed = ok,
            _ => {}
        }
    }
    Ok(())
}

/// Resets per-class simulator state between XCTest classes (Seam C, aligned with M3 `boot::overlay`):
/// 1. When OverlayFS layers are configured (`meta.json` or `overlay/{lower,class-upper,class-work}`),
///    validates `upperdir`/`workdir` NEVER alias or overlap M3's read-only golden `lowerdir`.
/// 2. **Hard OverlayFS safety invariant**: NEVER wipes a mounted `upperdir` before unmounting.
///    If the overlay target is mounted and `cfg.unmount_for_full_reset` is enabled, unmounts cleanly
///    first and re-verifies `!driver.is_mounted(target)`; if still mounted (live booted SpringBoard),
///    scrubs container/Preferences/Keychain paths inside the live `merged` view instead.
/// 3. When unmounted, clears `upperdir` & `workdir`, recreates `var/log`, `var/run`, `tmp` matching
///    M3's `reset_upperdir`, and remounts cleanly.
/// 4. Flushes all configured daemons in [`LIVE_DAEMONS_NEEDING_FLUSH`] (`cfprefsd`, `securityd`,
///    `lsd`, `containermanagerd`) and propagates any driver errors.
pub fn reset_between_classes(cfg: &ClassResetConfig, driver: &dyn ClassResetDriver) -> Result<ClassResetReport> {
    if path_has_parent_traversal(&cfg.data_root) || path_has_parent_traversal(&cfg.canonical_mount) {
        bail!("class reset refuses path containing '..' traversal");
    }
    if let Some(m) = &cfg.overlay_merged {
        if path_has_parent_traversal(m) {
            bail!("class reset refuses overlay merged path containing '..' traversal");
        }
    }
    let mut report = ClassResetReport::default();

    if let (Some(lower), Some(upper), Some(work)) = (&cfg.overlay_lower, &cfg.overlay_upper, &cfg.overlay_work) {
        if path_has_parent_traversal(lower) || path_has_parent_traversal(upper) || path_has_parent_traversal(work) {
            bail!("class reset refuses overlay path with '..' traversal");
        }
        // Hard Seam C invariant: NEVER clear, alias, or nest M3's read-only OverlayFS golden lowerdir.
        if upper == lower
            || work == lower
            || lower.starts_with(upper)
            || lower.starts_with(work)
            || upper.starts_with(lower)
            || work.starts_with(lower)
        {
            bail!(
                "class reset refuses to touch golden lowerdir {} via upper={} work={}",
                lower.display(),
                upper.display(),
                work.display()
            );
        }
        let target = cfg
            .overlay_merged
            .as_deref()
            .unwrap_or_else(|| if cfg.canonical_mount.is_dir() { &cfg.canonical_mount } else { &cfg.data_root });

        let mut mounted = driver.is_mounted(target);
        if mounted && cfg.unmount_for_full_reset {
            if driver.unmount_overlay(target)? {
                report.overlay_unmounted = true;
            }
            mounted = driver.is_mounted(target);
        }

        if mounted {
            // Live booted overlay mount: NEVER mutate upperdir directly underneath the kernel overlayfs;
            // scrub only mutable app container / preference / keychain paths inside the live merged view.
            let live_root = if target.is_dir() { target } else { &cfg.data_root };
            scrub_mutable_device_root(live_root, cfg, &mut report)?;
            report.mode = "overlayfs-live-merged-scrub".into();
        } else {
            clear_dir_contents(upper, &mut report)?;
            clear_dir_contents(work, &mut report)?;
            std::fs::create_dir_all(upper)?;
            std::fs::create_dir_all(work)?;
            for sub in ["var/log", "var/run", "tmp"] {
                std::fs::create_dir_all(upper.join(sub))?;
            }
            report.overlay_remounted = driver.remount_overlay(lower, upper, work, target, cfg.overlay_userxattr)?;
            report.mode = if report.overlay_remounted {
                "overlayfs-remount".into()
            } else {
                "overlayfs-upper-reset".into()
            };
        }

        flush_configured_daemons(cfg, driver, &mut report)?;
        return Ok(report);
    }

    report.mode = "container-and-daemon-flush".into();
    let root = if cfg.data_root.is_dir() {
        &cfg.data_root
    } else if cfg.canonical_mount.is_dir() {
        &cfg.canonical_mount
    } else {
        flush_configured_daemons(cfg, driver, &mut report)?;
        return Ok(report);
    };

    scrub_mutable_device_root(root, cfg, &mut report)?;
    flush_configured_daemons(cfg, driver, &mut report)?;
    Ok(report)
}

/// The run of a target's test process: what it needs beyond its target
#[derive(Default, Clone)]
pub struct Run {
    pub iteration: Option<i64>,
    pub worker: Option<usize>,
    pub classes: Option<Vec<String>>,
    pub extra_env: Vec<(String, String)>,
    pub rerun: Option<Vec<String>>,
    pub rerun_skip: Option<Vec<String>>,
    pub launch: Option<usize>,
    pub queue: Option<PathBuf>,
}

pub struct Runner<'c> {
    pub a: Args,
    pub con: &'c Console,
    pub dev: PathBuf,
    pub data: PathBuf,
    pub plat: String,
    pub rt: String,
    pub p: &'static Platform,
    pub rtroot: PathBuf,
    pub phone: String,
    pub work: PathBuf,
    pub profraw: PathBuf,
    pub out: PathBuf,
    d: crate::simctl::Dev,
    installed: Mutex<HashMap<PathBuf, (String, String)>>,
    install_times: Mutex<HashMap<PathBuf, (f64, f64)>>,
    insert: String,
    root: PathBuf,
    platforms: PathBuf,
    pdev: PathBuf,
    swt: Option<PathBuf>,
    names: BTreeSet<String>,
    scheme: Scheme,
    xcode_env: OnceLock<Vec<(String, String)>>,
    restart_note: Mutex<Option<String>>,
    ide_failed: AtomicBool,
    tm_sock: Mutex<Option<String>>,
    noted: AtomicBool,
    pub quiet: AtomicBool,
    parallel_now: AtomicBool,
    console_device: Mutex<Option<String>>,
    captures: Option<Mutex<Captures>>,
    enum_diag: Mutex<Vec<EnumDiag>>,
    pub opts: config::RunOpts,
    pub sym: Llvm,
}

fn runtime_root(rt: &str) -> Result<PathBuf> {
    let cands = [crate::aot::repo_root().join("runtimes").join(rt).join("RuntimeRoot"), PathBuf::from(crate::config::get("X86SIM_RUNTIME").unwrap_or_default())];
    cands.into_iter().find(|p| !p.as_os_str().is_empty() && p.is_dir()).map(|p| crate::devlife::realpath(&p)).ok_or_else(|| crate::exit::fail(2, format!("x86sim test: no runtime {rt} in runtimes/")))
}

fn read_lines(p: &Path) -> Vec<String> {
    std::fs::read_to_string(p).unwrap_or_default().lines().map(String::from).collect()
}

impl<'c> Runner<'c> {
    pub fn new(a: &Args, dev: &Path, con: &'c Console) -> Result<Runner<'c>> {
        let (plat, rt) = super::device_platform(dev);
        let data = dev.join("data");
        let work = data.join("tmp/x86sim-xctest").join(crate::simctl::rand_hex(8));
        std::fs::create_dir_all(&work)?;
        let phone = super::device_name(dev);
        let out = PathBuf::from(a.out.clone().unwrap_or_else(|| super::scratch(&format!("{phone}-{}", super::strftime(super::now(), "%Y%m%d-%H%M%S", false))).display().to_string()));
        std::fs::create_dir_all(&out)?;
        let insert = std::fs::read_to_string(dev.join("sim.env")).unwrap_or_default().lines().find_map(|l| l.strip_prefix("DYLD_INSERT_LIBRARIES=").map(|v| v.trim().to_string())).unwrap_or_default();
        Ok(Runner {
            a: a.clone(),
            con,
            d: crate::simctl::Dev::new(dev),
            dev: dev.into(),
            p: super::platform(&plat),
            rtroot: runtime_root(&rt)?,
            plat,
            rt,
            phone,
            profraw: work.join("profraw"),
            data,
            work,
            out,
            installed: Default::default(),
            install_times: Default::default(),
            insert,
            root: PathBuf::new(),
            platforms: PathBuf::new(),
            pdev: PathBuf::new(),
            swt: None,
            names: BTreeSet::new(),
            scheme: Scheme::default(),
            xcode_env: OnceLock::new(),
            restart_note: Mutex::new(None),
            ide_failed: AtomicBool::new(false),
            tm_sock: Mutex::new(None),
            noted: AtomicBool::new(false),
            quiet: AtomicBool::new(a.quiet || a.json.as_deref() == Some("-")),
            parallel_now: AtomicBool::new(false),
            console_device: Mutex::new(a.console_device.clone()),
            captures: None,
            enum_diag: Mutex::new(vec![]),
            opts: a.run_opts(),
            sym: Llvm::default(),
        })
    }

    fn quiet(&self) -> bool {
        self.quiet.load(Relaxed)
    }

    /// x86sim test's progress lines (xcodebuild says none, unless --verbose)
    fn say(&self, msg: &str) {
        if !self.quiet() && (self.a.xcodebuild.is_none() || self.a.verbose) {
            self.con.out(msg);
        }
    }

    fn req(&self, cmd: &str, kw: Value, timeout: u64) -> Result<Value> {
        crate::simctl::request(&self.d, cmd, kw, timeout).map_err(|e| anyhow!(NoAnswer(format!("{e:#}"))))
    }

    fn checked(&self, cmd: &str, kw: Value, timeout: u64, what: &str) -> Result<Value> {
        let r = self.req(cmd, kw, timeout)?;
        crate::simctl::check(r, what).map_err(|e| anyhow!(NoAnswer(format!("{e:#}"))))
    }

    fn install(&self, app: &Path) -> Result<(String, String)> {
        let app = crate::devlife::realpath(app);
        if let Some(x) = self.installed.lock().unwrap().get(&app) {
            return Ok(x.clone());
        }
        let bid = super::targets::bundle_id(&app)?;
        self.say(&format!("Installing {} ({bid})", file_name(&app)));
        let t0 = super::now();
        // (its own process, its output kept: the installer's placement / AOT progress is not the test run's)
        let r = crate::aot::tool("ctl").args(["simctl", "install"]).arg(&app).env("X86SIM_DEVICE", &self.dev).stdin(std::process::Stdio::null()).output()?;
        if !r.status.success() {
            let t = if r.stderr.is_empty() { &r.stdout } else { &r.stderr };
            let t = String::from_utf8_lossy(t);
            let t = t.trim();
            bail!("install {} failed: {}", app.display(), &t[t.floor_char_boundary(t.len().saturating_sub(500))..]);
        }
        let path = crate::simctl::app_info(&self.d, &bid).map_err(|e| anyhow!(NoAnswer(format!("{e:#}"))))?["Path"].as_str().unwrap_or("").to_string();
        self.installed.lock().unwrap().insert(app.clone(), (bid.clone(), path.clone()));
        self.install_times.lock().unwrap().insert(app, (t0, super::now()));
        Ok((bid, path))
    }

    fn device_info(&self) -> super::writer::DeviceInfo {
        super::writer::device_info(&self.plat, Some(&self.dev.display().to_string()), Some(&self.rt), Some(&self.phone))
    }

    /// What Xcode 27.2 adds to every test process's environment: unbuffered stdio, the run destination, Core
    /// Animation / SQLite / Swift backtrace settings (not XCTestSessionIdentifier: XCTest would wait for an IDE)
    fn xcode_env(&self) -> &[(String, String)] {
        self.xcode_env.get_or_init(|| {
            let di = self.device_info();
            [
                ("NSUnbufferedIO", "YES"),
                ("TERM", "dumb"),
                ("RUN_DESTINATION_DEVICE_UDID", &di.udid),
                ("RUN_DESTINATION_DEVICE_NAME", &di.name),
                ("RUN_DESTINATION_DEVICE_PLATFORM_IDENTIFIER", &di.platform),
                ("CA_ASSERT_MAIN_THREAD_TRANSACTIONS", "0"),
                ("CA_DEBUG_TRANSACTIONS", "0"),
                ("SQLITE_ENABLE_THREAD_ASSERTIONS", "1"),
                ("SWIFT_BACKTRACE", "enable=no"),
                ("APP_DISTRIBUTOR_ID_OVERRIDE", "com.apple.AppStore"),
                ("IDE_CHOSEN_LOGGING_METHOD", "1"),
                ("LLVM_PROFILE_FILE", "/dev/null"),
                ("__XPC_LLVM_PROFILE_FILE", "/dev/null"),
            ]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
        })
    }

    /// (model code, platform identifier) of the device, as a baseline names it
    pub fn device_ids(&self) -> (String, String) {
        let di = self.device_info();
        (if di.code.is_empty() { di.model } else { di.code }, di.platform)
    }

    fn baseline(&self, bundle: &str) -> Option<(String, String)> {
        let (code, plat) = self.device_ids();
        let rel = config::baseline_for(Path::new(undv(bundle)), &code, &plat)?;
        Some((rel.clone(), format!("{}/{rel}", bundle.trim_end_matches('/'))))
    }

    /// What Xcode puts in every test process's configuration about the scheme: the project, its products by image
    /// name and bundle id, its apps' bundle infos (UI tests), XCTAutomationSupport's path
    fn scheme_info(&self, targets: &[Spec]) -> Scheme {
        let mut paths: Vec<PathBuf> = vec![];
        for t in targets {
            let mut deps: Vec<PathBuf> = t.strs("DependentProductPaths").iter().map(|x| self.local(x)).collect();
            if deps.is_empty() {
                let host = t.s("TestHostPath").filter(|_| t.kind() != "logic").map(|h| self.local(&h));
                let b = t.s("TestBundlePath").unwrap_or_default();
                let b = match (&host, b.strip_prefix("__TESTHOST__/")) {
                    (Some(h), Some(r)) => Some(h.join(r)),
                    _ => (!b.is_empty()).then(|| self.local(&b)),
                };
                let app = t.s("UITargetAppPath").map(|x| self.local(&x));
                deps = [app, host, b].into_iter().flatten().collect();
            }
            for x in deps {
                if !paths.contains(&x) && x.is_dir() {
                    paths.push(x);
                }
            }
        }
        let mut sc = Scheme::default();
        for x in &paths {
            let info = super::targets::read_plist(&x.join("Info.plist")).unwrap_or_default();
            let exe = info.get("CFBundleExecutable").and_then(|v| v.as_string()).map(String::from).unwrap_or_else(|| x.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default());
            if !sc.image_names.contains(&exe) {
                sc.image_names.push(exe);
            }
            let Some(bid) = info.get("CFBundleIdentifier").and_then(|v| v.as_string()).map(String::from) else { continue };
            if !bid.ends_with(".xctrunner") && !sc.bundle_ids.contains(&bid) {
                sc.bundle_ids.push(bid.clone());
            }
            if x.display().to_string().ends_with(".app") {
                sc.app_deps.retain(|d| d.0 != bid);
                sc.app_deps.push((bid.clone(), x.display().to_string()));
                let mut locs: Vec<String> = std::fs::read_dir(x)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|d| d.ends_with(".lproj") && d != "Base.lproj")
                    .map(|d| d.trim_end_matches(".lproj").to_string())
                    .collect();
                locs.sort();
                if locs.is_empty() {
                    locs.push(info.get("CFBundleDevelopmentRegion").and_then(|v| v.as_string()).unwrap_or("en").into());
                }
                let keys = info.iter().filter(|(k, _)| k.starts_with("UISupportedInterfaceOrientations")).map(|(k, v)| (k.clone(), v.clone())).collect();
                sc.bundle_infos.retain(|b| b.0 != bid);
                sc.bundle_infos.push((bid, locs, keys));
            }
        }
        let auto = self.rtroot.join("Developer/Library/PrivateFrameworks/XCTAutomationSupport.framework");
        sc.automation = auto.is_dir().then(|| dv(&auto));
        sc.project =
            self.a.spm_project.clone().or(targets.iter().find_map(|t| t.container.clone())).or_else(|| Some(super::writer::guess_project(&targets.iter().map(|t| t.name.clone()).collect::<Vec<_>>())));
        sc
    }

    fn subst(&self, s: &str, host: Option<&str>) -> String {
        let s = s.replace("__TESTROOT__", &dv(&self.root)).replace("__PLATFORMS__", &dv(&self.platforms));
        match host {
            Some(h) => s.replace("__TESTHOST__", h),
            None => s,
        }
    }

    /// A product path of the .xctestrun on this machine
    fn local(&self, s: &str) -> PathBuf {
        crate::devlife::realpath(Path::new(&s.replace("__TESTROOT__", &self.root.display().to_string()).replace("__PLATFORMS__", &self.platforms.display().to_string())))
    }

    fn exists_in_device(&self, p: &str) -> bool {
        if p.starts_with(&format!("{DV}/")) {
            return Path::new(undv(p)).exists();
        }
        Path::new(&format!("{}{p}", self.rtroot.display())).exists() || Path::new(p).exists()
    }

    /// The test process's environment, as Xcode builds it from the .xctestrun (EnvironmentVariables +
    /// TestingEnvironmentVariables), with this machine's paths; DYLD_* also as X86SIM_A64_GENV_* (the translator hands
    /// them to the guest as they are: launchd_sim's own DYLD_INSERT_LIBRARIES would otherwise replace an app's)
    fn environment(&self, t: &Spec, host: Option<&str>, products: &Path) -> Env {
        let mut raw: Vec<(String, String)> = t.env("EnvironmentVariables");
        raw.extend(t.env("TestingEnvironmentVariables"));
        // xcodebuild hands its own TEST_RUNNER_<NAME> variables to the test runner process as <NAME>
        raw.extend(std::env::vars().filter_map(|(k, v)| k.strip_prefix("TEST_RUNNER_").filter(|n| !n.is_empty()).map(|n| (n.to_string(), v))));
        let mut env = Env::new();
        for (k, v) in raw {
            env.insert(k, self.subst(&v, host));
        }
        let (pf, pl) = (dv(self.pdev.join("Library")), dv(self.pdev.join("usr/lib")));
        let split = |k: &str, env: &Env| -> Vec<String> { env.get(k).map(|v| v.split(':').filter(|x| !x.is_empty()).map(String::from).collect()).unwrap_or_default() };
        let (mut fw, mut lib) = (split("DYLD_FRAMEWORK_PATH", &env), split("DYLD_LIBRARY_PATH", &env));
        for x in [dv(products), format!("{pf}/Frameworks"), format!("{pf}/PrivateFrameworks")] {
            if !fw.contains(&x) {
                fw.push(x);
            }
        }
        for x in [dv(products), pl.clone()] {
            if !lib.contains(&x) {
                lib.push(x);
            }
        }
        env.insert("DYLD_FRAMEWORK_PATH".into(), fw.join(":"));
        env.insert("DYLD_LIBRARY_PATH".into(), lib.join(":"));
        let mut ins = vec![];
        for x in split("DYLD_INSERT_LIBRARIES", &env) {
            // the runtime's own libraries (Xcode names the Main Thread Checker by its machine's runtime path)
            let mut x = match x.find("/RuntimeRoot/").filter(|_| !x.starts_with(DV)) {
                Some(k) => x[k + "/RuntimeRoot".len()..].to_string(),
                None => x,
            };
            if x.ends_with("/libXCTestBundleInject.dylib") && !self.exists_in_device(&x) {
                x = format!("{pl}/libXCTestBundleInject.dylib"); // (Xcode copies it into the host app first)
            }
            if self.exists_in_device(&x) {
                ins.push(x);
            }
        }
        if t.kind() == "hosted" && !ins.iter().any(|x| x.ends_with("/libXCTestBundleInject.dylib")) {
            ins.insert(0, format!("{pl}/libXCTestBundleInject.dylib"));
            env.entry("XCInjectBundleInto".into()).or_insert("unused".into());
        }
        let sim: Vec<String> = self.insert.split(':').filter(|x| !x.is_empty()).map(String::from).collect();
        ins = sim.iter().cloned().chain(ins.into_iter().filter(|x| !sim.contains(x))).collect();
        // a sanitizer build: its runtime (in the bundle's or its host app's Frameworks) first in the process
        for r in [Some(self.subst(&t.s("TestBundlePath").unwrap_or_default(), host)), host.map(String::from)].into_iter().flatten().filter(|r| !r.is_empty()) {
            let r = undv(&r).to_string();
            let mut rts: Vec<PathBuf> = std::fs::read_dir(Path::new(&r).join("Frameworks"))
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    let n = file_name(p);
                    n.starts_with("libclang_rt.") && n.ends_with("_dynamic.dylib")
                })
                .collect();
            rts.sort();
            for rt in rts {
                if !ins.contains(&dv(&rt)) {
                    ins.insert(0, dv(&rt));
                }
            }
        }
        if let Some(s) = &self.swt {
            ins.push(dv(s)); // Swift Testing's events (loads the platform's Testing.framework)
        }
        if !ins.is_empty() {
            env.insert("DYLD_INSERT_LIBRARIES".into(), ins.join(":"));
        }
        env.entry("OS_ACTIVITY_DT_MODE".into()).or_insert("YES".into());
        for (k, v) in self.xcode_env() {
            env.entry(k.clone()).or_insert(v.clone());
        }
        env.extend(self.profile_env(&t.name));
        genv(&mut env);
        env
    }

    /// --coverage: where a process's LLVM profile goes, as Xcode sets it (one file per process, continuous mode)
    fn profile_env(&self, name: &str) -> Vec<(String, String)> {
        if !self.a.coverage {
            return vec![];
        }
        let _ = std::fs::create_dir_all(&self.profraw);
        let n: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect();
        let f = format!("{}/{n}-%p%c.profraw", dv(&self.profraw));
        vec![("LLVM_PROFILE_FILE".into(), f.clone()), ("__XPC_LLVM_PROFILE_FILE".into(), f), ("NSApplicationQuitWithoutSuddenTermination".into(), "YES".into())]
    }

    fn write_config(&self, name: &str, data: &[u8]) -> Result<String> {
        let p = self.work.join(format!("{name}.xctestconfiguration"));
        std::fs::write(&p, data)?;
        Ok(dv(&p))
    }

    /// The configuration file (make(ide)) and an IDE session, unless one could not be opened
    fn session_config(&self, stem: &str, make: &dyn Fn(bool) -> Vec<u8>, queue: Option<&Path>) -> Result<(String, Option<Ide>)> {
        let want = self.ide_wanted();
        let path = self.write_config(stem, &make(want))?;
        let ide = if want { self.ide_session(stem, &path, queue)? } else { None };
        if want && ide.is_none() {
            return Ok((self.write_config(stem, &make(false))?, None));
        }
        Ok((path, ide))
    }

    /// xcodebuild's note on a relaunch, once, if one is waiting
    fn restart_note(&self) {
        if let Some(n) = self.restart_note.lock().unwrap().take() {
            self.con.out(&n);
        }
    }

    /// An IDE session, as Xcode runs tests (X86SIM_XCTEST_IDE=0: none), unless one already failed in this run
    fn ide_wanted(&self) -> bool {
        std::env::var("X86SIM_XCTEST_IDE").map_or(true, |v| v != "0") && !self.ide_failed.load(Relaxed)
    }

    /// No IDE session in this run: said once, in the stand-in's notes (xcodebuild has no such line), else stderr
    fn ide_fail(&self, why: &str) {
        self.ide_failed.store(true, Relaxed);
        let msg = format!("x86sim test: no IDE session with testmanagerd ({why}): tests run without one");
        match self.a.xcb.notes.clone().filter(|n| !n.is_empty() && self.a.xcodebuild.is_some()) {
            Some(n) => {
                use std::io::Write;
                if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(n) {
                    let _ = writeln!(f, "{msg}");
                }
            }
            None if self.a.xcodebuild.is_none() || self.a.verbose => self.con.err(&msg),
            None => {}
        }
    }

    /// testmanagerd's IDE socket in the device (launchctl getenv TESTMANAGERD_SIM_SOCK), asked again until `wait` s
    fn testmanagerd_socket(&self, wait: f64) -> Result<Option<String>> {
        let lc = self.rtroot.join("bin/launchctl");
        let end = Instant::now() + Duration::from_secs_f64(wait);
        for n in 1.. {
            let out = self.work.join(format!("tmsock-{n}.txt"));
            self.checked("spawn", json!({"path": dv(&lc), "args": ["getenv", "TESTMANAGERD_SIM_SOCK"], "env": {}, "stdout": rel(&out, &self.data)}), 60, "spawn launchctl")?;
            let t = Instant::now() + Duration::from_secs(20);
            while !out.with_extension("txt.exit").exists() && Instant::now() < t {
                std::thread::sleep(Duration::from_millis(100));
            }
            if let Some(s) = read_lines(&out).into_iter().rfind(|l| l.starts_with('/')) {
                return Ok(Some(s));
            }
            if Instant::now() >= end {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        Ok(None)
    }

    /// Xcode's IDE session with the device's testmanagerd (host/ideagent: Apple's DTX and XCTest in the phone): the
    /// agent started and its session opened; queue: a parallel worker's (the workers' shared queue directory)
    fn ide_session(&self, stem: &str, config: &str, queue: Option<&Path>) -> Result<Option<Ide>> {
        if !self.ide_wanted() {
            return Ok(None);
        }
        let agent = std::env::var("X86SIM_IDEAGENT")
            .map(PathBuf::from)
            .unwrap_or_else(|_| crate::aot::repo_root().join("host/ideagent").join(if self.plat == "ios" { "arm64".to_string() } else { format!("arm64-{}", self.plat) }).join("ideagent"));
        if !agent.is_file() {
            self.ide_fail(&format!("no agent at {}", agent.display()));
            return Ok(None);
        }
        if self.tm_sock.lock().unwrap().is_none() {
            // (over 10 s right after the test app's install on a loaded host)
            match self.testmanagerd_socket(45.0)? {
                Some(s) => *self.tm_sock.lock().unwrap() = Some(s),
                None => {
                    self.ide_fail("testmanagerd has no socket: TESTMANAGERD_SIM_SOCK");
                    return Ok(None);
                }
            }
        }
        let sock = self.tm_sock.lock().unwrap().clone().unwrap_or_default();
        let sid = uuid4();
        let ldir = self.work.join(format!("{stem}.ide-launch"));
        let _ = std::fs::remove_dir_all(&ldir);
        std::fs::create_dir_all(&ldir)?;
        let events = self.out.join(format!("{stem}.ide.jsonl"));
        let pidfile = self.work.join(format!("{stem}.ide.pid"));
        let alog = self.work.join(format!("{stem}.ide.log"));
        let _ = std::fs::remove_file(&events);
        let _ = std::fs::remove_file(&pidfile);
        std::fs::write(&alog, "")?;
        let core = self.pdev.join("Library/PrivateFrameworks/XCTestCore.framework/XCTestCore");
        let fw = [dv(self.pdev.join("Library/Frameworks")), dv(self.pdev.join("Library/PrivateFrameworks"))].join(":");
        let mut env = json!({"DYLD_FRAMEWORK_PATH": fw, "IDEAGENT_EVENTS": dv(&events), "IDEAGENT_LAUNCH": dv(&ldir)});
        if let Some(q) = queue {
            env["IDEAGENT_QUEUE"] = dv(q).into();
        }
        if std::env::var_os("IDEAGENT_DEBUG").is_some() {
            env["IDEAGENT_DEBUG"] = "1".into();
        }
        let cfg = if config.starts_with(DV) { config.to_string() } else { dv(config) };
        let spawned = self.checked("spawn", json!({"path": dv(&agent), "args": [sock, sid, dv(&core), cfg, "--pidfile", dv(&pidfile)], "env": env, "stdout": rel(&alog, &self.data)}), 60, "spawn IDE agent")?;
        let ide_pid = spawned["pid"].as_i64().filter(|&p| p > 0);
        let end = Instant::now() + Duration::from_secs(30);
        while Instant::now() < end {
            if std::fs::read_to_string(&alog).unwrap_or_default().contains("ready ") {
                return Ok(Some(Ide { uuid: sid, events, pidfile, log: alog, launch_dir: ldir, pid: ide_pid }));
            }
            if alog.with_extension("log.exit").exists() {
                break; // (the agent ended: no session)
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        self.kill_ide(ide_pid, &alog, false);
        let kept = self.out.join(file_name(&alog));
        let _ = std::fs::copy(&alog, &kept);
        self.ide_fail(&format!("the session did not open: {}", kept.display()));
        Ok(None)
    }

    /// Cleans up `ideagent` once a target ends. On normal completion (`graceful = true`), allows up to
    /// 2.5 s for `ideagent`'s 2 s trailing-DTX flush window before sending SIGKILL (darwinkit#111).
    fn kill_ide(&self, ide_pid: Option<i64>, ide_log: &Path, graceful: bool) {
        let Some(ip) = ide_pid.filter(|&p| p > 0) else { return };
        let exitf = ide_log.with_extension("log.exit");
        if graceful {
            let end = Instant::now() + Duration::from_millis(2500);
            while !exitf.exists() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        if !exitf.exists() {
            let _ = self.req("kill", json!({"pid": ip}), 15);
        }
    }

    /// Follows the test process's output until XCTest's top suite ended and the process is gone, it ended, or the time
    /// is up: "done", "exited", "timeout", "silent". Swift Testing's run after XCTest's: done once every run that started
    /// ended. driven (a parallel worker the IDE hands tests to): done when it was told to shut down and ended.
    #[allow(clippy::too_many_arguments)]
    fn wait(
        &self,
        parser: &mut Parser,
        outf: &Path,
        timeout: f64,
        alive: &dyn Fn() -> Result<bool>,
        raw: &mut Unmarked<std::fs::File>,
        label: &str,
        kill: Option<&dyn Fn()>,
        locate: &Locate,
        events: &Path,
        driven: Option<&dyn Fn() -> bool>,
        ide_exit: Option<&Path>,
        hook: &mut dyn FnMut(&Ev, &Parser),
    ) -> Result<&'static str> {
        use std::io::{Read, Seek};
        let (mut pos, mut buf) = (0u64, Vec::<u8>::new());
        let start = Instant::now();
        let mut last_alive = Instant::now() - Duration::from_secs(10);
        let (mut gone_since, mut done_at, mut ide_gone_since): (Option<Instant>, Option<Instant>, Option<Instant>) = (None, None, None);
        let mut swt = SwtRuns::new(Some(events));
        let xb = self.a.xcodebuild.is_some();
        loop {
            let mut b = vec![];
            if let Ok(mut f) = std::fs::File::open(outf) {
                let _ = f.seek(std::io::SeekFrom::Start(pos)).and_then(|_| f.read_to_end(&mut b));
            }
            if !b.is_empty() {
                pos += b.len() as u64;
                raw.write(&b);
                buf.extend_from_slice(&b);
                while let Some(k) = buf.iter().position(|c| *c == b'\n') {
                    let l: Vec<u8> = buf.drain(..=k).collect();
                    // (XCTest in an IDE session marks its output for the IDE; Xcode's console has none of the marks)
                    let mut s = String::from_utf8_lossy(&l[..l.len() - 1]).trim_end_matches('\r').replace("XCTestOutputBarrier", "");
                    swt.line(&s);
                    if super::actionlog::allowance_log(&s) {
                        continue; // XCTest's os_log copy of the allowance line (Xcode's console has it once)
                    }
                    // a thrown error: XCTest finds no location in-process here; Xcode's console has the throw's file:line
                    if let Some(m) = parser::R_UNLOCATED.captures(&s) {
                        if let Some(loc) = locate(&m[1], &m[2], false) {
                            let new = format!("{}:{}: error: -[{} {}] : {}", loc.0, loc.1, &m[1], &m[2], &m[3]);
                            parser.rewrites.insert(s.clone(), new.clone());
                            s = new;
                        }
                    }
                    if let Some(m) = parser::R_UNLOCATED_XFAIL.captures(&s) {
                        if let Some(loc) = locate(&m[1], &m[2], true) {
                            let new = format!("{}:{}: {s}", file_name(&loc.0), loc.1);
                            parser.rewrites.insert(s.clone(), new.clone());
                            s = new;
                        }
                    }
                    if let (Some(m), Some(k), None) = (parser::R_ALLOWANCE.captures(&s), kill, &parser.hung) {
                        // past its execution time allowance: Xcode ends the test process (after a spindump) and relaunches
                        parser.hung = Some(m[3].to_string());
                        k();
                    }
                    let own = parser.line(&s);
                    for ev in std::mem::take(&mut parser.events) {
                        hook(&ev, parser);
                    }
                    if own {
                        self.restart_note();
                    }
                    let par = self.parallel_now.load(Relaxed);
                    if (self.a.multi || par) && xb {
                        // xcodebuild on several destinations: a line per suite start and test end, on the device
                        if !self.quiet() && own {
                            if let Some(out) = report::multi_line(&s, label, par || self.a.worker_child) {
                                if par && !self.a.multi {
                                    self.con.parallel_lines.lock().unwrap().push(out);
                                // (after xcodebuild's closing block)
                                } else {
                                    self.con.out(&out);
                                }
                            }
                        }
                    } else if !self.quiet() && (self.a.verbose || own || (xb && !super::actionlog::x86sim_line(&s))) {
                        self.con.out(&s);
                    }
                    if xb && !self.quiet() {
                        if let Some(m) = parser::R_LAUNCH.captures(&s) {
                            if parser.ui_bid.as_deref() == Some(&m[1]) {
                                report::launch_parameters_lines(); // (Xcode launches the UI tests' app: its IDE logs it)
                            }
                        }
                    }
                }
                if parser.done && done_at.is_none() {
                    done_at = Some(Instant::now());
                }
            }
            let now = Instant::now();
            if crate::cancel::requested() {
                return Ok("timeout");
            }
            if now - last_alive > Duration::from_secs(2) {
                last_alive = now;
                if !alive()? {
                    let g = *gone_since.get_or_insert(now);
                    if now - g > Duration::from_secs_f64(1.5) && b.is_empty() {
                        swt.poll(); // (a process gone during Swift Testing's run crashed)
                        if let Some(d) = driven {
                            return Ok(if d() { "done" } else { "exited" });
                        }
                        return Ok(if parser.done && !swt.running() { "done" } else { "exited" });
                    }
                } else {
                    gone_since = None;
                }
            }
            if let (Some(d), None) = (done_at, driven) {
                swt.poll();
                if swt.running() {
                    done_at = Some(now); // Swift Testing's run after XCTest's (no limit but the target's timeout)
                } else if (now - d).as_secs_f64() > if swt.started() { RUN_END_GRACE } else { DONE_GRACE } {
                    return Ok("done"); // finished but still running (an app that stays up): stopped by the caller
                }
            }
            if !parser.done && parser.tests.is_empty() && !swt.started() && ide_exit.is_some_and(Path::exists) {
                let g = *ide_gone_since.get_or_insert(now);
                if now - g > Duration::from_secs(3) {
                    swt.poll();
                    if !swt.started() {
                        // A 0-group parallel driven worker (`run_driven`) receives `_IDE_shutdown` and exits cleanly
                        // before `alive()`'s 2s+1.5s poll completes; check `driven()` and `alive()` so we neither fail
                        // healthy 0-group workers nor misclassify a dead crashed runner as `ide_exited` (darwinkit#115).
                        if let Some(d) = driven {
                            if d() {
                                return Ok("done");
                            }
                        }
                        if !alive()? {
                            if b.is_empty() {
                                return Ok("exited");
                            }
                        } else {
                            return Ok("ide_exited");
                        }
                    }
                }
            } else {
                ide_gone_since = None;
            }
            if (now - start).as_secs_f64() > timeout {
                return Ok("timeout");
            }
            if pos == 0 && (now - start).as_secs_f64() > start_silence() {
                return Ok("silent"); // alive, but not a line since its launch
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// (file, line) of the last issue recorded without a location for -[cls name]: where the error was thrown
    fn throw_site(&self, issues: &Path, cls: &str, name: &str, expected: bool) -> Option<(String, i64)> {
        let short = format!("-[{} {name}]", super::short_class(cls));
        let full = format!("-[{cls} {name}]");
        for ln in read_lines(issues).iter().rev() {
            let Ok(e) = serde_json::from_str::<Value>(ln) else { continue };
            let t = e["test"].as_str().unwrap_or("");
            if (t == short || t == full) && e["file"].as_str().is_none_or(str::is_empty) && e["expected"].as_bool().unwrap_or(false) == expected {
                return symbols::throw_location(&parser::frames_of(&e.get("frames").cloned()), Some(&self.root), &self.sym);
            }
        }
        None
    }

    /// What Xcode's spindump of a test past its allowance holds, as near as x86Sim has it: the translator's sampler for
    /// 2 s (a test asleep has no samples: "No samples", as Xcode's)
    fn spindump(&self, pid: i64, out: &Path) {
        let t = crate::profile::take(&crate::instance::load(&self.dev), Some(&pid.to_string()), 2.0, crate::profile::Format::parse("text").unwrap_or_else(|| unreachable!()));
        if !t.as_ref().is_ok_and(|(_, b)| !b.is_empty() && std::fs::write(out, b).is_ok()) {
            let _ = std::fs::write(out, "No samples\n");
        }
    }

    /// A target's run stopped on an error (the device did not answer): what it finished is kept, Swift Testing's from
    /// its event file; a test still running fails with the error
    fn keep_partial(&self, parser: &mut Parser, res: &mut Target, read: bool, events: &Path, issues: &Path, stem: &str) {
        if !read {
            parser.swift_testing(events, Some(&self.out.join(format!("{stem}.swt.jsonl"))), Some(&self.root), &self.sym);
            parser.issue_stacks(issues, Some(&self.out.join(format!("{stem}.issues.jsonl"))), Some(&self.root), &self.sym);
        }
        if !parser.tests.is_empty() {
            res.incomplete = true;
        }
        parser.finish(&format!("the run did not complete: {}", res.error.as_deref().unwrap_or("")));
    }

    fn sel(&self, t: &Spec) -> Option<(Vec<String>, Vec<String>)> {
        config::selection(t, &self.a.only_testing, &self.a.skip_testing, &self.names, self.a.xcodebuild.is_some())
    }

    /// One run of a target's test process
    pub fn run_target(&self, t: &Spec, r: &Run) -> Option<Target> {
        let (name, kind) = (t.name.clone(), t.kind());
        let mut stem = match (&t.config, t.multi) {
            (Some(c), true) => format!("{name}-{}", safe_name(c)),
            _ => name.clone(),
        };
        if let Some(i) = r.iteration.filter(|i| *i > 1) {
            stem += &format!("-run{i}");
        }
        if let Some(w) = r.worker {
            stem += &format!("-w{w}");
        }
        if let Some(l) = r.launch.filter(|l| *l != 0) {
            stem += &format!("-l{l}");
        }
        let mut sel = self.sel(t);
        if let Some(s) = &mut sel {
            if let Some(c) = &r.classes {
                s.0 = c.clone();
            }
            if let Some(rs) = &r.rerun_skip {
                s.1.extend(rs.iter().cloned());
            } else if let Some(rr) = &r.rerun {
                *s = (rr.clone(), vec![]);
            }
        }
        let mut res = Target { name: name.clone(), kind: kind.into(), result: "failed".into(), configuration: t.config.clone(), ..Default::default() };
        res.language = t.s("TestLanguage").filter(|v| !v.is_empty()).or(self.a.test_language.clone()).filter(|v| !v.is_empty());
        res.region = t.s("TestRegion").filter(|v| !v.is_empty()).or(self.a.test_region.clone()).filter(|v| !v.is_empty());
        let (only, skip) = sel?;
        // (the tests to run: a relaunch with none left runs none, an empty selection; else the selection, or all)
        let want: Option<Vec<String>> = if r.rerun.as_ref().is_some_and(|x| x.is_empty()) && r.rerun_skip.is_none() { Some(vec![]) } else { Some(only).filter(|o| !o.is_empty()) };
        let t0 = Instant::now();
        let t_wall = super::now();
        res.started = Some(super::round(t_wall, 3));
        let mut parser = Parser::default();
        let spin = self.work.join(format!("{stem}.spindump.txt"));
        let mut rec = (kind == "ui" && t.s("PreferredScreenCaptureFormat").unwrap_or("screenRecording".into()) == "screenRecording" && !self.a.no_screen_recording && super::which("ffmpeg").is_some())
            .then(|| Recorder { ring: crate::simctl::device_ring(&self.d), folder: self.work.join(format!("rec-{stem}")), cur: None, done: vec![] });
        if let Some(rc) = &rec {
            let _ = std::fs::create_dir_all(&rc.folder);
        }
        let log = self.out.join(format!("{stem}.log"));
        res.log = Some(log.display().to_string());
        // libsimshim writes every XCTest attachment of the test process here (and its other records)
        let att = self.out.join("attachments").join(format!(".raw-{stem}"));
        let _ = std::fs::remove_dir_all(&att);
        let _ = std::fs::create_dir_all(&att);
        let outf = self.work.join(format!("{stem}.out"));
        let swt_events = self.work.join(format!("{stem}.swt.jsonl"));
        let swt_issues = self.work.join(format!("{stem}.issues.jsonl"));
        for f in [&outf, &swt_events, &swt_issues] {
            let _ = std::fs::write(f, "");
        }
        let module = t.s("ProductModuleName").unwrap_or(name.clone());
        let interop = config::interop_mode(t);
        self.say(&format!("\n=== {name} ({kind} tests{})", if t.multi { format!(", {}", t.config.as_deref().unwrap_or("None")) } else { String::new() }));
        let mut swt_read = false;
        let mut tbid: Option<String> = None;
        let mut main_exe: Option<String> = None;
        let mut pid: Option<i64> = None;
        let mut ide_cleanup: Option<(Option<i64>, PathBuf)> = None;
        let mut ide_graceful_cleanup = false;
        let body = (|| -> Result<Option<()>> {
            let products = self.root.clone();
            let base_env = |env: &mut Env| {
                env.insert("X86SIM_XCTEST_ATTACHMENTS".into(), dv(&att));
                env.insert("X86SIM_SWT_EVENTS".into(), dv(&swt_events));
                env.insert("X86SIM_SWT_ISSUES".into(), dv(&swt_issues));
                env.extend(r.extra_env.iter().cloned());
            };
            let mut ide_apps: Option<IdeLaunches> = None;
            let mut tenv: Env = Env::new();
            let (alive, bid): (Box<dyn Fn() -> Result<bool>>, Option<String>);
            let ide;
            if kind == "logic" {
                let bundle = super::targets::in_device(&self.subst(&t.s("TestBundlePath").unwrap_or_default(), None));
                let agent = self.pdev.join("Library/Xcode/Agents/xctest");
                let agent = if agent.exists() { dv(&agent) } else { dv(self.rtroot.join("Developer/usr/bin/xctest")) };
                let mut env = self.environment(t, None, &products);
                base_env(&mut env);
                let queue = r.queue.as_deref();
                let baseline = self.baseline(&bundle);
                let make = |ide: bool| {
                    let only = if queue.is_some() && ide { None } else { want.as_deref() };
                    config::configuration(&Config {
                        bundle: &bundle,
                        module: &module,
                        target_app: None,
                        only,
                        skip: &skip,
                        interop,
                        t,
                        scheme: &self.scheme,
                        opts: &self.opts,
                        baseline: baseline.clone(),
                        ide,
                        driven: queue.is_some(),
                    })
                };
                let (cfg, i) = self.session_config(&stem, &make, queue)?;
                session_env(&mut env, &mut res, cfg, &bundle, i.as_ref());
                if i.is_some() {
                    if let Some(q) = queue {
                        res.queue = Some(q.display().to_string());
                        env.insert("RUN_DESTINATION_DEVICE_NAME".into(), self.console_device.lock().unwrap().clone().unwrap_or(self.phone.clone()));
                    }
                } else if queue.is_some() && r.worker != Some(1) {
                    return Ok(None); // (no session for a later worker: the first one runs the tests)
                }
                ide = i;
                if let Some(i) = &ide {
                    ide_cleanup = Some((i.pid, i.log.clone()));
                }
                res.process = Some("xctest".into());
                res.runnable = Some(undv(&agent).into());
                main_exe = Some(undv(&agent).into());
                let largs = config::launch_words(&t.strs("CommandLineArguments"));
                let t_launch = super::now();
                let x = self.checked("spawn", json!({"path": agent, "args": largs, "env": env, "stdout": rel(&outf, &self.data)}), 60, "spawn")?;
                pid = x["pid"].as_i64();
                res.launch = Some(Launch { time: t_launch, duration: super::now() - t_launch, path: undv(&agent).into(), env, pid, args: largs, ..Default::default() });
                if let (Some(i), Some(p)) = (&ide, pid.filter(|&p| p > 0)) {
                    let _ = write_pidfile(&i.pidfile, p);
                }
                let exitf = outf.with_extension("out.exit");
                alive = Box::new(move || Ok(!exitf.exists()));
                bid = None;
            } else {
                let host_local = self.local(&t.s("TestHostPath").unwrap_or_default());
                let mut tapp = PathBuf::new();
                let mut tpath = String::new();
                if kind == "ui" {
                    anyhow::ensure!(self.dev.join("LaunchDaemons/com.apple.testmanagerd.plist").exists(),
                        "UI tests need testmanagerd, which this device was not booted with: turn on its xctest feature (x86sim aot --device {} features set xctest on, or MCP feature_set id=xctest) and restart it", self.phone);
                    tapp = self.local(&t.s("UITargetAppPath").unwrap_or_default());
                    let (b, p) = self.install(&tapp)?;
                    tbid = Some(b);
                    tpath = p;
                }
                let (b, host) = self.install(&host_local)?;
                if let Some(c) = &self.captures {
                    c.lock().unwrap().app = if kind == "ui" { tbid.clone() } else { Some(b.clone()) };
                }
                let exe = symbols::app_executable(&host_local);
                res.process = Some(file_name(&exe));
                res.runnable = Some(host_local.display().to_string());
                main_exe = Some(format!("/{}/{}", file_name(&host_local), file_name(&exe)));
                let bundle = super::targets::in_device(&self.subst(&t.s("TestBundlePath").unwrap_or_default(), Some(&host)));
                let mut env = self.environment(t, Some(&host), &products);
                base_env(&mut env);
                let baseline = self.baseline(&bundle);
                let mut shown = Env::new();
                let mut targs = vec![];
                if kind == "ui" {
                    // the environment Xcode launches the app under test with, then the scheme's
                    tenv = config::xcode_app_env(&dv(std::path::absolute(&tapp)?.parent().unwrap_or(Path::new("/"))), &self.a.scheme_env()).into_iter().collect();
                    for (k, v) in t.env("UITargetAppEnvironmentVariables") {
                        tenv.insert(k, self.subst(&v, Some(&host)));
                    }
                    shown = tenv.clone(); // (what Xcode passes, as its log shows it)
                                          // x86Sim's own libraries first: the app gets this list as is (its DYLD_* go as X86SIM_A64_GENV_*)
                    let sim: Vec<&str> = self.insert.split(':').filter(|x| !x.is_empty()).collect();
                    let ins: Vec<String> = sim.iter().map(|x| x.to_string()).chain(tenv["DYLD_INSERT_LIBRARIES"].split(':').filter(|x| !x.is_empty()).map(String::from)).collect();
                    tenv.insert("DYLD_INSERT_LIBRARIES".into(), ins.join(":"));
                    let pe = self.profile_env(&format!("{}-app", t.name));
                    tenv.extend(pe.clone());
                    shown.extend(pe);
                    // libsimshim: the app's standard output and error (Xcode's StandardOutputAndStandardError-<bid>.txt)
                    let appout = att.join("app-output");
                    let _ = std::fs::create_dir_all(&appout);
                    tenv.insert("X86SIM_XCTEST_APP_OUTPUT".into(), dv(&appout));
                    tenv.entry("OS_ACTIVITY_DT_MODE".into()).or_insert("YES".into());
                    genv(&mut tenv);
                    targs = t.strs("UITargetAppCommandLineArguments").iter().map(|x| self.subst(x, Some(&host))).collect();
                }
                let tenv_v: Vec<(String, String)> = tenv.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                let tb = tbid.clone().unwrap_or_default();
                let make = |ide: bool| {
                    let target_app = (kind == "ui").then_some((tpath.as_str(), tb.as_str(), targs.as_slice(), tenv_v.as_slice()));
                    config::configuration(&Config {
                        bundle: &bundle,
                        module: &module,
                        target_app,
                        only: want.as_deref(),
                        skip: &skip,
                        interop,
                        t,
                        scheme: &self.scheme,
                        opts: &self.opts,
                        baseline: baseline.clone(),
                        ide,
                        driven: false,
                    })
                };
                let (cfg, i) = self.session_config(&stem, &make, None)?;
                session_env(&mut env, &mut res, cfg, &bundle, i.as_ref());
                if let Some(i) = i.as_ref().filter(|_| kind == "ui") {
                    ide_apps = Some(IdeLaunches::start(self.dev.clone(), i.launch_dir.clone(), self.out.join(format!("{stem}.ide-launches.log"))));
                }
                ide = i;
                if let Some(i) = &ide {
                    ide_cleanup = Some((i.pid, i.log.clone()));
                }
                let mut args = config::launch_words(&t.strs("CommandLineArguments"));
                if rec.is_some() {
                    // XCTest takes no diagnostic screenshots while a screen recording is on; x86sim records the screen
                    // itself, so XCTest's own recording never starts: its DisableDiagnosticScreenshots does the same
                    args.extend(["-DisableDiagnosticScreenshots".into(), "YES".into()]);
                }
                let t_launch = super::now();
                // (a UI-test runner in the background, as Xcode 27.2 starts it)
                let mut kw = json!({"bundle": b, "env": env, "args": args, "stdout": rel(&outf, &self.data), "stderr": rel(&outf, &self.data), "terminate": true});
                if kind == "ui" {
                    kw["suspended"] = true.into();
                }
                let x = self.checked("launch", kw, 50, "launch")?;
                pid = x["pid"].as_i64();
                if let (Some(i), Some(p)) = (&ide, pid.filter(|&p| p > 0)) {
                    let _ = write_pidfile(&i.pidfile, p);
                }
                let ins = self.install_times.lock().unwrap().get(&crate::devlife::realpath(&host_local)).map(|x| vec![x.0, x.1]);
                let mut l = Launch { time: t_launch, duration: super::now() - t_launch, path: host_local.display().to_string(), bid: Some(b.clone()), env, pid, args, install: ins, target: None };
                if kind == "ui" {
                    parser.ui_bid = tbid.clone();
                    let tins = self.install_times.lock().unwrap().get(&crate::devlife::realpath(&tapp)).map(|x| vec![x.0, x.1]);
                    l.target = Some(LaunchTarget { path: tapp.display().to_string(), bid: tb.clone(), install: tins, env: shown });
                }
                res.launch = Some(l);
                let d = self.d.clone();
                let b2 = b.clone();
                alive = match pid.filter(|&p| p > 0) {
                    Some(p) => Box::new(move || Ok(crate::simctl::app_running_in(&d, p))),
                    None => Box::new(move || crate::simctl::pidof(&d, &b2, 0.5).map(|p| p.is_some()).map_err(|e| anyhow!(NoAnswer(format!("{e:#}"))))),
                };
                bid = Some(b);
                if let Some(i) = &ide {
                    let _ = wait_ide_authorized(i, &*alive, Duration::from_secs(10));
                } else {
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
            let label = format!(
                "{} - {} ({})",
                self.console_device.lock().unwrap().clone().unwrap_or(self.phone.clone()),
                res.process.clone().unwrap_or(name.clone()),
                pid.map_or("None".into(), |p| p.to_string())
            );
            let how = {
                let mut raw = Unmarked { f: std::fs::File::create(&log)?, keep: vec![] };
                let ilog = res.queue.as_ref().and(res.ide_log.clone());
                let driven = ilog.map(|l| move || std::fs::read_to_string(&l).unwrap_or_default().contains("shutdown ->"));
                let spin = &spin;
                let kill = pid.filter(|p| *p > 0).map(|p| {
                    move || {
                        self.spindump(p, spin);
                        let _ = self.req("kill", json!({"pid": p}), 60);
                    }
                });
                let caps = self.captures.as_ref();
                let rec_ref = &mut rec;
                let logp = outf.clone();
                let mut hook = |ev: &Ev, p: &Parser| match ev {
                    Ev::Started(k) => {
                        if let Some(rc) = rec_ref.as_mut() {
                            rc.start((p.tests[*k].class.clone(), p.tests[*k].name.clone()));
                        }
                    }
                    Ev::Ended(k) => {
                        if let Some(rc) = rec_ref.as_mut() {
                            rc.stop();
                        }
                        if let Some(c) = caps {
                            c.lock().unwrap().ended(&p.tests[*k], &logp);
                        }
                    }
                    Ev::FirstFailure(k) => {
                        if let Some(c) = caps {
                            c.lock().unwrap().failed(&p.tests[*k], &logp);
                        }
                    }
                };
                let locate = |c: &str, n: &str, x: bool| self.throw_site(&swt_issues, c, n, x);
                let ide_exit = ide.as_ref().map(|i| i.log.with_extension("log.exit"));
                let how = self.wait(
                    &mut parser,
                    &outf,
                    self.a.timeout,
                    &*alive,
                    &mut raw,
                    &label,
                    kill.as_ref().map(|k| k as &dyn Fn()),
                    &locate,
                    &swt_events,
                    driven.as_ref().map(|d| d as &dyn Fn() -> bool),
                    ide_exit.as_deref(),
                    &mut hook,
                );
                raw.finish();
                how?
            };
            ide_graceful_cleanup = how == "done";
            if let Some(ia) = ide_apps.take() {
                // each launch as Xcode logs it: what XCUIApplication's launchEnvironment and launchArguments added
                let mut ls = ia.finish();
                for l in &mut ls {
                    l.shown_env = Some(l.env.iter().filter(|(k, v)| tenv.get(*k) != Some(v) && !k.starts_with("X86SIM_") && !k.starts_with("DYLD_")).map(|(k, v)| (k.clone(), v.clone())).collect());
                }
                res.ide_launches = ls;
            }
            swt_read = true;
            parser.swift_testing(&swt_events, Some(&self.out.join(format!("{stem}.swt.jsonl"))), Some(&self.root), &self.sym);
            parser.issue_stacks(&swt_issues, Some(&self.out.join(format!("{stem}.issues.jsonl"))), Some(&self.root), &self.sym);
            match how {
                "timeout" => {
                    parser.finish(&format!("timed out after {} s", self.a.timeout as i64));
                    res.timed_out = Some(self.a.timeout);
                }
                "silent" => parser.finish(&format!("no output from the test process in {} s", start_silence() as i64)),
                "exited" | "ide_exited" => {
                    // Xcode's failure for the test that was running ("Crash: <process> at <frame>") and a relaunch of
                    // the ones left (run_relaunching)
                    let cur = parser.tests.iter().find(|x| x.result == "running").map(|c| format!("{}.{}", c.short_class(), c.swift_name()));
                    let hung = parser.hung.clone();
                    let site = if hung.is_some() { None } else { symbols::crash_site(&log, main_exe.as_deref(), &self.sym) };
                    let why = match (&hung, &cur) {
                        (Some(h), Some(_)) => format!("Test exceeded execution time allowance of {h}"),
                        (_, Some(w)) => format!("Crash: {} at {}", res.process.as_deref().unwrap_or("xctest"), site.unwrap_or(w.clone())),
                        _ => format!("the test process exited before XCTest finished (crash? see x86sim logs {})", bid.as_deref().unwrap_or("xctest")),
                    };
                    parser.finish(&why);
                    if !parser.tests.is_empty() {
                        res.crashed = true;
                        let now = super::now();
                        for x in &mut parser.tests {
                            for f in &mut x.failures {
                                if hung.is_some() && f.message.starts_with("Test exceeded execution time allowance") {
                                    f.crash = true; // (the hung test: its time until it was stopped; no file, line 1)
                                    x.stopped = Some(now);
                                } else if hung.is_none() && f.message.starts_with("Crash: ") && f.error.is_none() {
                                    f.crash = true; // (Xcode 27.2 keeps the crash's failure with its error)
                                    f.error = Some(coordinator_error(&f.message));
                                }
                            }
                        }
                        res.hung = hung;
                    }
                    res.planned = read_lines(&att.join("planned.txt")).into_iter().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
                }
                // stopped with a test that never ended: failed, not left "running"
                _ => parser.finish("the test did not finish before the test process was stopped"),
            }
            if let Some(b) = bid.as_ref().filter(|_| how != "exited") {
                let _ = self.req("terminate", json!({"bundle": b}), 60);
            } else if matches!(how, "timeout" | "silent" | "ide_exited") && pid.is_some_and(|p| p > 0) {
                let _ = self.req("kill", json!({"pid": pid}), 60); // (a logic test's xctest agent, still running)
            }
            if let Some(tb) = tbid.as_ref() {
                let _ = self.req("terminate", json!({"bundle": tb}), 60);
            }
            let enumerating = r.extra_env.iter().any(|(k, _)| k == "X86SIM_XCTEST_ENUMERATE");
            if parser.tests.is_empty() && how == "done" && res.queue.is_none() && r.rerun.is_none() {
                res.note = Some("no test matched (-only-testing: Target/Class/test, the target first)".into());
                eprintln!("x86sim test: {name}: {}", res.note.as_deref().unwrap_or(""));
            }
            if parser.tests.is_empty() && matches!(how, "exited" | "ide_exited") && !enumerating {
                // Xcode 27.2: a "System Failures" test ("XCTestDemo (60721) encountered an error"); no relaunch
                let proc_ = res.process.clone().unwrap_or("xctest".into());
                let p = pid.filter(|p| *p > 0).unwrap_or(0);
                let mut sf = SystemFailure {
                    name: format!("{proc_} ({p}) encountered an error"),
                    message: format!("The test runner crashed before establishing connection: {proc_}"),
                    time: super::now(),
                    error: None,
                };
                // (it called exit() or _exit(): libsimshim kept its status)
                let exit_code = std::fs::read_to_string(att.join(format!("exit-{}", pid.map_or("None".into(), |p| p.to_string()))))
                    .ok()
                    .and_then(|s| s.trim().parse::<i64>().ok());
                if let Some(code) = exit_code {
                    sf.message = format!("The test runner exited with code {code} before establishing connection.");
                    sf.error = Some(coordinator_error(&sf.message));
                }
                let inst = crate::instance::load(&self.dev);
                // Scope launchd exit lookup strictly to `p` and only when the runner exited on its own
                // (not when we terminated it after `ide_exited`), briefly waiting for launchd.log flush.
                let launchd_exit = if how == "exited" && p > 0 {
                    bid.as_deref().and_then(|b| {
                        for attempt in 0..3 {
                            if let Some(e) = crate::appstate::last_exit_for_pid(&crate::appstate::launchd_log(&inst), b, p as u32) {
                                return Some(e);
                            }
                            if attempt < 2 {
                                std::thread::sleep(Duration::from_millis(200));
                            }
                        }
                        None
                    })
                } else {
                    None
                };
                let abort = crate::appstate::abort_reason(&inst, &proc_, (p > 0).then_some(p as u32), Duration::from_secs(120));
                let log_text = std::fs::read_to_string(&log).unwrap_or_default();
                let log_bytes = log_text.len() as u64;
                let has_substantive_log = has_substantive_runner_log(&log_text);
                let ide_tail = ide.as_ref().and_then(|i| tail_nonempty_lines(&i.log, 6));
                let diag = PreConnectDiag {
                    has_exit_code: exit_code.is_some(),
                    has_abort_reason: abort.is_some(),
                    has_substantive_log,
                    launchd_how: launchd_exit.as_ref().map(|e| e.how.clone()),
                    ide_exited: how == "ide_exited",
                };
                let mut parts = vec![format!("how={how}"), format!("log_bytes={log_bytes}")];
                if let Some(c) = exit_code {
                    parts.push(format!("exit_code={c}"));
                }
                if let Some(e) = &launchd_exit {
                    parts.push(format!("launchd={}", e.how));
                }
                if let Some(a) = &abort {
                    parts.push(format!("abort={a}"));
                }
                if let Some(t) = &ide_tail {
                    parts.push(format!("ide={t}"));
                }
                let summary = parts.join(", ");
                res.pre_connect_diag = Some(summary.clone());
                res.pre_connect_retryable = should_retry_pre_connect_failure(&kind, r.launch.unwrap_or(0), ide.is_some(), &diag);
                parser.tests.push(Test {
                    class: "System Failures".into(),
                    name: sf.name.clone(),
                    identifier: sf.name.clone(),
                    result: "failed".into(),
                    duration: Some(0.0),
                    system: true,
                    started: Some(sf.time),
                    failures: vec![Issue::new(None, None, sf.message.clone())],
                    ..Default::default()
                });
                res.system_failure = Some(sf);
                if self.a.xcodebuild.is_none() || self.a.verbose {
                    eprintln!("x86sim test: {name}: the test process ended before any test ran ({summary}; see {})", log.display());
                }
            } else if parser.tests.is_empty() && how != "done" {
                res.error = Some(match how {
                    "timeout" => format!("no test started in {} s", self.a.timeout as i64),
                    "silent" => format!("the test process printed nothing in {} s after its launch", start_silence() as i64),
                    _ => format!("the test process ended before any test ran (see {})", log.display()),
                });
            }
            res.pid = pid;
            Ok(Some(()))
        })();
        match body {
            Ok(None) => return None,
            Ok(Some(())) => {}
            Err(e) => {
                res.error = Some(match e.downcast_ref::<NoAnswer>() {
                    Some(n) => format!("the device did not answer ({n})"),
                    None => format!("{e:#}"),
                });
                self.keep_partial(&mut parser, &mut res, swt_read, &swt_events, &swt_issues, &stem);
            }
        }
        if let Some((ip, lp)) = ide_cleanup {
            self.kill_ide(ip, &lp, ide_graceful_cleanup);
        }
        let mode = config::repetition(&self.opts, Some(t)).map(|x| x.name);
        parser.close(mode);
        if let Some(l) = res.ide_log.clone() {
            let dst = self.out.join(file_name(&l));
            if std::fs::copy(&l, &dst).is_ok() {
                res.ide_log = Some(dst.display().to_string());
            }
        }
        let mut tests = std::mem::take(&mut parser.tests);
        if !parser.rewrites.is_empty() {
            res.rewrites = Some(std::mem::take(&mut parser.rewrites));
        }
        // the UI tests' app, each launch (libsimshim): in launch order
        let appout = att.join("app-output");
        if appout.is_dir() {
            let mut outs: Vec<PathBuf> = std::fs::read_dir(&appout).into_iter().flatten().flatten().map(|e| e.path()).collect();
            outs.sort_by_key(|p| p.metadata().and_then(|m| m.modified()).ok());
            if !outs.is_empty() {
                let path = self.out.join(format!("{stem}.app.log"));
                static PID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^Standard output and standard error from \S+ with process ID (\d+)").unwrap());
                let mut text = String::new();
                let mut pids = vec![];
                for o in &outs {
                    let s = super::writer::read_text(o).unwrap_or_default();
                    pids.push(PID.captures(&s).and_then(|m| m[1].parse().ok()));
                    text += &s;
                }
                let _ = std::fs::write(&path, text);
                res.app_output = Some(AppOutput { bid: tbid.clone(), path: path.display().to_string(), pids });
            }
            let _ = std::fs::remove_dir_all(&appout);
        }
        // XCTest's debug log (libsimshim: Xcode's session log), after Xcode's first lines: the session, the device
        let sess = att.join("session.log");
        let session_log = self.out.join(format!("{stem}.session.log"));
        let stamp =
            |t: f64| format!("{}.{:03} x86sim[{}:{}]", super::strftime(t, "%H:%M:%S", false), (t * 1000.0) as i64 % 1000, std::process::id(), unsafe { libc::syscall(libc::SYS_gettid) } % 100000000);
        let now = super::now();
        let mut text = format!("{} Beginning test session {name} at {} on target {} ({})\n", stamp(t_wall), super::strftime(t_wall, "%Y-%m-%d %H:%M:%S", false), self.phone, self.rt);
        text += &format!("{} Test standard output and standard error is at {}\n", stamp(now), log.display());
        if let Some(d) = &res.pre_connect_diag {
            text += &format!("{} Early pre-connection runner exit diagnostics: {d}\n", stamp(now));
        }
        text += &super::writer::read_text(&sess).unwrap_or_default();
        let _ = std::fs::write(&session_log, text);
        let _ = std::fs::remove_file(&sess);
        res.session_log = Some(session_log.display().to_string());
        if let Some(ev) = &res.ide_events {
            // (IDE mode: the IDE's messages, not libsimshim's records)
            parser::ide_records(Path::new(ev), &att);
            parser::ide_issues(Path::new(ev), &mut tests);
        }
        res.attachments = Some(parser::attachments(&att, &mut tests));
        let hung_k = tests.iter().position(|x| x.failures.iter().any(|f| f.message.starts_with("Test exceeded execution time")));
        if let Some(k) = hung_k {
            let x = &mut tests[k];
            let began = x.started.or_else(|| parser.seen.get(&(x.class.clone(), x.name.clone())).copied());
            if let (None, Some(st), Some(b)) = (x.duration, x.stopped.take(), began) {
                x.duration = Some(super::round((st - b).max(0.0), 3)); // (until it was stopped)
            }
            if spin.exists() {
                // Xcode's spindump of a test past its allowance, on its failure ("<time>-Spindump.txt")
                let d = self.out.join("attachments").join(format!("{}.{}", x.short_class(), x.name));
                let _ = std::fs::create_dir_all(&d);
                let mt = spin.metadata().and_then(|m| m.modified()).ok().and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).map_or(super::now(), |d| d.as_secs_f64());
                let nm = format!("{}-Spindump.txt", super::strftime(mt, "%Y-%m-%d %H%M%S +0000", true));
                let dst = d.join(&nm);
                if super::move_file(&spin, &dst).is_ok() {
                    x.attachments.push(Attachment {
                        name: Some(nm),
                        path: dst.display().to_string(),
                        kind: Some("public.plain-text".into()),
                        from: Some("issue".into()),
                        lifetime: Some("keepAlways".into()),
                        ..Default::default()
                    });
                }
            }
        }
        let crashed_k = tests.iter().position(|x| x.failures.iter().any(|f| f.message.starts_with("Crash: ")));
        if let (Some(k), true) = (crashed_k, res.crashed) {
            // Xcode's crash report of it, attached to its failure
            let di = self.device_info();
            let proc_ = res.process.clone().unwrap_or("xctest".into());
            let os = symbols::ips_os(&self.plat, &di.version, &di.build);
            if let Some(ips) = symbols::crash_ips(&log, &proc_, pid, main_exe.as_deref(), &self.rtroot, &os, &di.code, &self.sym) {
                let x = &mut tests[k];
                let d = self.out.join("attachments").join(format!("{}.{}", x.short_class(), x.name));
                let _ = std::fs::create_dir_all(&d);
                let p = d.join(format!("{proc_}-{}.ips", super::strftime(super::now(), "%Y-%m-%d-%H%M%S", false)));
                if std::fs::write(&p, ips).is_ok() {
                    x.attachments.push(Attachment {
                        name: Some("kXCTAttachmentLegacyDiagnosticReportData".into()),
                        path: p.display().to_string(),
                        kind: Some("com.apple.ips".into()),
                        from: Some("issue".into()),
                        lifetime: Some("keepAlways".into()),
                        original_name: true,
                        ..Default::default()
                    });
                }
            }
        }
        if let Some(rc) = &mut rec {
            rc.keep(&self.out.join("attachments"), &t.s("SystemAttachmentLifetime").unwrap_or("deleteOnSuccess".into()), &mut tests);
        }
        res.duration = super::round(t0.elapsed().as_secs_f64(), 3);
        res.result = if tests.iter().any(|x| x.result == "failed") || res.error.is_some() { "failed" } else { "passed" }.into();
        res.tests = tests;
        if let Some(e) = res.error.as_ref().filter(|_| !r.extra_env.iter().any(|(k, _)| k == "X86SIM_XCTEST_ENUMERATE")) {
            eprintln!("x86sim test: {name}: {e}{}", if res.incomplete { format!("; incomplete run: the {} test results it had are kept", res.tests.len()) } else { String::new() });
        }
        Some(res)
    }

    /// A target's run, relaunched after its test process crashed or hung with the tests it had not run yet, as Xcode
    /// ("Restarting after unexpected exit, crash, or test timeout; ..."): the runs are one result (logs per launch)
    fn run_relaunching(&self, t: &Spec, base: &Run) -> Option<Target> {
        let mut next_launch = base.launch.unwrap_or(0);
        let mut r = self.run_target(t, base);
        if base.launch.unwrap_or(0) == 0 && r.as_ref().is_some_and(|x| x.pre_connect_retryable) {
            let diag = r.as_ref().and_then(|x| x.pre_connect_diag.as_deref()).unwrap_or("silent exit");
            if self.a.xcodebuild.is_none() || self.a.verbose {
                eprintln!(
                    "x86sim test: {}: transient cold-boot pre-connection runner exit ({diag}); resetting testmanagerd socket cache and retrying once...",
                    t.name
                );
            }
            *self.tm_sock.lock().unwrap() = None;
            let _ = crate::cancel::sleep(Duration::from_secs(1));
            if !crate::cancel::requested() {
                next_launch += 1;
                r = self.run_target(t, &Run { launch: Some(next_launch), ..base.clone() });
            }
        }
        let mut runs: Vec<Target> = r.clone().into_iter().collect();
        while let Some(last) = r.as_ref().filter(|x| x.crashed && !x.planned.is_empty() && runs.len() < 100) {
            // (planned names have no module: "-[CrashProbe testB_crash]")
            let done: BTreeSet<(String, String)> = runs.iter().flat_map(|q| q.tests.iter().map(|x| (x.short_class().to_string(), x.name.clone()))).collect();
            let left: Vec<String> = last.planned.iter().filter_map(|p| super::objc_test(p)).filter(|k| !done.contains(k)).map(|(c, n)| format!("{c}/{n}")).collect();
            if left.is_empty() && last.hung.is_none() {
                break; // (after a hang Xcode relaunches even with no test left)
            }
            if !self.quiet() {
                if last.hung.is_some() && self.a.xcodebuild.is_some() {
                    self.con.out(&format!(
                        "\n\n*** If you believe this error represents a bug, please attach the result bundle at {}\n",
                        self.a.result_bundle.as_ref().map(|b| std::path::absolute(b).unwrap_or(b.into()).display().to_string()).unwrap_or(self.out.display().to_string())
                    ));
                }
                // (printed as the relaunched process's tests begin)
                *self.restart_note.lock().unwrap() = Some("\nRestarting after unexpected exit, crash, or test timeout; summary will include totals from previous launches.\n".into());
            }
            // (Xcode relaunches with the run's own selection, the tests that ran skipped)
            let ran: BTreeSet<String> = runs.iter().flat_map(|q| q.tests.iter().map(|x| format!("{}/{}", x.short_class(), x.name))).collect();
            next_launch += 1;
            r = self.run_target(t, &Run { rerun: Some(left), rerun_skip: Some(ran.into_iter().collect()), launch: Some(next_launch), ..base.clone() });
            self.restart_note();
            if let Some(x) = &r {
                runs.push(x.clone());
            }
        }
        if runs.len() < 2 {
            return if runs.is_empty() { r } else { runs.pop() };
        }
        let mut res = runs.last().unwrap().clone(); // Xcode's action log: the last launch's process
        res.started = runs[0].started;
        res.tests = runs.iter().flat_map(|q| q.tests.clone()).collect();
        res.logs = runs.iter().filter_map(|q| q.log.clone()).collect();
        res.rewrites = Some(runs.iter().flat_map(|q| q.rewrites()).collect());
        res.launches = runs.iter().filter_map(|q| q.launch.clone()).collect();
        res.relaunched = true;
        res.attachments = Some(runs.iter().flat_map(|q| q.attachments().to_vec()).collect());
        res.duration = super::round(super::fsum(runs.iter().map(|q| q.duration)), 3);
        res.crashed = false;
        res.planned.clear();
        let errs: Vec<String> = runs.iter().filter_map(|q| q.error.clone()).collect();
        res.error = (!errs.is_empty()).then(|| errs.join("; "));
        res.result = if !errs.is_empty() || res.tests.iter().any(|x| x.result == "failed") { "failed" } else { "passed" }.into();
        Some(res)
    }

    /// -test-repetition-relaunch-enabled: each repetition a new test process; the runs kept per test as in-process
    /// repetitions (Xcode's verdicts)
    fn run_repeated(&self, t: &Spec) -> Option<Target> {
        let rep = config::repetition(&self.opts, Some(t));
        let relaunch = self.a.test_repetition_relaunch
            || (config::repetition(&self.opts, None).is_none() && t.dict("TestRepetitionPolicy").and_then(|p| p.get("XCTRepeatInNewRunnerProcess")).and_then(|v| v.as_boolean()) == Some(true));
        let Some(rep) = rep.filter(|_| relaunch) else {
            if self.a.parallel().unwrap_or(t.flag("ParallelizationEnabled")) {
                return self.run_parallel(t);
            }
            if self.class_reset_enabled() {
                return self.run_per_class_isolated(t);
            }
            return self.run_relaunching(t, &Run::default());
        };
        self.sel(t)?;
        if !self.quiet() && self.a.xcodebuild.is_none() && !self.noted.swap(true, Relaxed) {
            let total = rep.total;
            let mut note = match rep.mode {
                3 => format!("Running tests repeatedly {total} times."),
                1 => format!("Running tests multiple times until a failure occurs. Running tests repeatedly up to {total} times."),
                _ => format!("Retrying tests on failure. Running tests repeatedly up to {total} times."),
            };
            if rep.mode != 3 && self.a.test_iterations.is_none() {
                note += &format!(" Pass -test-iterations also to override the default of running up to {total} times.");
            }
            self.con.out(&note);
        }
        let mut runs: Vec<Target> = vec![];
        for k in 1..=rep.total {
            let Some(r) = self.run_target(t, &Run { iteration: Some(k), ..Default::default() }) else { break };
            let failed = r.tests.iter().any(|x| x.result == "failed");
            runs.push(r);
            if (rep.mode == 1 && failed) || (rep.mode == 2 && !failed) {
                break;
            }
        }
        let mut res = runs.first()?.clone();
        if runs.len() == 1 {
            return Some(res); // (one run: no repetitions to keep)
        }
        let mut tests: indexmap::IndexMap<(String, String), Test> = indexmap::IndexMap::new();
        for (k, r) in runs.iter().enumerate() {
            for x in &r.tests {
                let e = tests.entry((x.class.clone(), x.name.clone())).or_insert_with(|| Test { iterations: vec![], ..x.clone() });
                e.iterations.push(Iteration {
                    iteration: k as i64 + 1,
                    result: x.result.clone(),
                    duration: x.duration,
                    failures: x.failures.clone(),
                    expected_failures: x.expected_failures.clone(),
                    skip_message: x.skip_message.clone(),
                    started: x.started,
                });
            }
        }
        for x in tests.values_mut() {
            let results: Vec<&str> = x.iterations.iter().map(|i| i.result.as_str()).collect();
            x.result = if rep.mode == 2 {
                results.last().unwrap().to_string()
            } else if results.contains(&"failed") {
                "failed".into()
            } else {
                results.last().unwrap().to_string()
            };
            x.failures = x.iterations.iter().flat_map(|i| i.failures.clone()).collect();
            x.duration = Some(super::round(super::fsum(x.iterations.iter().map(|i| i.duration.unwrap_or(0.0))), 6));
            x.repetition = Some(Repetition { mode: Some(rep.name.into()), total: Some(rep.total), relaunch: true });
        }
        res.tests = tests.into_values().collect();
        res.duration = super::round(super::fsum(runs.iter().map(|r| r.duration)), 3);
        res.logs = runs.iter().filter_map(|r| r.log.clone()).collect();
        // each run as Xcode 27.2 keeps it: a launch, a "Test target" section and an Iteration-N diagnostics folder
        res.launches = runs.iter().filter_map(|r| r.launch.clone()).collect();
        res.runs = runs
            .iter()
            .map(|r| RunView {
                log: r.log.clone(),
                pid: r.pid,
                session_log: r.session_log.clone(),
                process: r.process.clone(),
                started: r.started,
                duration: Some(r.duration),
                rewrites: r.rewrites.clone(),
                tests: r.tests.clone(),
                launch: r.launch.clone(),
                attachments: r.attachments.clone(),
            })
            .collect();
        res.rewrites = Some(runs.iter().flat_map(|r| r.rewrites()).collect());
        res.result = if res.tests.iter().any(|x| x.result == "failed") || res.error.is_some() { "failed" } else { "passed" }.into();
        Some(res)
    }

    fn class_reset_enabled(&self) -> bool {
        self.a.class_reset
            || std::env::var("X86SIM_XCTEST_CLASS_RESET")
                .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    }

    fn perform_class_reset(&self, label: &str) {
        let cfg = ClassResetConfig::for_device(&self.dev);
        let driver = LiveClassResetDriver {
            dev: &self.dev,
            rtroot: &self.rtroot,
            d: &self.d,
            data: &self.data,
            work: &self.work,
        };
        match reset_between_classes(&cfg, &driver) {
            Ok(rep) => self.say(&format!(
                "class-reset before {label}: mode={} overlay={} daemons=[{}] removed={}f/{}d",
                rep.mode,
                rep.overlay_remounted,
                rep.flushed_daemons.join(","),
                rep.removed_files,
                rep.removed_dirs
            )),
            Err(e) => eprintln!("x86sim test: class-reset warning before {label}: {e:#}"),
        }
    }

    /// Runs each test class of target `t` sequentially with a full Seam C per-class state reset
    /// (`OverlayFS` upperdir reset or container scrub + `cfprefsd`/Keychain flush) between classes.
    fn run_per_class_isolated(&self, t: &Spec) -> Option<Target> {
        let sel = self.sel(t)?;
        if !sel.0.is_empty() {
            return self.run_relaunching(t, &Run::default());
        }
        // Prefer fast in-process Mach-O discovery; fall back to runtime enumeration when needed.
        let mut classes: Vec<String> = Vec::new();
        if let Ok(ids) = super::targets::discover_target_tests(t, &self.root) {
            for id in ids {
                let parts: Vec<&str> = id.split('/').collect();
                if parts.len() >= 2 {
                    let cls = super::short_class(parts[1]).to_string();
                    if !classes.contains(&cls) {
                        classes.push(cls);
                    }
                }
            }
        }
        if classes.is_empty() {
            let listing = self.work.join(format!("{}.classes-reset", safe_name(&t.name)));
            let quiet = self.quiet.swap(true, Relaxed);
            let r0 = self.run_target(
                t,
                &Run { worker: Some(0), extra_env: vec![("X86SIM_XCTEST_ENUMERATE".into(), dv(&listing))], ..Default::default() },
            );
            self.quiet.store(quiet, Relaxed);
            for f in r0.iter().flat_map(|r| [&r.log, &r.session_log]).flatten() {
                let _ = std::fs::remove_file(f);
            }
            for ln in read_lines(&listing) {
                if let Some(first) = ln.split_whitespace().next() {
                    let cls = super::short_class(first).to_string();
                    if !cls.is_empty() && !classes.contains(&cls) {
                        classes.push(cls);
                    }
                }
            }
        }
        if classes.len() <= 1 {
            return self.run_relaunching(t, &Run::default());
        }
        let t0 = Instant::now();
        let mut groups = Vec::with_capacity(classes.len());
        let mut runs = Vec::with_capacity(classes.len());
        for (idx, cls) in classes.into_iter().enumerate() {
            if crate::cancel::requested() {
                break;
            }
            if idx > 0 {
                self.perform_class_reset(&format!("{}/{cls}", t.name));
            }
            let g = vec![cls];
            let r = self.run_relaunching(t, &Run { worker: Some(idx + 1), classes: Some(g.clone()), ..Default::default() });
            groups.push(g);
            runs.push(r);
        }
        merge_workers(&groups, runs, t0)
    }

    /// Parallel testing (-parallel-testing-enabled YES, the .xctestrun's ParallelizationEnabled): the target's classes
    /// split over workers, each a test process of its own; logic tests at once (the IDE handing out the classes),
    /// tests hosted in an app on clones of the device
    fn run_parallel(&self, t: &Spec) -> Option<Target> {
        let sel = self.sel(t)?;
        if !sel.0.is_empty() {
            return self.run_target(t, &Run::default()); // (a selection of tests: they run as chosen, in one process)
        }
        if t.kind() == "logic" && self.ide_wanted() {
            if let Some(r) = self.run_driven(t) {
                return Some(r);
            }
        }
        let listing = self.work.join(format!("{}.classes", safe_name(&t.name)));
        let quiet = self.quiet.swap(true, Relaxed);
        let r0 = self.run_target(t, &Run { worker: Some(0), extra_env: vec![("X86SIM_XCTEST_ENUMERATE".into(), dv(&listing))], ..Default::default() });
        self.quiet.store(quiet, Relaxed);
        for f in r0.iter().flat_map(|r| [&r.log, &r.session_log]).flatten() {
            let _ = std::fs::remove_file(f); // the listing run's files: not a run
        }
        let classes: Vec<(String, i64)> =
            read_lines(&listing).iter().map(|l| l.split_whitespace().collect::<Vec<_>>()).filter(|r| r.len() >= 2).map(|r| (super::short_class(r[0]).to_string(), r[1].parse().unwrap_or(0))).collect();
        let n = self.a.parallel_workers.unwrap_or(2).max(1);
        // (xcodebuild runs a single class on a worker too: its console is the workers')
        if classes.is_empty() || ((classes.len() < 2 || n < 2) && self.a.xcodebuild.is_none()) {
            return self.run_target(t, &Run::default());
        }
        let mut groups: Vec<Vec<String>> = vec![vec![]; n.min(classes.len())];
        let mut load = vec![0i64; groups.len()];
        let mut sorted = classes.clone();
        sorted.sort_by_key(|c| -c.1); // the biggest classes first, each to the lightest worker
        for (c, k) in sorted {
            let i = load.iter().enumerate().min_by_key(|x| *x.1).map_or(0, |x| x.0);
            groups[i].push(c);
            load[i] += k;
        }
        let t0 = Instant::now();
        self.parallel_now.store(true, Relaxed);
        let runs: Vec<Option<Target>> = if t.kind() == "logic" {
            std::thread::scope(|s| {
                let hs: Vec<_> = groups.iter().enumerate().map(|(i, g)| s.spawn(move || self.run_target(t, &Run { worker: Some(i + 1), classes: Some(g.clone()), ..Default::default() }))).collect();
                hs.into_iter().map(|h| h.join().ok().flatten()).collect()
            })
        } else {
            self.run_on_clones(t, &groups)
        };
        self.parallel_now.store(false, Relaxed);
        merge_workers(&groups, runs, t0)
    }

    /// Parallel logic tests as Xcode 27.2 runs them ("test execution driven by the IDE"): xctest workers with IDE
    /// sessions of their own (host/ideagent's queue), the first one's groups handed out a group at a time; the next
    /// workers asked for once the groups are known. None when the first worker had no IDE session after all.
    fn run_driven(&self, t: &Spec) -> Option<Target> {
        let n = self.a.parallel_workers.unwrap_or(2).max(1);
        let q = self.work.join(format!("{}.queue", safe_name(&t.name)));
        let _ = std::fs::remove_dir_all(&q);
        std::fs::create_dir_all(&q).ok()?;
        let dev0 = self.console_device.lock().unwrap().clone();
        let clone = format!("Clone 1 of {}", self.phone);
        if dev0.is_none() {
            *self.console_device.lock().unwrap() = Some(clone.clone());
        }
        let t0 = Instant::now();
        self.parallel_now.store(true, Relaxed);
        let runs: Vec<Option<Target>> = std::thread::scope(|s| {
            let q1 = q.clone();
            let first = s.spawn(move || self.run_target(t, &Run { worker: Some(1), queue: Some(q1), ..Default::default() }));
            let end = Instant::now() + Duration::from_secs_f64(self.a.timeout);
            while !first.is_finished() && !q.join("groups.archive").exists() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(200));
            }
            let ngroups = read_lines(&q.join("groups.txt")).iter().filter(|x| !x.trim().is_empty()).count();
            let others: Vec<_> = (2..=n.min(ngroups))
                .map(|i| {
                    let qi = q.clone();
                    s.spawn(move || self.run_target(t, &Run { worker: Some(i), queue: Some(qi), ..Default::default() }))
                })
                .collect();
            std::iter::once(first).chain(others).map(|h| h.join().ok().flatten()).collect()
        });
        self.parallel_now.store(false, Relaxed);
        *self.console_device.lock().unwrap() = dev0;
        if runs[0].as_ref().is_none_or(|r| r.queue.is_none()) {
            return runs.into_iter().next().flatten(); // (no IDE session after all: worker 1 ran the tests itself)
        }
        let _ = std::fs::copy(q.join("log.txt"), self.out.join(format!("{}.log", file_name(&q))));
        // each worker's groups, from the scheduler's log ("<time> <pid> dispatch <group>")
        let mut given: HashMap<String, Vec<String>> = HashMap::new();
        let mut sched = vec![];
        static GROUP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\["?([^"\]]+)"#).unwrap());
        for ln in read_lines(&q.join("log.txt")) {
            let p: Vec<String> = ln.splitn(4, ' ').map(String::from).collect();
            if p.len() >= 3 {
                sched.push(p.clone());
            }
            if p.len() == 4 && p[2] == "dispatch" {
                given.entry(p[1].clone()).or_default().push(GROUP.captures(&p[3]).map_or(p[3].clone(), |m| m[1].to_string()));
            }
        }
        let groups: Vec<Vec<String>> = runs
            .iter()
            .map(|r| given.get(&r.as_ref().and_then(|r| r.pid).map_or("None".into(), |p| p.to_string())).into_iter().flatten().filter(|c| !c.starts_with("__SwiftTesting")).cloned().collect())
            .collect();
        if self.a.coverage {
            for r in runs.iter().skip(1).flatten().filter(|r| r.tests.is_empty()) {
                // (a worker that ran nothing: Xcode cancelled it while it bootstrapped, so no profile)
                if let Some(p) = r.pid {
                    for e in std::fs::read_dir(&self.profraw).into_iter().flatten().flatten() {
                        let n = e.file_name().to_string_lossy().into_owned();
                        if n.contains(&format!("-{p}")) && n.ends_with(".profraw") {
                            let _ = std::fs::remove_file(e.path());
                        }
                    }
                }
            }
        }
        let name = self.console_device.lock().unwrap().clone().unwrap_or(clone);
        let runs: Vec<Option<Target>> = runs
            .into_iter()
            .map(|r| {
                r.map(|mut r| {
                    r.device_name = Some(name.clone());
                    r
                })
            })
            .collect();
        let mut res = merge_workers(&groups, runs, t0)?;
        res.schedule = sched;
        res.schedule_groups = read_lines(&q.join("groups.txt")).into_iter().filter(|x| !x.trim().is_empty()).collect();
        res.driven = true;
        Some(res)
    }

    /// Workers of a target hosted in an app: the first on this device, the others on clones of it (booted phones of the
    /// same model and OS from an x86sim pool of this device's, leased for this run, stopped after it)
    fn run_on_clones(&self, t: &Spec, groups: &[Vec<String>]) -> Vec<Option<Target>> {
        let model = std::fs::read_to_string(self.dev.join("model")).map(|s| s.trim().to_string()).unwrap_or_default();
        let ver = self.rt.split('-').nth(1).unwrap_or("").to_string();
        let pool = format!("xct-{}", self.phone.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '-' }).collect::<String>());
        let mut clones: Vec<String> = vec![];
        // --parallel-clones-only: every worker on a clone, as Xcode (the device itself runs none)
        let want = if self.a.parallel_clones_only { groups.len() } else { groups.len() - 1 };
        if want > 0 && !model.is_empty() {
            let _ = crate::pool::up(&pool, want, &crate::pool::UpOpts { model: model.clone(), os: ver.clone(), preset: None, reserve_mb: 0.0, force: false, watch: None, from: None }, &mut |_| {});
            for _ in 0..want {
                let o = crate::pool::TakeOpts {
                    holder: format!("cli:{}", std::env::var("USER").unwrap_or_default()),
                    holder_pid: Some(std::process::id()),
                    ttl_s: 0,
                    reset: "apps".into(),
                    wait_s: 120,
                    ..Default::default()
                };
                match crate::pool::take(&pool, &o).ok().map(|t| t.phone).filter(|n| super::device_path(n).is_some()) {
                    Some(n) => clones.push(n),
                    None => break,
                }
            }
        }
        if groups.len() > 1 && clones.is_empty() {
            self.say(&format!("x86sim test: no clone of {} could be booted: the workers run here one after another", self.phone));
        }
        let work = super::scratch(&format!("workers-{}", crate::simctl::rand_hex(8)));
        let _ = std::fs::create_dir_all(&work);
        let on_clone = |i: usize, name: &str, g: &[String]| -> Option<Target> {
            let js = work.join(format!("{i}.json"));
            let label = format!("Clone {i} of {}", self.phone);
            let mut cmd = super::args::strip_args(
                &self.a.argv,
                &["--also-on", "--result-bundle", "--json", "--junit", "--out", "--only-testing", "--skip-testing", "--parallel-workers", "--max-concurrent-destinations"],
                &["--parallel-testing", "--multi-child", "--record-baselines"],
            );
            cmd.retain(|x| !x.starts_with("-only-testing:") && !x.starts_with("-skip-testing:"));
            cmd.extend([
                "--parallel-testing=NO".into(),
                "--json".into(),
                js.display().to_string(),
                "--out".into(),
                self.out.join(format!("clone{i}")).display().to_string(),
                "--console-device".into(),
                label.clone(),
                "--worker-child".into(),
            ]);
            for c in g {
                cmd.extend(["--only-testing".into(), format!("{}/{c}", t.name)]);
            }
            let _ = crate::aot::tool("ctl").arg("test").args(&cmd).env("X86SIM_DEVICE", super::device_path(name)?).status();
            let s: Value = serde_json::from_slice(&std::fs::read(&js).ok()?).ok()?;
            let mut r: Target = serde_json::from_value(s["targets"].as_array()?.iter().find(|r| r["name"] == t.name.as_str())?.clone()).ok()?;
            r.device_name = Some(label); // (the scheduling log's worker: "Clone 1 of <phone>")
            Some(r)
        };
        let here = if self.a.parallel_clones_only && !clones.is_empty() { 0 } else { 1 };
        let mut runs: Vec<Option<Target>> = std::thread::scope(|s| {
            let hs: Vec<_> = clones
                .iter()
                .enumerate()
                .filter(|(i, _)| i + here < groups.len())
                .map(|(i, name)| {
                    let g = &groups[i + here];
                    let oc = &on_clone;
                    s.spawn(move || oc(i + 1, name, g))
                })
                .collect();
            let mut runs = if here == 1 { vec![self.run_target(t, &Run { worker: Some(1), classes: Some(groups[0].clone()), ..Default::default() })] } else { vec![] };
            runs.extend(hs.into_iter().map(|h| h.join().ok().flatten()));
            runs
        });
        for (i, g) in groups.iter().enumerate().skip(clones.len() + here) {
            if self.class_reset_enabled() {
                self.perform_class_reset(&format!("{}/group-{}", t.name, i + 1));
            }
            runs.push(self.run_target(t, &Run { worker: Some(i + 1), classes: Some(g.clone()), ..Default::default() }));
            // (no clone for them)
        }
        for name in &clones {
            let _ = crate::pool::release(&pool, name, Some("none")); // (stopped next: no reset racing the stop)
        }
        if !clones.is_empty() {
            let _ = crate::pool::down(&pool, false, false, &mut |_| {}); // Xcode deletes its clones: the phones stop
        }
        let _ = std::fs::remove_dir_all(&work);
        runs
    }

    /// xcodebuild -enumerate-tests: each selected target's tests (libsimshim lists XCTest's classes and tests,
    /// libsimswt Swift Testing's), enabled or not by the selection, sorted by name as Xcode 27.2; nothing runs
    fn enumerate(&self, targets: &[Spec], t0: f64) -> Summary {
        let mut tree: Vec<EnumNode> = vec![];
        for t in targets {
            let Some((only, skip)) = self.sel(t) else { continue };
            let listing = self.work.join(format!("{}.tests", safe_name(&t.name)));
            let swt_listing = listing.with_extension("tests.swt");
            let mut env = vec![("X86SIM_XCTEST_ENUMERATE".to_string(), dv(&listing))];
            if self.swt.is_some() {
                env.push(("X86SIM_SWT_LIST".into(), dv(&swt_listing)));
            }
            // (xcodebuild shows what the listing processes print; x86sim test alone keeps quiet)
            let quiet = self.quiet.load(Relaxed);
            self.quiet.store(quiet || self.a.xcodebuild.is_none(), Relaxed);
            let r0 = self.run_target(t, &Run { rerun: Some(vec![]), extra_env: env, ..Default::default() });
            self.quiet.store(quiet, Relaxed);
            self.enum_diag.lock().unwrap().push(EnumDiag {
                name: t.name.clone(),
                log: r0.as_ref().and_then(|r| r.log.clone()),
                session_log: r0.as_ref().and_then(|r| r.session_log.clone()),
                started: r0.as_ref().and_then(|r| r.started),
            });
            let norm = |x: &str| x.strip_suffix("()").unwrap_or(x).to_string();
            let matches = |ids: &[String], path: &[String]| {
                ids.iter().any(|i| {
                    let p: Vec<String> = i.split('/').filter(|x| !x.is_empty()).map(norm).collect();
                    !p.is_empty() && p.len() <= path.len() && path[..p.len()].iter().map(|x| norm(x)).collect::<Vec<_>>() == p
                })
            };
            #[derive(Default)]
            struct N {
                kind: String,
                children: std::collections::BTreeMap<String, N>,
                disabled: Option<bool>,
            }
            let mut root = N::default();
            let add = |path: &[String], kind: &str, root: &mut N| {
                let mut node = root;
                for (k, part) in path.iter().enumerate() {
                    let last = k + 1 == path.len();
                    node = node.children.entry(part.clone()).or_insert_with(|| N {
                        kind: if last {
                            kind.into()
                        } else if k == 0 {
                            "class".into()
                        } else {
                            "suite".into()
                        },
                        ..Default::default()
                    });
                }
                if node.children.is_empty() {
                    node.disabled = Some((!only.is_empty() && !matches(&only, path)) || matches(&skip, path));
                }
            };
            for r in read_lines(&listing) {
                let r: Vec<&str> = r.split_whitespace().collect();
                if r.is_empty() {
                    continue;
                }
                let (full, cls) = (r[0], super::short_class(r[0]).to_string());
                for x in r.iter().skip(2) {
                    add(&[cls.clone(), format!("{x}{}", if full.contains('.') { "()" } else { "" })], "test", &mut root);
                }
            }
            let mods: BTreeSet<&String> = std::iter::once(&t.name).chain(&t.modules).collect();
            static LOC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\.swift:\d+:\d+$").unwrap());
            for l in read_lines(&swt_listing) {
                let Ok(j) = serde_json::from_str::<Value>(&l) else { continue };
                if j["kind"] != "test" || !j["payload"].is_object() {
                    continue;
                }
                let p = &j["payload"];
                let mut comps: Vec<String> = p["id"].as_str().unwrap_or("").split('/').filter(|c| !c.is_empty()).map(String::from).collect();
                if comps.last().is_some_and(|c| LOC.is_match(c)) {
                    comps.pop(); // (a function's id ends with its source location)
                }
                let Some((m, rest)) = comps.first().and_then(|c| c.split_once('.')).map(|(a, b)| (a.to_string(), b.to_string())) else { continue };
                if !mods.contains(&m) {
                    continue;
                }
                comps[0] = rest;
                if p["kind"] == "suite" {
                    let mut node = &mut root;
                    for (k, part) in comps.iter().enumerate() {
                        node = node.children.entry(part.clone()).or_insert_with(|| N { kind: if k == 0 { "class".into() } else { "suite".into() }, ..Default::default() });
                    }
                } else {
                    add(&comps, "test", &mut root);
                }
            }
            fn finish(name: &str, n: &N) -> EnumNode {
                let kids: Vec<EnumNode> = n.children.iter().map(|(k, c)| finish(k, c)).collect();
                let disabled = if kids.is_empty() { n.disabled.unwrap_or(false) } else { kids.iter().all(|c| c.disabled == Some(true)) };
                EnumNode { name: name.into(), kind: n.kind.clone(), children: if n.kind == "test" && kids.is_empty() { None } else { Some(kids) }, disabled: Some(disabled) }
            }
            tree.push(EnumNode { name: t.name.clone(), kind: "target".into(), children: Some(root.children.iter().map(|(k, c)| finish(k, c)).collect()), disabled: None });
        }
        tree.sort_by(|a, b| a.name.cmp(&b.name));
        let info = self.a.xctestrun.as_deref().map(|x| super::writer::xctestrun_info(Some(x), Some(&self.root))).unwrap_or_default();
        let mut s = self.summary(vec![], t0);
        s.result = "passed".into();
        s.enumeration_diagnostics = std::mem::take(&mut *self.enum_diag.lock().unwrap());
        s.enumeration = Some(Enumeration {
            plan: info.plan.or(info.scheme).or(info.project).or(self.a.spm_project.clone()).unwrap_or("Tests".into()),
            targets: tree,
            style: self.a.enumeration_style.clone(),
            format: self.a.enumeration_format.clone(),
            output: Some(self.a.enumeration_output.clone()),
        });
        s
    }

    pub fn summary(&self, results: Vec<Target>, t0: f64) -> Summary {
        let ok = !results.is_empty() && results.iter().all(|r| r.result == "passed");
        Summary {
            phone: Some(self.phone.clone()),
            device: Some(self.dev.display().to_string()),
            runtime: Some(self.rt.clone()),
            platform: self.plat.clone(),
            started: super::strftime(t0, "%Y-%m-%dT%H:%M:%S", false),
            started_unix: super::round(t0, 3),
            duration: super::round(super::now() - t0, 3),
            result: if ok { "passed" } else { "failed" }.into(),
            counts: Counts::of(results.iter().flat_map(|r| r.tests.iter())),
            out: self.out.display().to_string(),
            targets: results,
            xctestrun: Some(self.a.xctestrun.as_ref().map(|x| std::path::absolute(x).unwrap_or(x.into()).display().to_string())),
            ..Default::default()
        }
    }

    /// The run of the targets on this device: its summary
    pub fn run(&mut self, root: &Path, mut targets: Vec<Spec>) -> Result<Summary> {
        self.root = root.into();
        let src = super::targets::find_platform(self.p.name, self.a.platform.as_deref())?;
        self.platforms = super::targets::thin_platform(&src, self.p)?;
        self.pdev = self.platforms.join(format!("{}.platform/Developer", self.p.name));
        self.swt = if std::env::var_os("X86SIM_XCTEST_NO_SWT").is_some() { None } else { super::targets::simswt(&src, self.p) };
        if !self.a.target.is_empty() {
            targets.retain(|t| self.a.target.contains(&t.name));
            anyhow::ensure!(!targets.is_empty(), crate::exit::fail(2, format!("x86sim test: no test target named {}", self.a.target.join(", "))));
        }
        // a test plan's configurations (-only-test-configuration / -skip-test-configuration)
        if !self.a.only_test_configuration.is_empty() {
            targets.retain(|t| t.config.as_ref().is_some_and(|c| self.a.only_test_configuration.contains(c)));
        }
        if !self.a.skip_test_configuration.is_empty() {
            targets.retain(|t| !t.config.as_ref().is_some_and(|c| self.a.skip_test_configuration.contains(c)));
        }
        anyhow::ensure!(!targets.is_empty(), crate::exit::fail(2, "x86sim test: no test configuration left to run"));
        let multi = targets.iter().map(|t| t.config.clone()).collect::<BTreeSet<_>>().len() > 1;
        for t in &mut targets {
            t.multi = multi;
        }
        self.names = targets.iter().flat_map(|t| std::iter::once(t.name.clone()).chain(t.modules.clone())).collect();
        self.scheme = self.scheme_info(&targets);
        let loc = config::locale_args(self.a.test_language.as_deref(), self.a.test_region.as_deref(), &self.data);
        if !loc.is_empty() {
            for t in &mut targets {
                let add = |t: &mut Spec, k: &str| {
                    let mut v = t.strs(k);
                    v.extend(loc.iter().cloned());
                    t.d.insert(k.into(), plist::Value::Array(v.into_iter().map(plist::Value::String).collect()));
                };
                add(t, "CommandLineArguments");
                if t.d.contains_key("UITargetAppPath") {
                    add(t, "UITargetAppCommandLineArguments"); // (and the app a UI test launches)
                }
            }
        }
        let t0 = super::now();
        let err = config::start_error(self.a.xcodebuild.is_some(), &self.a.only_testing, &self.names);
        if err.is_none() && self.a.enumerate_tests {
            return Ok(self.enumerate(&targets, t0));
        }
        if let Some(e) = err {
            // xcodebuild's: nothing runs, the bundle's action "failed to start" with the error
            let mut s = self.summary(vec![], t0);
            s.start_error = Some(e.clone());
            s.error = Some(e);
            return Ok(s);
        }
        self.captures = self.a.capture_on_failure.as_deref().and_then(|d| Captures::new(d, &self.dev, &self.phone)).map(Mutex::new);
        let mut results = vec![];
        for t in &targets {
            if crate::cancel::requested() {
                break;
            }
            results.extend(self.run_repeated(t));
        }
        if let Some(c) = &self.captures {
            c.lock().unwrap().finish();
        }
        let cov = self.a.coverage.then(|| {
            let inc = super::coverage::report_products(self.a.xctestrun.as_deref());
            super::coverage::collect(&self.profraw, &self.root, &self.out.join("coverage"), &mut |l| self.say(l), inc.as_deref())
        });
        let _ = std::fs::remove_dir_all(&self.work);
        let mut s = self.summary(results, t0);
        s.coverage = cov;
        Ok(s)
    }
}

/// The parallel workers' runs (each worker's classes in groups) as the target's one result
fn merge_workers(groups: &[Vec<String>], runs: Vec<Option<Target>>, t0: Instant) -> Option<Target> {
    let (groups, runs): (Vec<&Vec<String>>, Vec<Target>) = groups.iter().zip(runs).filter_map(|(g, r)| r.map(|r| (g, r))).unzip();
    let mut res = runs.first()?.clone();
    let mut mine: Vec<(usize, &Test)> = runs.iter().enumerate().flat_map(|(k, r)| r.tests.iter().map(move |x| (k, x))).collect();
    mine.sort_by(|a, b| a.1.started.unwrap_or(0.0).partial_cmp(&b.1.started.unwrap_or(0.0)).unwrap_or(std::cmp::Ordering::Equal));
    res.tests = mine.iter().map(|x| x.1.clone()).collect();
    res.attachments = Some(runs.iter().flat_map(|r| r.attachments().to_vec()).collect());
    res.logs = runs.iter().filter_map(|r| r.log.clone()).collect();
    res.rewrites = Some(runs.iter().flat_map(|r| r.rewrites()).collect());
    // each worker: its classes, its process, its output, its tests (indexes into the target's), its launch
    res.workers = groups
        .iter()
        .zip(&runs)
        .enumerate()
        .map(|(w, (g, r))| Worker {
            classes: (*g).clone(),
            pid: r.pid,
            log: r.log.clone(),
            device: r.device_name.clone(),
            session_log: r.session_log.clone(),
            process: r.process.clone(),
            started: r.started,
            duration: Some(r.duration),
            rewrites: r.rewrites.clone(),
            tests: mine.iter().enumerate().filter(|(_, x)| x.0 == w).map(|(i, _)| i).collect(),
        })
        .collect();
    if runs.iter().all(|r| r.launch.is_some()) {
        res.launches = runs.iter().filter_map(|r| r.launch.clone()).collect();
    }
    res.duration = super::round(t0.elapsed().as_secs_f64(), 3);
    let errs: Vec<String> = runs.iter().filter_map(|r| r.error.clone()).collect();
    res.error = (!errs.is_empty()).then(|| errs.join("; "));
    res.result = if !errs.is_empty() || res.tests.iter().any(|x| x.result == "failed") { "failed" } else { "passed" }.into();
    Some(res)
}

/// The test process's configuration and bundle; with an IDE session (Xcode's: the configuration comes from the IDE,
/// the runner names the session) its identifier, and its files in the results
fn session_env(env: &mut Env, res: &mut Target, cfg: String, bundle: &str, ide: Option<&Ide>) {
    env.insert("XCTestConfigurationFilePath".into(), cfg);
    env.insert("XCTestBundlePath".into(), bundle.into());
    if let Some(i) = ide {
        env.insert("XCTestSessionIdentifier".into(), i.uuid.clone());
        env.insert("XCTestConfigurationFilePath".into(), String::new());
        res.ide_events = Some(i.events.display().to_string());
        res.ide_log = Some(i.log.display().to_string());
    }
}

/// Xcode's error of a test process that ended (crashed, exited) under it
fn coordinator_error(msg: &str) -> ErrorInfo {
    ErrorInfo { domain: "XCTHTestOperationCoordinatorErrorDomain".into(), code: 5, user_info: Some([("NSLocalizedDescription".to_string(), Value::from(msg))].into_iter().collect()) }
}

/// DYLD_* variables also as X86SIM_A64_GENV_* (the translator hands them to the guest as they are)
fn genv(env: &mut Env) {
    let d: Vec<(String, String)> = env.iter().filter(|(k, _)| k.starts_with("DYLD_")).map(|(k, v)| (format!("X86SIM_A64_GENV_{k}"), v.clone())).collect();
    env.extend(d);
}

/// a path relative to the device's data dir (the openurl service's stdout / stderr paths)
fn rel(p: &Path, data: &Path) -> String {
    p.strip_prefix(data).map(|r| r.display().to_string()).unwrap_or_else(|_| p.display().to_string())
}

fn uuid4() -> String {
    let h = crate::simctl::rand_hex(32).to_uppercase();
    format!("{}-{}-4{}-{}{}-{}", &h[..8], &h[8..12], &h[13..16], ["8", "9", "A", "B"][(h.as_bytes()[16] % 4) as usize], &h[17..20], &h[20..32])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unmarked() {
        let mut u = Unmarked { f: Vec::new(), keep: vec![] };
        u.write(b"a XCTestOutput");
        u.write(b"Barrierb\nXCTest");
        u.finish();
        assert_eq!(String::from_utf8(u.f).unwrap(), "a b\nXCTest");
    }

    #[test]
    fn write_pidfile_writes_atomically_with_newline_and_no_leftover_tmp() {
        let dir = std::env::temp_dir().join(format!("x86sim-xctest-pidfile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pf = dir.join("iosAppUITests.ide.pid");
        write_pidfile(&pf, 2398).unwrap();
        assert_eq!(std::fs::read_to_string(&pf).unwrap(), "2398\n");
        assert!(!pf.with_extension("pid.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn has_substantive_runner_log_ignores_benign_shim_banners_only() {
        assert!(!has_substantive_runner_log(""));
        assert!(!has_substantive_runner_log(
            "DYLD_SHARED_REGION=avoid not supported for simulator\nsimshim: XCTest records to /tmp/att\nsimshim: direct vkmtl hooked\n"
        ));
        assert!(has_substantive_runner_log(
            "simshim: XCTest records to /tmp/att\narm64host: signal 11 (SIGSEGV) at 0x0\n"
        ));
        assert!(has_substantive_runner_log("dyld[123]: Library not loaded: @rpath/Foo.framework/Foo\n"));
    }

    #[test]
    fn parse_ide_auth_state_distinguishes_pending_retry_failure_and_success() {
        assert_eq!(parse_ide_auth_state("ready UUID\nrunner pid 2398\n"), IdeAuthState::Pending);
        // Attempt 1 failed and is retrying -> must stay Pending, NOT Authorized!
        assert_eq!(
            parse_ide_auth_state("ready UUID\nrunner pid 2398\nauthorize -> (null) Error Domain=XCTest Code=1\nauthorize attempt 1/3 failed for pid 2398; retrying...\n"),
            IdeAuthState::Pending
        );
        assert_eq!(
            parse_ide_auth_state("ready UUID\nrunner pid 2398\nauthorize -> timed out after 30s\nauthorize attempt 1/3 failed for pid 2398; retrying...\n"),
            IdeAuthState::Pending
        );
        assert_eq!(
            parse_ide_auth_state("ready UUID\nrunner pid 2398\nauthorize -> 0 \n"),
            IdeAuthState::Pending
        );
        // Error messages containing "not authorized " / "unauthorized " or bare "authorize -> " must NOT match Authorized (darwinkit#115).
        assert_eq!(
            parse_ide_auth_state("ready UUID\nrunner pid 2398\nerror: client is not authorized for test session\n"),
            IdeAuthState::Pending
        );
        assert_eq!(
            parse_ide_auth_state("ready UUID\nrunner pid 2398\nerror: unauthorized request\nauthorize failed for pid 2398\n"),
            IdeAuthState::Failed
        );
        assert_eq!(
            parse_ide_auth_state("ready UUID\nrunner pid 2398\nauthorize -> \n"),
            IdeAuthState::Pending
        );
        assert_eq!(
            parse_ide_auth_state("ready UUID\nrunner pid 2398\nauthorized not-a-pid\n"),
            IdeAuthState::Pending
        );
        // Attempt 2 succeeded -> Authorized!
        assert_eq!(
            parse_ide_auth_state("ready UUID\nrunner pid 2398\nauthorize -> (null) Error\nauthorize -> 1 \nauthorized 2398\n"),
            IdeAuthState::Authorized
        );
        // Legacy ideagent success line without `authorized <pid>`
        assert_eq!(
            parse_ide_auth_state("ready UUID\nrunner pid 2398\nauthorize -> 1 \n"),
            IdeAuthState::Authorized
        );
        // Definitive failure lines -> Failed!
        assert_eq!(
            parse_ide_auth_state("ready UUID\nrunner pid 2398\nauthorize failed for pid 2398\n"),
            IdeAuthState::Failed
        );
        assert_eq!(
            parse_ide_auth_state("ready UUID\ncontrol connection closed before runner pid arrived\n"),
            IdeAuthState::Failed
        );
    }

    #[test]
    fn should_retry_pre_connect_failure_guards_against_real_crashes_and_explicit_exits() {
        let silent_sigkill = PreConnectDiag {
            has_exit_code: false,
            has_abort_reason: false,
            has_substantive_log: false,
            launchd_how: Some("SIGKILL | sent by runningboardd[42]".into()),
            ide_exited: false,
        };
        // Cold-boot UI/hosted silent SIGKILL, SIGTERM, unknown, or dead ideagent retries once.
        assert!(should_retry_pre_connect_failure("ui", 0, true, &silent_sigkill));
        assert!(should_retry_pre_connect_failure("hosted", 0, true, &silent_sigkill));
        assert!(should_retry_pre_connect_failure("ui", 0, true, &PreConnectDiag { ide_exited: true, ..Default::default() }));
        assert!(should_retry_pre_connect_failure("ui", 0, true, &PreConnectDiag::default()));

        // Never retries more than once, without IDE session, or for logic tests.
        assert!(!should_retry_pre_connect_failure("ui", 1, true, &silent_sigkill));
        assert!(!should_retry_pre_connect_failure("ui", 0, false, &silent_sigkill));
        assert!(!should_retry_pre_connect_failure("logic", 0, true, &silent_sigkill));

        // Never retries explicit exit(N), dyld/translator abort, substantive output, or fatal crash signals.
        assert!(!should_retry_pre_connect_failure("ui", 0, true, &PreConnectDiag { has_exit_code: true, ..silent_sigkill.clone() }));
        assert!(!should_retry_pre_connect_failure("ui", 0, true, &PreConnectDiag { has_abort_reason: true, ..silent_sigkill.clone() }));
        assert!(!should_retry_pre_connect_failure("ui", 0, true, &PreConnectDiag { has_substantive_log: true, ..silent_sigkill.clone() }));
        for non_retryable in ["exit(3)", "SIGSEGV", "SIGABRT", "SIGBUS", "SIGILL"] {
            assert!(
                !should_retry_pre_connect_failure(
                    "ui",
                    0,
                    true,
                    &PreConnectDiag { launchd_how: Some(non_retryable.into()), ..Default::default() }
                ),
                "must not retry {non_retryable}"
            );
        }
    }

    #[test]
    fn tail_nonempty_lines_returns_compact_diagnostic_tail() {
        let dir = std::env::temp_dir().join(format!("x86sim-xctest-tail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("ide.log");
        std::fs::write(&f, "\nline1\n  \nline2\nline3\nline4\n").unwrap();
        assert_eq!(tail_nonempty_lines(&f, 2).as_deref(), Some("line3 | line4"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct MockResetDriver {
        mounted: AtomicBool,
        flushed: Mutex<Vec<String>>,
        unmounts: Mutex<Vec<PathBuf>>,
        remounts: Mutex<Vec<(PathBuf, PathBuf, PathBuf, PathBuf, bool)>>,
    }

    impl MockResetDriver {
        fn new(mounted: bool) -> Self {
            Self {
                mounted: AtomicBool::new(mounted),
                flushed: Mutex::new(vec![]),
                unmounts: Mutex::new(vec![]),
                remounts: Mutex::new(vec![]),
            }
        }
    }

    impl ClassResetDriver for MockResetDriver {
        fn flush_daemon(&self, daemon: &str) -> Result<bool> {
            self.flushed.lock().unwrap().push(daemon.to_string());
            Ok(true)
        }
        fn is_mounted(&self, _target: &Path) -> bool {
            self.mounted.load(Relaxed)
        }
        fn unmount_overlay(&self, target: &Path) -> Result<bool> {
            self.unmounts.lock().unwrap().push(target.to_path_buf());
            self.mounted.store(false, Relaxed);
            Ok(true)
        }
        fn remount_overlay(
            &self,
            lower: &Path,
            upper: &Path,
            work: &Path,
            target: &Path,
            userxattr: bool,
        ) -> Result<bool> {
            self.mounted.store(true, Relaxed);
            self.remounts.lock().unwrap().push((
                lower.to_path_buf(),
                upper.to_path_buf(),
                work.to_path_buf(),
                target.to_path_buf(),
                userxattr,
            ));
            Ok(true)
        }
    }

    #[test]
    fn class_reset_flushes_all_four_daemons_and_app_data_while_preserving_system_prefs() {
        let dir = std::env::temp_dir().join(format!("x86sim-class-reset-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let data = dir.join("data");
        std::fs::create_dir_all(data.join("Library/Preferences")).unwrap();
        std::fs::create_dir_all(data.join("Library/Keychains")).unwrap();
        std::fs::create_dir_all(data.join("Containers/Data/Application/APP1/Documents")).unwrap();
        std::fs::create_dir_all(data.join("Containers/Data/Application/APP1/Library/Caches")).unwrap();
        std::fs::create_dir_all(data.join("Containers/Bundle/Application/APP1/Demo.app")).unwrap();

        std::fs::write(data.join("Library/Preferences/com.apple.SpringBoard.plist"), "sys").unwrap();
        std::fs::write(data.join("Library/Preferences/com.example.App.plist"), "dirty").unwrap();
        std::fs::write(data.join("Library/Keychains/keychain-2.db"), "kc").unwrap();
        std::fs::write(data.join("Library/Keychains/keychain-2.db-wal"), "wal").unwrap();
        std::fs::write(data.join("Containers/Data/Application/APP1/Documents/state.json"), "{}").unwrap();
        std::fs::write(data.join("Containers/Data/Application/APP1/Library/Caches/img.bin"), "bin").unwrap();
        std::fs::write(data.join("Containers/Bundle/Application/APP1/Demo.app/Info.plist"), "bundle").unwrap();

        let cfg = ClassResetConfig::for_device(&dir);
        assert!(
            cfg.canonical_mount == PathBuf::from(CANONICAL_DEVICE_DATA_MOUNT)
                || cfg.canonical_mount == PathBuf::from(CANONICAL_DATA_MOUNT_USERNS_FALLBACK)
        );
        let drv = MockResetDriver::new(false);
        let rep = reset_between_classes(&cfg, &drv).unwrap();

        assert_eq!(rep.mode, "container-and-daemon-flush");
        assert!(rep.cfprefsd_flushed);
        assert!(rep.keychain_flushed);
        assert!(rep.lsd_flushed);
        assert!(rep.containermanagerd_flushed);
        assert_eq!(rep.flushed_daemons, vec!["cfprefsd", "securityd", "lsd", "containermanagerd"]);
        assert!(!rep.overlay_remounted);
        assert_eq!(rep.removed_files, 5);
        // Dirty app state & keychain DBs removed
        assert!(!data.join("Library/Preferences/com.example.App.plist").exists());
        assert!(!data.join("Library/Keychains/keychain-2.db").exists());
        assert!(!data.join("Library/Keychains/keychain-2.db-wal").exists());
        assert!(!data.join("Containers/Data/Application/APP1/Documents/state.json").exists());
        assert!(!data.join("Containers/Data/Application/APP1/Library/Caches/img.bin").exists());
        // System preferences and installed .app bundle strictly preserved
        assert!(data.join("Library/Preferences/com.apple.SpringBoard.plist").exists());
        assert!(data.join("Containers/Bundle/Application/APP1/Demo.app/Info.plist").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn class_reset_reads_m3_meta_json_never_wipes_mounted_upperdir_and_unmounts_before_full_reset() {
        let dir = std::env::temp_dir().join(format!("x86sim-class-ovl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let external_lower = dir.join("golden-external-lower");
        let upper = dir.join("overlay/upper");
        let work = dir.join("overlay/work");
        let merged = dir.join("overlay/merged");
        std::fs::create_dir_all(&external_lower).unwrap();
        std::fs::create_dir_all(&upper).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(merged.join("Library/Preferences")).unwrap();
        std::fs::create_dir_all(dir.join("data")).unwrap();

        std::fs::write(external_lower.join("golden.txt"), "immutable-m3-clone").unwrap();
        std::fs::write(upper.join("live-upper.txt"), "must-not-be-wiped-while-mounted").unwrap();
        std::fs::write(merged.join("Library/Preferences/com.example.Dirty.plist"), "dirty").unwrap();
        std::fs::write(merged.join("Library/Preferences/com.apple.SpringBoard.plist"), "keep").unwrap();

        let meta = OverlayMeta {
            lowerdir: external_lower.clone(),
            upperdir: upper.clone(),
            workdir: work.clone(),
            merged: merged.clone(),
            host_data: Some(dir.join("data")),
            canonical_mount: Some(PathBuf::from(CANONICAL_DATA_MOUNT_USERNS_FALLBACK)),
            userxattr: true,
            created_at_epoch: 1_700_000_000,
        };
        std::fs::write(dir.join("overlay/meta.json"), serde_json::to_string(&meta).unwrap()).unwrap();

        let cfg = ClassResetConfig::for_device(&dir);
        assert_eq!(cfg.overlay_lower.as_deref(), Some(external_lower.as_path()));
        assert_eq!(cfg.overlay_upper.as_deref(), Some(upper.as_path()));
        assert_eq!(cfg.overlay_work.as_deref(), Some(work.as_path()));
        assert_eq!(cfg.overlay_merged.as_deref(), Some(merged.as_path()));
        assert_eq!(cfg.canonical_mount, PathBuf::from(CANONICAL_DATA_MOUNT_USERNS_FALLBACK));
        assert!(cfg.overlay_userxattr);

        // Also verify exact M3 OverlayLayout JSON with `"canonical_mount": null` and `host_data` deserializes cleanly.
        let m3_null_json = serde_json::json!({
            "lowerdir": external_lower,
            "upperdir": upper,
            "workdir": work,
            "merged": merged,
            "host_data": dir.join("data"),
            "canonical_mount": null,
            "userxattr": true,
            "created_at_epoch": 1_700_000_001
        });
        std::fs::write(dir.join("overlay/meta.json"), m3_null_json.to_string()).unwrap();
        let cfg_null = ClassResetConfig::for_device(&dir);
        assert_eq!(cfg_null.overlay_lower.as_deref(), Some(external_lower.as_path()));
        assert_eq!(cfg_null.overlay_upper.as_deref(), Some(upper.as_path()));
        assert_eq!(cfg_null.data_root, dir.join("data"));
        assert!(
            cfg_null.canonical_mount == PathBuf::from(CANONICAL_DEVICE_DATA_MOUNT)
                || cfg_null.canonical_mount == PathBuf::from(CANONICAL_DATA_MOUNT_USERNS_FALLBACK)
        );
        std::fs::write(dir.join("overlay/meta.json"), serde_json::to_string(&meta).unwrap()).unwrap();

        // Case 1: Live mounted overlay (unmount_for_full_reset=false) MUST NOT wipe upperdir!
        let live_drv = MockResetDriver::new(true);
        let live_rep = reset_between_classes(&cfg, &live_drv).unwrap();
        assert_eq!(live_rep.mode, "overlayfs-live-merged-scrub");
        assert!(!live_rep.overlay_unmounted);
        assert!(!live_rep.overlay_remounted);
        assert!(upper.join("live-upper.txt").exists(), "mounted upperdir must never be wiped");
        assert!(!merged.join("Library/Preferences/com.example.Dirty.plist").exists());
        assert!(merged.join("Library/Preferences/com.apple.SpringBoard.plist").exists());

        // Case 2: Explicit full reset unmounts FIRST, then wipes upper/work, recreates var/log/run/tmp, and remounts.
        let mut full_cfg = cfg.clone();
        full_cfg.unmount_for_full_reset = true;
        let full_drv = MockResetDriver::new(true);
        let full_rep = reset_between_classes(&full_cfg, &full_drv).unwrap();
        assert_eq!(full_rep.mode, "overlayfs-remount");
        assert!(full_rep.overlay_unmounted);
        assert!(full_rep.overlay_remounted);
        assert_eq!(full_drv.unmounts.lock().unwrap().len(), 1);
        assert_eq!(full_drv.remounts.lock().unwrap().len(), 1);
        assert!(full_drv.remounts.lock().unwrap()[0].4, "userxattr must be forwarded");
        assert!(!upper.join("live-upper.txt").exists());
        assert!(upper.join("var/log").is_dir());
        assert!(upper.join("var/run").is_dir());
        assert!(upper.join("tmp").is_dir());
        assert_eq!(std::fs::read_to_string(external_lower.join("golden.txt")).unwrap(), "immutable-m3-clone");

        // Case 3: mountinfo parser handles octal escapes and overlay fstype accurately.
        let sample_mi = "42 29 0:38 / /opt/x86sim/device/data rw - overlay overlay rw,lowerdir=/a\n\
                         43 29 0:39 / /tmp/my\\040dir rw - overlay overlay rw\n\
                         44 29 0:40 / /var/x86sim/device/data rw - ext4 /dev/sda1 rw\n";
        assert!(is_overlay_mounted_in_mountinfo(sample_mi, Path::new(CANONICAL_DATA_MOUNT_USERNS_FALLBACK)));
        assert!(is_overlay_mounted_in_mountinfo(sample_mi, Path::new("/tmp/my dir")));
        assert!(!is_overlay_mounted_in_mountinfo(sample_mi, Path::new(CANONICAL_DEVICE_DATA_MOUNT)));

        // Case 4: Safety gate: aliasing upperdir onto golden lowerdir MUST error and NOT delete anything.
        let mut bad = full_cfg.clone();
        bad.overlay_upper = Some(external_lower.clone());
        assert!(reset_between_classes(&bad, &full_drv).is_err());
        assert!(external_lower.join("golden.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
