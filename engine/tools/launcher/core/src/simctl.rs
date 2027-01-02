//! simctl's developer commands for a device (`x86sim launch|terminate|get_app_container|listapps|push|location|
//! privacy|addmedia|log|io|pidof|spawn|appinfo|install_app_data|icloud_sync`), for x86sim ctl and the MCP server.
//! Requests go to host/openurl in the device (crate::openurl), which does what CoreSimulatorBridge does on a Mac.
//! The commands that answer as Apple's simctl does fail as it does: its message and exit status ([`sim_error`]).
use crate::appstate::linux_path;
use crate::exit::fail;
use crate::instance::Instance;
use anyhow::{Context, Result};
use serde_json::{json, Map, Value};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Linux's / as seen inside Darling
pub use crate::rundir::DARLING_VIEW as DVIEW;

/// An error as simctl prints it: "An error was encountered processing the command (domain=D, code=C):", the lines,
/// then "Underlying error (domain=, code=):" and its lines tab-indented. simctl exits with the code (a CoreSimulator
/// SimError's 40x less 256: 405 -> 149).
pub fn sim_error(domain: &str, code: i64, lines: &[&str], underlying: Option<(&str, i64, &[&str])>) -> anyhow::Error {
    let mut out = vec![format!("An error was encountered processing the command (domain={domain}, code={code}):")];
    out.extend(lines.iter().map(|l| l.to_string()));
    if let Some((d, c, ls)) = underlying {
        out.push(format!("Underlying error (domain={d}, code={c}):"));
        out.extend(ls.iter().map(|l| format!("\t{l}")));
    }
    fail((if code > 255 { code - 256 } else { code }) as i32, out.join("\n"))
}

/// A device's folder (var/device-a64[-<name>])
#[derive(Debug, Clone)]
pub struct Dev {
    pub dir: PathBuf,
}

impl Dev {
    pub fn new(dir: impl Into<PathBuf>) -> Dev {
        Dev { dir: dir.into() }
    }

    pub fn of(inst: &Instance) -> Dev {
        Dev::new(&inst.dir)
    }

    /// The configured device (crate::devlife::configured_device)
    pub fn configured() -> Dev {
        Dev::new(crate::devlife::configured_device())
    }

    pub fn data(&self) -> PathBuf {
        self.dir.join("data")
    }

    /// A value of the device's sim.env (KEY=value lines)
    pub fn sim_env(&self, key: &str) -> Option<String> {
        let t = std::fs::read(self.dir.join("sim.env")).ok()?;
        String::from_utf8_lossy(&t).lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=').map(String::from))
    }

    pub fn running(&self) -> bool {
        crate::devlife::running(&self.dir)
    }
}

fn proc_pids() -> impl Iterator<Item = u32> {
    std::fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(|e| e.file_name().to_str()?.parse().ok())
}

/// The pid inside Darling's pid namespace of a Linux process (the last NSpid of its status)
pub(crate) fn nspid(pid: u32) -> Option<u32> {
    let st = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    st.lines().find_map(|l| l.strip_prefix("NSpid:"))?.split_whitespace().next_back()?.parse().ok()
}

/// `n` (up to 32) random lowercase hex digits
pub fn rand_hex(n: usize) -> String {
    crate::share::random_token()[..n].to_string()
}

/// Errors guaranteed to happen before openurl delivered a request to CoreSimulatorBridge (safe to retry even for
/// non-idempotent commands).
pub(crate) fn is_pre_delivery_openurl_error(msg: &str) -> bool {
    msg.contains("openurl queue remained busy") || msg.contains("no CoreSimulatorBridge")
}

/// Transient openurl / CoreSimulatorBridge IPC errors safe to retry for idempotent reads and explicit sets.
pub(crate) fn is_transient_openurl_error(msg: &str) -> bool {
    if msg.contains("MIG error -303") || msg.contains("MIG error -304") {
        return false;
    }
    is_pre_delivery_openurl_error(msg)
        || msg.contains("no answer in ")
        || msg.contains("CoreSimulatorBridge did not answer")
        || msg.contains("CoreSimulatorBridge failed")
        || msg.contains("CoreSimulatorBridge: MIG error")
        || msg.contains("CoreSimulatorBridge unexpected reply id")
        || msg.contains("CoreSimulatorBridge short reply")
        || msg.contains("CoreSimulatorBridge invalid complex reply")
        || msg.contains("CoreSimulatorBridge invalid descriptor count")
        || msg.contains("CoreSimulatorBridge unexpected descriptor type")
        || msg.contains("mach_msg 0x")
}

/// One request to the device's host/openurl with bounded retry on pre-delivery queue/lookup contention (always)
/// and transient bridge timeouts (only when `idempotent == true`).
pub(crate) fn request_retry(dev: &Dev, cmd: &str, kw: Value, timeout: u64, idempotent: bool) -> Result<Value> {
    let mut last_err = None;
    for attempt in 1..=3usize {
        match request(dev, cmd, kw.clone(), timeout) {
            Ok(v) => {
                if !ok(&v) {
                    let err_s = v["error"].as_str().unwrap_or("");
                    let retryable = if idempotent { is_transient_openurl_error(err_s) } else { is_pre_delivery_openurl_error(err_s) };
                    if retryable && attempt < 3 {
                        std::thread::sleep(Duration::from_millis(250 * attempt as u64));
                        continue;
                    }
                }
                return Ok(v);
            }
            Err(e) => {
                let msg = format!("{e:#}");
                let retryable = if idempotent { is_transient_openurl_error(&msg) } else { is_pre_delivery_openurl_error(&msg) };
                if retryable && attempt < 3 {
                    std::thread::sleep(Duration::from_millis(250 * attempt as u64));
                    last_err = Some(e);
                    continue;
                }
                return Err(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("x86sim {cmd}: request failed")))
}

/// One request to the device's host/openurl and its answer (a JSON object, ok or not).
/// Fast-paths through persistent `simctld` (`AF_UNIX`) when running for `dev`, falling back
/// transparently to direct `openurl::request` ONLY when no daemon socket is present (Ok(None)),
/// and propagating daemon errors without double-executing non-idempotent requests (HIGH-2/MEDIUM-1).
pub fn request(dev: &Dev, cmd: &str, kw: Value, timeout: u64) -> Result<Value> {
    match crate::simctld::try_call(
        &dev.dir,
        "openurl",
        json!({"cmd": cmd, "args": &kw, "timeout_ms": timeout.saturating_mul(1000)}),
        Duration::from_secs(timeout.saturating_add(2)),
    ) {
        Ok(Some(ans)) => return Ok(ans),
        Ok(None) => {}
        Err(e) => anyhow::bail!("x86sim {cmd}: {e:#}"),
    }
    let data = dev.data();
    crate::openurl::request(&data, cmd, &kw, Duration::from_secs(timeout))
        .map_err(|e| anyhow::anyhow!("x86sim {cmd}: {e}"))?
        .with_context(|| format!("x86sim {cmd}: no answer in {timeout} s (is the device booted? see {})", crate::openurl::log(&data).display()))
}

fn ok(r: &Value) -> bool {
    r["ok"].as_bool() == Some(true)
}

/// An answer that is not ok: "x86sim <what>: <its error>"
pub fn check(r: Value, what: &str) -> Result<Value> {
    if !ok(&r) {
        anyhow::bail!("x86sim {what}: {}", r["error"].as_str().map_or_else(|| r.to_string(), String::from));
    }
    Ok(r)
}

/// An answer of Apple's CoreSimulatorBridge (host/openurl bridge.m): its error as simctl prints it ("Simulator device
/// failed to <verb> <bid>.", the failure reason, the Bridge's error underneath) with simctl's exit status
pub fn check_bridge(r: Value, verb: &str, bid: Option<&str>) -> Result<Value> {
    let Some(e) = r.get("nserror").filter(|e| !ok(&r) && e.is_object()) else { return check(r, verb) };
    let dom = e["error_domain"].as_str().unwrap_or("?");
    let code = e["error_code"].as_i64().or_else(|| e["error_code"].as_str()?.trim().parse().ok()).unwrap_or(1);
    let reason: Vec<&str> = e["userInfo"]["NSLocalizedFailureReason"].as_str().filter(|s| !s.is_empty()).into_iter().collect();
    let first = bid.map_or("Simulator device failed to complete the requested operation.".into(), |b| format!("Simulator device failed to {verb} {b}."));
    let lines: Vec<&str> = [first.as_str()].into_iter().chain(reason.iter().copied()).collect();
    let under: Vec<&str> = [e["description"].as_str().unwrap_or("")].into_iter().chain(reason.iter().copied()).collect();
    Err(sim_error(dom, code, &lines, Some((dom, code, &under))))
}

/// The installed app's record (Path, CFBundleExecutable, DataContainer, GroupContainers ...)
pub fn app_info(dev: &Dev, bid: &str) -> Result<Value> {
    let r = check(request_retry(dev, "container", json!({"bundle": bid}), 60, true)?, "get_app_container")?;
    r.get("app").cloned().with_context(|| format!("x86sim get_app_container: no app in the answer: {r}"))
}

/// Environment for an app whose os_log goes to <data>/var/log/oslog.<executable>.<pid>.log
pub fn oslog_env(dev: &Dev) -> Map<String, Value> {
    crate::openurl::oslog_env(&dev.data())
}

/// simctl: SIMCTL_CHILD_NAME=value in our environment -> NAME=value for the app / program, unless given already
pub fn simctl_child_env(env: &mut Map<String, Value>) {
    for (k, v) in std::env::vars() {
        if let Some(n) = k.strip_prefix("SIMCTL_CHILD_") {
            env.entry(n).or_insert(json!(v));
        }
    }
}

fn pid_is_zombie(host_pid: u32) -> bool {
    let Ok(st) = std::fs::read_to_string(format!("/proc/{host_pid}/stat")) else { return true };
    st.rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .is_none_or(|state| matches!(state, "Z" | "X"))
}

/// All live (non-zombie) host PIDs in `dev`'s `launchd_sim` subtree; `None` if `dev` is not running.
fn dev_subtree_pids(dev: &Dev) -> Option<Vec<u32>> {
    let inst = crate::instance::load(&dev.dir);
    let procs = crate::appstate::scan();
    let pids = crate::appstate::phone_pids(&inst, &procs);
    if pids.is_empty() {
        return None;
    }
    Some(pids.into_iter().filter(|p| procs.get(p).is_some_and(|r| !matches!(r.state, 'Z' | 'X'))).collect())
}

/// Is a process with this pid in Darling's pid namespace alive (skipping zombies)
pub fn app_running(pid: i64) -> bool {
    proc_pids().any(|d| !pid_is_zombie(d) && nspid(d).is_some_and(|p| p as i64 == pid))
}

/// Is a process with Darwin `pid` alive inside `dev`'s specific simulator container (avoids cross-simulator
/// Darling PID namespace collisions when multiple simulators run concurrently).
pub fn app_running_in(dev: &Dev, pid: i64) -> bool {
    let Some(pids) = dev_subtree_pids(dev) else { return false };
    pids.into_iter().any(|d| nspid(d).is_some_and(|p| p as i64 == pid))
}

/// Resolves `(CFBundleExecutable, Path)` from disk `Info.plist` first (zero `openurl` IPC), falling back to
/// `app_info` only on a miss (e.g., non-standard runtime layouts).
fn app_exe_and_path(dev: &Dev, bid: &str) -> Result<(String, String)> {
    let canon = crate::devlife::realpath(&dev.dir);
    let inst = crate::instance::load(&canon);
    let disk = crate::appstate::installed_on_disk_in(&canon, &inst.runtime_root, Some(bid));
    let app = match disk.get(bid) {
        Some(v) => v.clone(),
        None => app_info(dev, bid)?,
    };
    let exe = format!("/{}", app["CFBundleExecutable"].as_str().unwrap_or(""));
    let path = linux_path(app["Path"].as_str().unwrap_or(""));
    Ok((exe, path))
}

/// Darwin pid of the running app on `dev`, scoped to `dev`'s `launchd_sim` subtree (never returning a colliding PID
/// from a sibling simulator and skipping zombies). When `wait > 0.0`, retries across exec transitions; when
/// `wait == 0.0`, executes a single fast non-blocking scan with zero forced sleep.
pub fn pidof(dev: &Dev, bid: &str, wait: f64) -> Result<Option<u32>> {
    let (exe, path) = app_exe_and_path(dev, bid)?;
    let label = format!(":{bid}[");
    let is_app = |a: &[String]| {
        let app_at = |i: usize| a.get(i).is_some_and(|x| x.ends_with(&exe) && x.contains(&path));
        app_at(0) || (a[0].ends_with("/arm64host") && app_at(1)) || (a.iter().take(2).any(|x| x.ends_with("xpcproxy_sim")) && a.iter().skip(1).take(2).any(|x| x.contains(&label)))
    };
    let end = Instant::now() + crate::safe_duration_secs(wait, 0.0, 86_400.0);
    let min_tries = if wait > 0.0 { 3usize } else { 1usize };
    for tries in 1usize.. {
        let candidates = dev_subtree_pids(dev).unwrap_or_default();
        for d in candidates {
            let Ok(f) = std::fs::File::open(format!("/proc/{d}/cmdline")) else { continue };
            let mut b = vec![];
            let _ = f.take(8192).read_to_end(&mut b);
            let argv: Vec<String> = b.splitn(4, |c| *c == 0).take(3).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
            if !argv.is_empty() && is_app(&argv) {
                if let Some(p) = nspid(d) {
                    return Ok(Some(p));
                }
            }
        }
        if tries >= min_tries && Instant::now() >= end {
            break;
        }
        std::thread::sleep(Duration::from_millis(if tries < 3 { 250 } else { 500 }));
    }
    Ok(None)
}

/// simctl launch's request
#[derive(Debug, Clone, Default)]
pub struct Launch {
    pub bundle: String,
    pub args: Vec<String>,
    pub env: Map<String, Value>,
    /// the app's stdout / stderr: a path in the device's data dir, or a device path
    pub stdout: Option<String>,
    pub stderr: Option<String>,
    pub wait_for_debugger: bool,
    pub terminate: bool,
}

fn should_recover_launch_bridge(msg: &str) -> bool {
    msg.contains("CoreSimulatorBridge did not answer")
        || msg.contains("no answer in ")
        || msg.contains("CoreSimulatorBridge unexpected reply id")
        || msg.contains("no CoreSimulatorBridge")
        || msg.contains("mach_msg 0x")
}

fn app_installed_on_disk_fast(dev: &Dev, bid: &str) -> bool {
    let canon = crate::devlife::realpath(&dev.dir);
    let inst = crate::instance::load(&canon);
    crate::appstate::installed_on_disk_in(&canon, &inst.runtime_root, Some(bid)).contains_key(bid)
}

fn launch_with_recovery<F, P, R, S>(
    bundle: &str,
    pre_pid: Option<u32>,
    mut call: F,
    mut find_pid: P,
    mut recover_bridge: R,
    mut sleep: S,
) -> Result<i64>
where
    F: FnMut() -> Result<Value>,
    P: FnMut(f64, bool) -> Result<Option<u32>>,
    R: FnMut() -> bool,
    S: FnMut(Duration),
{
    for attempt in 1..=2usize {
        match call() {
            Ok(r) => {
                let mut pid = r["pid"].as_f64().map(|p| p as i64).unwrap_or(-1);
                if r["waiting"].as_bool() == Some(true) {
                    pid = find_pid(20.0, false)?.map_or(-1, |p| p as i64);
                }
                if pid <= 0 {
                    // FrontBoard answered without a process: look for one a little longer, else this launch failed
                    pid = find_pid(5.0, false)?
                        .map(|p| p as i64)
                        .with_context(|| format!("x86sim launch: {bundle}: no process started (pid -1); see x86sim app-state {bundle} / x86sim logs {bundle}"))?;
                }
                return Ok(pid);
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if !should_recover_launch_bridge(&msg) {
                    return Err(e);
                }
                // If FrontBoard actually spawned a new process before CoreSimulatorBridge timed out,
                // recycle the wedged bridge (without touching the app) and return the live PID.
                if let Ok(Some(live_pid)) = find_pid(2.0, true) {
                    if Some(live_pid) != pre_pid {
                        let _ = recover_bridge();
                        return Ok(live_pid as i64);
                    }
                }
                if attempt == 1 {
                    if recover_bridge() {
                        sleep(Duration::from_millis(750));
                    } else {
                        sleep(Duration::from_millis(350));
                    }
                    continue;
                }
                return Err(e);
            }
        }
    }
    unreachable!()
}

/// Opens an app (simctl launch) and answers its pid. A launch answered without a process looks for one a little
/// longer; none: an error. Recovers once via `restart_bridge` if `CoreSimulatorBridge` stalls after `uninstall`/`install`.
pub fn launch(dev: &Dev, l: &Launch) -> Result<i64> {
    let mut kw = json!({"args": l.args, "env": l.env, "bundle": l.bundle});
    for (k, v) in [("stdout", &l.stdout), ("stderr", &l.stderr)] {
        if let Some(v) = v {
            kw[k] = json!(v);
        }
    }
    if l.wait_for_debugger {
        kw["waitForDebugger"] = json!(true);
    }
    if l.terminate {
        kw["terminate"] = json!(true);
    }
    let pre_pid = if app_installed_on_disk_fast(dev, &l.bundle) {
        pidof(dev, &l.bundle, 0.0).ok().flatten()
    } else {
        None
    };
    launch_with_recovery(
        &l.bundle,
        pre_pid,
        || check_bridge(request_retry(dev, "launch", kw.clone(), 50, false)?, "launch", Some(&l.bundle)),
        |wait, disk_only| {
            if disk_only && !app_installed_on_disk_fast(dev, &l.bundle) {
                return Ok(None);
            }
            pidof(dev, &l.bundle, wait)
        },
        || restart_bridge(dev),
        std::thread::sleep,
    )
    .map_err(|e| {
        if crate::exit::code(&e) != 1 {
            return e;
        }
        let alive = openurl_alive(dev);
        let q = crate::openurl::queue_summary(&dev.data()).unwrap_or_else(|| "empty".to_string());
        anyhow::anyhow!("{e:#} [openurl_alive={alive}, queue={q}]")
    })
}

/// Stops a running app (simctl terminate)
pub fn terminate(dev: &Dev, bid: &str) -> Result<()> {
    check_bridge(request_retry(dev, "terminate", json!({"bundle": bid}), 60, false)?, "terminate", Some(bid)).map(|_| ())
}

/// get_app_container's lines: app, data, groups (id <tab> path each) or one group's
pub fn container(dev: &Dev, bid: &str, kind: &str) -> Result<Vec<String>> {
    let info = app_info(dev, bid)?;
    let s = |v: &Value| linux_path(v.as_str().unwrap_or(""));
    let groups = info["GroupContainers"].as_object().cloned().unwrap_or_default();
    Ok(match kind {
        "app" => vec![s(&info["Path"])],
        "data" => vec![s(info.get("DataContainer").with_context(|| format!("x86sim get_app_container: {bid} has no data container"))?)],
        "groups" => groups.iter().map(|(k, p)| format!("{k}\t{}", s(p))).collect(),
        g => vec![s(groups.get(g).with_context(|| format!("x86sim get_app_container: no group container {g} for {bid}"))?)],
    })
}

/// `x86sim listapps --json`: the installed apps
#[derive(Debug, serde::Serialize, Default, schemars::JsonSchema)]
pub struct Apps {
    pub schema: crate::json::Schema<1>,
    pub phone: String,
    /// bundle id -> its record, Apple's keys as simctl listapps gives them (ApplicationType, CFBundleIdentifier,
    /// CFBundleDisplayName, CFBundleName, Path, GroupContainers ...)
    pub apps: Map<String, Value>,
}

/// Installed apps (simctl listapps): bundle id -> its record
pub fn listapps(dev: &Dev) -> Result<Map<String, Value>> {
    let r = check(request_retry(dev, "listapps", json!({}), 60, true)?, "listapps")?;
    r["apps"].as_object().cloned().with_context(|| format!("x86sim listapps: no apps in the answer: {r}"))
}

/// listapps's table: bundle id, type, display name, by bundle id
pub fn listapps_text(apps: &Map<String, Value>) -> String {
    apps.iter().map(|(b, i)| format!("{b:<50} {:<8} {}\n", i["ApplicationType"].as_str().unwrap_or(""), i["CFBundleDisplayName"].as_str().unwrap_or(""))).collect()
}

/// A simulated remote notification (simctl push) to the bundle id, else the payload's "Simulator Target Bundle"; the
/// payload must have an "aps" dictionary. Answers "Notification sent to '<bid>'".
pub fn push(dev: &Dev, bid: Option<&str>, payload: &Value) -> Result<String> {
    let bid = bid.filter(|b| !b.is_empty()).or(payload["Simulator Target Bundle"].as_str().filter(|b| !b.is_empty()));
    let bid = bid.ok_or_else(|| fail(2, "x86sim push: no bundle id (argument or \"Simulator Target Bundle\" in the payload)"))?;
    if !payload["aps"].is_object() {
        return Err(fail(2, "x86sim push: the payload has no \"aps\" dictionary"));
    }
    check_bridge(request_retry(dev, "push", json!({"bundle": bid, "payload": payload}), 60, false)?, "push", None)?;
    Ok(format!("Notification sent to '{bid}'"))
}

/// simctl location
#[derive(Debug, Clone, PartialEq)]
pub enum Location {
    Clear,
    Set(f64, f64),
    /// a built-in scenario by its listed (localized) name
    Scenario(String),
    /// waypoints, interpolated by locationd: speed (m/s), distance (m) or interval (s)
    Route {
        points: Vec<[f64; 2]>,
        opts: Vec<(String, f64)>,
    },
}

pub const LOCATION_USAGE: &str =
    "usage: x86sim location set <lat>,<lon> | clear | list | run <scenario> |\n       location start|run [--speed=<m/s>] [--distance=<m>|--interval=<s>] <lat>,<lon> <lat>,<lon>... ('-': stdin)";

/// The built-in scenarios: (name as simctl location list shows it, id)
pub fn location_scenarios(dev: &Dev) -> Result<Vec<(String, String)>> {
    let r = check(request_retry(dev, "location", json!({"list": true}), 60, true)?, "location")?;
    let name = |d: &Value, k: &str| d[k].as_str().filter(|s| !s.is_empty()).map(String::from);
    Ok(r["scenarios"].as_array().into_iter().flatten().map(|d| (name(d, "localizedName").or_else(|| name(d, "name")).unwrap_or_default(), name(d, "name").unwrap_or_default())).collect())
}

/// Sets / clears / moves the simulated location
pub fn location(dev: &Dev, l: &Location) -> Result<()> {
    let kw = match l {
        Location::Clear => json!({"clear": true}),
        Location::Set(lat, lon) => json!({"lat": lat, "lon": lon}),
        Location::Scenario(n) => {
            let id = location_scenarios(dev)?.into_iter().find(|s| &s.0 == n).with_context(|| format!("Could not find scenario '{n}'"))?.1;
            json!({"scenario": id})
        }
        Location::Route { points, opts } => {
            let mut kw = json!({"points": points});
            for (k, v) in opts {
                kw[k] = json!(v);
            }
            kw
        }
    };
    check(request_retry(dev, "location", kw, 60, true)?, "location").map(|_| ())
}

/// A number argument: "x86sim: <what>: not a number: <v>"
pub fn float_arg(v: &str, what: &str) -> Result<f64> {
    v.trim().parse().map_err(|_| anyhow::anyhow!("x86sim: {what}: not a number: {v:?}"))
}

/// A "<lat>,<lon>" pair
pub fn latlon(s: &str) -> Result<[f64; 2]> {
    match s.trim().split(',').map(|x| x.trim().parse::<f64>()).collect::<Vec<_>>()[..] {
        [Ok(a), Ok(b)] => Ok([a, b]),
        _ => Err(fail(2, format!("x86sim location: not a <lat>,<lon> pair: {s:?}"))),
    }
}

/// `x86sim location ARGS` (as simctl location): set / clear / run a scenario / start or run a route ('-': waypoints
/// read from `stdin`), or list's table (Some(text) to print)
pub fn location_cmd(dev: &Dev, a: &[String], stdin: &mut dyn Read) -> Result<Option<String>> {
    let usage = || fail(2, LOCATION_USAGE);
    let (act, rest) = a.split_first().map(|(x, r)| (x.as_str(), r)).unwrap_or(("", &[]));
    match (act, rest) {
        ("clear", []) => location(dev, &Location::Clear)?,
        ("set", [p]) => {
            let [lat, lon] = latlon(p)?;
            location(dev, &Location::Set(lat, lon))?
        }
        ("list", []) => {
            let names: String = location_scenarios(dev)?.into_iter().map(|(n, _)| format!("\n{n:<20} {n}")).collect();
            return Ok(Some(format!("{:<20} Description\n{}{names}", "Name", "=".repeat(56))));
        }
        // as simctl: a scenario by its listed (localized) name
        ("run", [n]) if !n.contains(',') && n != "-" => location(dev, &Location::Scenario(n.clone()))?,
        ("start" | "run", [_, ..]) => {
            let (mut opts, mut points): (Vec<(String, f64)>, Vec<[f64; 2]>) = (vec![], vec![]);
            for x in rest {
                if let Some((k, v)) = x.strip_prefix("--").and_then(|r| r.split_once('=')) {
                    if !matches!(k, "speed" | "distance" | "interval") {
                        return Err(usage());
                    }
                    let v = float_arg(v, &format!("--{k}"))?;
                    opts.retain(|o| o.0 != k);
                    opts.push((k.into(), v));
                } else if x == "-" {
                    let mut s = String::new();
                    stdin.read_to_string(&mut s)?;
                    points.extend(s.lines().filter(|l| !l.trim().is_empty()).map(latlon).collect::<Result<Vec<_>>>()?);
                } else {
                    points.push(latlon(x)?);
                }
            }
            if points.len() < 2 {
                return Err(fail(2, format!("x86sim location {act}: at least two waypoints")));
            }
            location(dev, &Location::Route { points, opts })?
        }
        _ => return Err(usage()),
    }
    Ok(None)
}

/// simctl privacy's services
pub const PRIVACY_SERVICES: &[&str] = &[
    "all", "location", "location-always", "calendar", "calendar-add", "contacts", "contacts-limited",
    "photos", "photos-add", "media-library", "microphone", "motion", "reminders", "siri", "camera", "homekit",
];

/// `x86sim privacy grant|revoke|reset SERVICE [BUNDLEID]` (as simctl privacy), its arguments checked
pub fn privacy_cmd(dev: &Dev, a: &[String]) -> Result<()> {
    let ok = matches!(a.len(), 2 | 3) && matches!(a[0].as_str(), "grant" | "revoke" | "reset") && PRIVACY_SERVICES.contains(&a[1].as_str()) && (a[0] == "reset" || a.len() == 3);
    if !ok {
        return Err(fail(2, format!("usage: x86sim privacy grant|revoke|reset <service> [<bundle id>]\n  services: {}", PRIVACY_SERVICES.join(" "))));
    }
    privacy(dev, &a[0], &a[1], a.get(2).map(String::as_str))
}

/// grant / revoke / reset a service for an app (reset: every app without a bundle id)
pub fn privacy(dev: &Dev, action: &str, service: &str, bid: Option<&str>) -> Result<()> {
    let mut q = json!({"action": action, "service": service});
    if let Some(b) = bid {
        q["bundle"] = json!(b);
    }
    check(request(dev, "privacy", q, 60)?, "privacy").map(|_| ())
}

/// Images and videos into the Photos library: copied into the device's tmp, added there. Answers how many.
pub fn addmedia(dev: &Dev, files: &[String]) -> Result<i64> {
    let d = dev.data().join("tmp/x86sim-media");
    let _ = std::fs::create_dir_all(&d);
    let mut rel = vec![];
    for p in files {
        anyhow::ensure!(Path::new(p).is_file(), "x86sim addmedia: {p}: no such file");
        let n = format!("{}-{}", rand_hex(6), Path::new(p).file_name().unwrap_or_default().to_string_lossy());
        std::fs::copy(p, d.join(&n)).with_context(|| format!("x86sim addmedia: {p}"))?;
        rel.push(format!("tmp/x86sim-media/{n}"));
    }
    let r = check(request(dev, "addmedia", json!({"paths": rel}), 120)?, "addmedia")?;
    Ok(r["added"].as_f64().unwrap_or(0.0) as i64)
}

/// Adds a contact to the device's Contacts store via host/openurl (CNContactStore + CNSaveRequest).
pub fn addcontact(dev: &Dev, given: &str, family: Option<&str>, phone: Option<&str>, email: Option<&str>) -> Result<String> {
    let mut q = json!({"given": given});
    if let Some(v) = family.filter(|s| !s.is_empty()) {
        q["family"] = json!(v);
    }
    if let Some(v) = phone.filter(|s| !s.is_empty()) {
        q["phone"] = json!(v);
    }
    if let Some(v) = email.filter(|s| !s.is_empty()) {
        q["email"] = json!(v);
    }
    let r = check(request(dev, "addcontact", q, 60)?, "addcontact")?;
    Ok(r["identifier"].as_str().unwrap_or("").to_string())
}

/// (Re)launches an app with its os_log to a file (log stream --app): the launch's answer
pub fn relaunch_with_oslog(dev: &Dev, bid: &str) -> Result<Value> {
    check(request(dev, "launch", json!({"bundle": bid, "env": oslog_env(dev), "terminate": true}), 50)?, "launch")
}

/// Follows the os_log files the diag shim writes (data/var/log/oslog.<prog>.<pid>.log): those written from now on (2 s
/// back), `proc`'s only when given; each line as "<prog>.<pid>  <line>" to `out`, lines without `matching` left out.
/// Until `stop()`.
pub fn log_stream(dev: &Dev, proc_: Option<&str>, matching: Option<&str>, out: &mut dyn FnMut(&str), stop: &dyn Fn() -> bool) {
    let d = dev.data().join("var/log");
    let t0 = std::time::SystemTime::now() - Duration::from_secs(2);
    let mut pos: std::collections::HashMap<PathBuf, u64> = Default::default();
    let want = format!("oslog.{}", proc_.map(|p| format!("{p}.")).unwrap_or_default());
    while !stop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            let Some(tag) = n.strip_prefix("oslog.").and_then(|t| t.strip_suffix(".log")).filter(|_| n.starts_with(&want)) else { continue };
            let p = e.path();
            let Ok(m) = std::fs::metadata(&p) else { continue };
            let at = *pos.entry(p.clone()).or_insert(if m.modified().is_ok_and(|t| t >= t0) { 0 } else { m.len() });
            let Ok(mut f) = std::fs::File::open(&p) else { continue };
            let mut b = vec![];
            let _ = f.seek(SeekFrom::Start(at)).and_then(|_| f.read_to_end(&mut b));
            pos.insert(p, at + b.len() as u64);
            for l in String::from_utf8_lossy(&b).lines().filter(|l| matching.is_none_or(|m| l.contains(m))) {
                out(&format!("{tag}  {l}"));
            }
        }
        sleep_unless(Duration::from_millis(300), stop);
    }
}

/// Sleeps `d`, waking early when `stop()` turns true (checked every 50 ms)
pub fn sleep_unless(d: Duration, stop: &dyn Fn() -> bool) {
    let end = Instant::now() + d;
    while !stop() && Instant::now() < end {
        std::thread::sleep(end.saturating_duration_since(Instant::now()).min(Duration::from_millis(50)));
    }
}

/// The frame ring of this device: $SIMFB_RING_LINUX when set (cli/x86sim sets the named device's), else its sim.env
/// SIMFB_RING, else the main device's
pub fn device_ring(dev: &Dev) -> PathBuf {
    if let Some(r) = std::env::var_os("SIMFB_RING_LINUX").filter(|r| !r.is_empty()) {
        return PathBuf::from(r);
    }
    match dev.sim_env("SIMFB_RING") {
        Some(p) => PathBuf::from(p.trim().strip_prefix(DVIEW).filter(|r| r.starts_with('/')).unwrap_or(p.trim())),
        None => PathBuf::from("/dev/shm/x86sim-a64-simfb.ring"),
    }
}

/// The newest frame as an RGB PNG at `out` (simctl io screenshot)
pub fn screenshot(ring: &Path, out: &Path) -> Result<()> {
    let f = crate::ring::Ring::new(ring).latest().with_context(|| format!("x86sim io screenshot: no frames in {} (is the device booted?)", ring.display()))?;
    anyhow::ensure!(f.stride as usize >= f.w as usize * 4, "x86sim io screenshot: stride {} < width*4 {}", f.stride, f.w * 4);
    std::fs::write(out, f.png(0)?).with_context(|| format!("x86sim io screenshot: {}", out.display()))
}

/// Captures a PNG screenshot for `dev` via persistent `simctld` when available, resolving `out`
/// to an absolute path first (since `x86sim-boot` chdirs to `root`; HIGH-1), and falling back
/// cleanly to direct shared-memory ring capture (`screenshot`).
pub fn screenshot_for_device(dev: &Path, ring: &Path, out: &Path) -> Result<()> {
    let abs_out = std::path::absolute(out).unwrap_or_else(|_| out.to_path_buf());
    if abs_out.is_absolute() {
        if let Ok(Some(_)) = crate::simctld::try_call(
            dev,
            "screenshot",
            json!({"out": abs_out.display().to_string(), "rot": 0, "div": 1}),
            Duration::from_secs(15),
        ) {
            return Ok(());
        }
    }
    screenshot(ring, out)
}

/// io recordVideo's settings
#[derive(Debug, Clone)]
pub struct Record {
    pub codec: String,
    pub secs: Option<f64>,
    pub fps: u32,
}

impl Default for Record {
    fn default() -> Record {
        Record { codec: "h264".into(), secs: None, fps: 60 }
    }
}

/// An MP4 from the frame ring (simctl io recordVideo): constant frame rate, the newest frame repeated while nothing
/// changes; until `stop()` or `secs`. ffmpeg runs in a session of its own and finishes the file after its input
/// closes, whatever ends the recording. `say`: the progress lines. Answers the frames written.
pub fn record(ring: &Path, out: &Path, o: &Record, stop: &dyn Fn() -> bool, say: &mut dyn FnMut(&str)) -> Result<u64> {
    let (sw, hw) = match o.codec.as_str() {
        "h264" => ("libx264", "h264_nvenc"),
        "hevc" => ("libx265", "hevc_nvenc"),
        c => anyhow::bail!("x86sim io recordVideo: codec {c:?}: h264 or hevc"),
    };
    let mut r = crate::ring::Ring::new(ring);
    let f = r.latest().context("x86sim io recordVideo: no frames (is the device booted?)")?;
    let (w, h, stride) = (f.w, f.h, f.stride);
    let ffmpeg = |args: &[&str]| std::process::Command::new("ffmpeg").args(args).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).output();
    let encoders = ffmpeg(&["-hide_banner", "-encoders"]).context("x86sim io recordVideo: ffmpeg")?;
    let enc = if String::from_utf8_lossy(&encoders.stdout).contains(hw) { hw } else { sw };
    let vfr = std::env::var("X86SIM_RECORD_VFR").ok().as_deref() == Some("1");
    let mut cmd = std::process::Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
    if vfr {
        cmd.args(["-use_wallclock_as_timestamps", "1"]);
    }
    cmd.args(["-f", "rawvideo", "-pix_fmt", "bgra", "-s", &format!("{}x{h}", stride / 4)]);
    if !vfr {
        cmd.args(["-r", &o.fps.to_string()]);
    }
    cmd.args(["-i", "-", "-vf", &format!("crop={}:{}:0:0", w - w % 2, h - h % 2), "-c:v", enc]);
    if enc == sw {
        let preset = std::env::var("X86SIM_RECORD_PRESET").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "superfast".into());
        let threads = std::env::var("X86SIM_RECORD_THREADS").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "2".into());
        cmd.args(["-preset", &preset, "-threads", &threads]);
        if enc == "libx264" {
            cmd.args(["-tune", "zerolatency"]);
        }
    }
    if vfr {
        cmd.args(["-vsync", "vfr"]);
    }
    cmd.args(["-pix_fmt", "yuv420p", "-movflags", "+faststart"])
        .arg(out)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null());
    use std::os::unix::process::CommandExt;
    // its own session: a signal to our process group must not end ffmpeg before it wrote the moov atom
    // SAFETY: setsid is async-signal-safe
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut ff = cmd.spawn().context("x86sim io recordVideo: ffmpeg")?;
    say(&format!("x86sim: recording {} (Ctrl-C to stop)", out.display()));
    let mut stdin = ff.stdin.take();
    let (mut frame, mut seq, mut n) = (f.bgra, f.seq, 0u64);
    let period = Duration::from_secs_f64(1.0 / o.fps.max(1) as f64);
    let t0 = Instant::now();
    let mut next = t0;
    let mut last_write = t0;
    let mut wrote_any = false;
    while !stop() && o.secs.is_none_or(|s| t0.elapsed().as_secs_f64() < s) {
        let s = r.seq();
        let changed = s != 0 && s != seq;
        if changed {
            if let Some(g) = r.latest().filter(|g| g.stride == stride && g.h == h) {
                (frame, seq) = (g.bgra, g.seq);
            }
        }
        let should_write = !vfr || !wrote_any || changed || last_write.elapsed() >= Duration::from_secs(1);
        if should_write {
            if stdin.as_mut().is_none_or(|i| i.write_all(&frame).is_err()) {
                break;
            }
            n += 1;
            wrote_any = true;
            last_write = Instant::now();
        }
        next += period;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            next = now;
        }
    }
    if vfr && wrote_any {
        if let Some(i) = stdin.as_mut() {
            let _ = i.write_all(&frame);
        }
    }
    drop(stdin);
    let _ = ff.wait();
    let elapsed = t0.elapsed().as_secs_f64();
    say(&format!("x86sim: wrote {} ({n} frames, {:.1} s)", out.display(), if vfr { elapsed } else { n as f64 / o.fps.max(1) as f64 }));
    Ok(n)
}

/// simctl spawn's program in the simulator: a path in its root (a Darling /Volumes/SystemRoot path), or a name looked
/// up in its PATH; the device path, None when there is none
pub fn runtime_program(root: &str, prog: &str) -> Option<String> {
    let host = root.strip_prefix(DVIEW).filter(|r| r.starts_with('/'))?;
    let cands: Vec<String> = if prog.starts_with('/') { vec![prog.to_string()] } else { ["/usr/bin", "/bin", "/usr/sbin", "/sbin"].iter().map(|d| format!("{d}/{prog}")).collect() };
    cands.into_iter().find(|c| !format!("{c}/").contains("/../") && Path::new(&format!("{host}{c}")).is_file()).map(|c| format!("{root}{c}"))
}

/// Runs a program in the device (host/openurl posix_spawns it; path: in the device, or relative to its data dir), its
/// stdout + stderr passed to `out` as they come. Its wait status; None when it outlived `timeout` (a line on `err`).
pub fn run_in_device(dev: &Dev, path: &str, args: &[String], env: &Map<String, Value>, timeout: f64, out: &mut dyn FnMut(&[u8]), err: &mut dyn FnMut(&str)) -> Result<Option<i32>> {
    let o = format!("tmp/x86sim-spawn-{}.out", rand_hex(8));
    let r = check(request(dev, "spawn", json!({"path": path, "args": args, "env": env, "stdout": o}), 60)?, "spawn")?;
    let (outf, exitf) = (dev.data().join(&o), dev.data().join(format!("{o}.exit")));
    let mut pos = 0u64;
    let end = Instant::now() + crate::safe_duration_secs(timeout, 0.0, 86_400.0);
    let st = loop {
        let done = exitf.exists();
        if let Ok(mut f) = std::fs::File::open(&outf) {
            let mut b = vec![];
            let _ = f.seek(SeekFrom::Start(pos)).and_then(|_| f.read_to_end(&mut b));
            pos += b.len() as u64;
            if !b.is_empty() {
                out(&b);
            }
        }
        if done {
            break Some(std::fs::read_to_string(&exitf).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0));
        }
        if Instant::now() > end {
            err(&format!("x86sim spawn: still running after {} s (pid {})", timeout as i64, r["pid"]));
            break None;
        }
        std::thread::sleep(Duration::from_millis(15));
    };
    let _ = std::fs::remove_file(&outf);
    let _ = std::fs::remove_file(&exitf);
    Ok(st)
}

/// The exit status a wait status gives (a signal: 128 + it); 1 for a program still running
pub fn spawn_exit(st: Option<i32>) -> i32 {
    match st {
        None => 1,
        Some(s) if s & 0x7f == 0 => (s >> 8) & 0xff,
        Some(s) => 128 + (s & 0x7f),
    }
}

/// Builds the environment passed to `host/openurl` for `simctl spawn`:
/// - Scrubs `openurl`'s inherited `XPC_SERVICE_NAME` / `XPC_FLAGS` so spawned processes do not masquerade as
///   `com.x86sim.openurl` when talking to XPC / TCC services (darwinkit#65).
/// - Defaults user-supplied host binaries to `X86SIM_SPAWN_UID=501` (matching macOS `xcrun simctl spawn`, where
///   `getuid()/geteuid() == 501` and POSIX mode bits like `chmod 0000` are enforced) unless the caller explicitly
///   sets `X86SIM_SPAWN_UID` (e.g. `--uid 0`).
pub fn prepare_spawn_env(env: &Map<String, Value>, is_host_binary: bool) -> Map<String, Value> {
    let mut out = env.clone();
    out.entry("XPC_SERVICE_NAME".to_string()).or_insert_with(|| json!("0"));
    out.entry("XPC_FLAGS".to_string()).or_insert_with(|| json!("0x0"));
    if is_host_binary {
        out.entry("X86SIM_SPAWN_UID".to_string()).or_insert_with(|| json!("501"));
    }
    out
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn sanitize_bundle_component(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
        .collect();
    if out.len() > 40 {
        out.truncate(40);
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "bin".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Stages a host binary inside `<data_dir>/tmp/` for `x86sim spawn`:
/// - By default, stages inside a per-invocation `<data_dir>/tmp/x86sim-spawn-<rand>.app/<exe>` bundle with
///   either a matching `.app` sibling `Info.plist` or a minimal unconfigured `Info.plist` (`CFBundleIdentifier`,
///   `CFBundleExecutable`, `CFBundlePackageType=APPL`, zero privacy usage descriptions) so iOS `tccd` resolves
///   a fresh bundle identity and returns `kTCCAccessPreflightUnknown` / `EKAuthorizationStatusNotDetermined (0)`
///   instead of failing closed with `Denied (2)` (darwinkit#65).
/// - Set `X86SIM_SPAWN_NO_BUNDLE=1` to opt out and stage as a flat file (`X86SIM_SPAWN_NO_BUNDLE=0` in `env`
///   overrides a host `=1`).
fn stage_spawn_binary(data_dir: &Path, prog: &Path, env: &Map<String, Value>) -> Result<(String, PathBuf, bool)> {
    use std::os::unix::fs::PermissionsExt;
    let rand = rand_hex(8);
    let raw_name = prog
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "spawned".to_string());
    let no_bundle = env
        .get("X86SIM_SPAWN_NO_BUNDLE")
        .and_then(Value::as_str)
        .map(|v| v == "1")
        .unwrap_or_else(|| std::env::var("X86SIM_SPAWN_NO_BUNDLE").as_deref() == Ok("1"));
    if no_bundle {
        let tmp_dir = data_dir.join("tmp");
        std::fs::create_dir_all(&tmp_dir).with_context(|| format!("x86sim spawn: create {}", tmp_dir.display()))?;
        let rel = format!("tmp/x86sim-spawn-{rand}-{raw_name}");
        let local = data_dir.join(&rel);
        if let Err(e) = std::fs::copy(prog, &local) {
            let _ = std::fs::remove_file(&local);
            return Err(e).with_context(|| format!("x86sim spawn: {}", prog.display()));
        }
        let _ = std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o755));
        return Ok((rel, local, false));
    }

    // Avoid colliding with `<bundle_dir>/Info.plist` if the binary itself is named `Info.plist`.
    let exe_name = if raw_name.eq_ignore_ascii_case("Info.plist") {
        "spawned".to_string()
    } else {
        raw_name
    };

    let bundle_rel = format!("tmp/x86sim-spawn-{rand}.app");
    let bundle_dir = data_dir.join(&bundle_rel);
    std::fs::create_dir_all(&bundle_dir).with_context(|| format!("x86sim spawn: create {}", bundle_dir.display()))?;
    let _ = std::fs::set_permissions(&bundle_dir, std::fs::Permissions::from_mode(0o755));

    let local_exe = bundle_dir.join(&exe_name);
    if let Err(e) = std::fs::copy(prog, &local_exe) {
        let _ = std::fs::remove_dir_all(&bundle_dir);
        return Err(e).with_context(|| format!("x86sim spawn: {}", prog.display()));
    }
    let _ = std::fs::set_permissions(&local_exe, std::fs::Permissions::from_mode(0o755));

    let dst_plist = bundle_dir.join("Info.plist");
    // Only adopt a sibling Info.plist when `prog` lives directly inside a `.app` bundle and its
    // `CFBundleExecutable` matches `exe_name` (or is absent), avoiding unrelated sibling plists.
    let sibling_plist = prog
        .parent()
        .filter(|p| p.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("app")))
        .map(|p| p.join("Info.plist"))
        .filter(|p| {
            p.is_file()
                && !prog.file_name().is_some_and(|n| n.eq_ignore_ascii_case("Info.plist"))
                && crate::mksimdevice::read_dict(p).is_some_and(|d| {
                    d.get("CFBundleExecutable")
                        .and_then(plist::Value::as_string)
                        .is_none_or(|e| e == exe_name)
                })
        });
    let plist_res = if let Some(src_plist) = sibling_plist {
        std::fs::copy(&src_plist, &dst_plist).map(|_| ())
    } else {
        let stem = prog
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| exe_name.clone());
        let bid = format!("com.darwinkit.spawn.{}.{}", sanitize_bundle_component(&stem), rand);
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n\
             <dict>\n\
             \t<key>CFBundleIdentifier</key>\n\
             \t<string>{}</string>\n\
             \t<key>CFBundleExecutable</key>\n\
             \t<string>{}</string>\n\
             \t<key>CFBundlePackageType</key>\n\
             \t<string>APPL</string>\n\
             </dict>\n\
             </plist>\n",
            xml_escape(&bid),
            xml_escape(&exe_name),
        );
        std::fs::write(&dst_plist, xml)
    };
    if let Err(e) = plist_res {
        let _ = std::fs::remove_dir_all(&bundle_dir);
        return Err(e).with_context(|| format!("x86sim spawn: write {}", dst_plist.display()));
    }
    let _ = std::fs::set_permissions(&dst_plist, std::fs::Permissions::from_mode(0o644));

    Ok((format!("{bundle_rel}/{exe_name}"), bundle_dir, true))
}

/// simctl spawn: a program file here is copied into the device's tmp and run; otherwise `prog` is the runtime's (a
/// path in its root, or a name in its PATH, e.g. `spawn log stream`). Its wait status (run_in_device).
pub fn spawn(dev: &Dev, prog: &str, args: &[String], env: &Map<String, Value>, timeout: f64, out: &mut dyn FnMut(&[u8]), err: &mut dyn FnMut(&str)) -> Result<Option<i32>> {
    if !Path::new(prog).is_file() {
        let envf = dev.dir.join("sim.env");
        std::fs::metadata(&envf).with_context(|| format!("x86sim spawn: {}", envf.display()))?;
        let root = dev.sim_env("SIMULATOR_ROOT").unwrap_or_default();
        let path = runtime_program(&root, prog).ok_or_else(|| fail(2, format!("x86sim spawn: no {prog} here or in the simulator")))?;
        let spawn_env = prepare_spawn_env(env, false);
        return run_in_device(dev, &path, args, &spawn_env, timeout, out, err);
    }
    let (rel, cleanup, is_dir) = stage_spawn_binary(&dev.data(), Path::new(prog), env)?;
    let spawn_env = prepare_spawn_env(env, true);
    let r = run_in_device(dev, &rel, args, &spawn_env, timeout, out, err);
    if is_dir {
        let _ = std::fs::remove_dir_all(&cleanup);
    } else {
        let _ = std::fs::remove_file(&cleanup);
    }
    r
}

/// simctl's answer for a command that needs the device booted, when it is not: SimError 405, exit 149
pub fn need_booted(dev: &Dev) -> Result<()> {
    if crate::devlife::running(&crate::devlife::realpath(&dev.dir)) {
        return Ok(());
    }
    Err(sim_error("com.apple.CoreSimulator.SimError", 405, &["Unable to lookup in current state: Shutdown"], None))
}

/// A value as Foundation's -[NSDictionary description] prints it (simctl appinfo / listapps / monitor): old-style
/// plist, keys sorted, 4 spaces per level, a nested container's brace on its key's line after 4 spaces; strings
/// quoted unless only letters and digits.
pub fn nsdesc(v: &Value) -> String {
    nsdesc_at(v, 0)
}

fn nsdesc_at(v: &Value, level: usize) -> String {
    let (ind, inner) = ("    ".repeat(level), "    ".repeat(level + 1));
    let nested = |x: &Value| format!("{}{}", if x.is_object() || x.is_array() { inner.as_str() } else { "" }, nsdesc_at(x, level + 1));
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            format!("{{\n{}{ind}}}", keys.iter().map(|k| format!("{inner}{} = {};\n", nsdesc_str(k), nested(&m[*k]))).collect::<String>())
        }
        Value::Array(a) if a.is_empty() => format!("(\n{ind})"),
        Value::Array(a) => format!("(\n{}\n{ind})", a.iter().map(|e| format!("{inner}{}", nested(e))).collect::<Vec<_>>().join(",\n")),
        Value::Bool(b) => (*b as u8).to_string(),
        Value::Number(n) => n.to_string(),
        Value::Null => nsdesc_str("None"),
        Value::String(s) => nsdesc_str(s),
    }
}

fn nsdesc_str(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric()) {
        return s.to_string();
    }
    let body: String = s
        .chars()
        .map(|c| match c {
            '"' => "\\\"".into(),
            '\\' => "\\\\".into(),
            '\n' => "\\n".into(),
            '\t' => "\\t".into(),
            c if c.is_ascii() => c.to_string(),
            c => format!("\\U{:04x}", c as u32),
        })
        .collect();
    format!("\"{body}\"")
}

/// A directory as NSURL writes it: file:// + the percent-encoded path + "/"
pub fn file_url(path: &str) -> String {
    const SAFE: &[u8] = b"/-._~!$&'()*+,;=:@";
    let enc: String = path.trim_end_matches('/').bytes().map(|b| if b.is_ascii_alphanumeric() || SAFE.contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    format!("file://{enc}/")
}

/// A property list file's top dictionary (XML or binary)
pub fn plist_dict(p: &Path) -> Option<plist::Dictionary> {
    plist::Value::from_file(p).ok()?.into_dictionary()
}

/// The app's English InfoPlist strings (InfoPlist~<device>.strings first, as the bundle loader picks them)
pub fn bundle_strings(app: &Path, suffix: &str) -> plist::Dictionary {
    let names = [format!("InfoPlist~{suffix}.strings"), "InfoPlist.strings".to_string()];
    ["en.lproj", "English.lproj", "Base.lproj"].iter().flat_map(|lp| names.iter().map(move |n| app.join(lp).join(n))).find_map(|p| plist_dict(&p)).unwrap_or_default()
}

/// simctl appinfo's dictionary for an app, from host/openurl's LSApplicationProxy answer and the bundle's files
/// (CFBundleName, SBAppTags, App Clip). Paths are this computer's, as get_app_container prints them.
pub fn appinfo_dict(dev: &Dev, info: &Value) -> Value {
    let path = linux_path(info["Path"].as_str().unwrap_or(""));
    let plist = plist_dict(&Path::new(&path).join("Info.plist")).unwrap_or_default();
    let suffix = dev.sim_env("SIMULATOR_LEGACY_ASSET_SUFFIX").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "iphone".into());
    let loc = bundle_strings(Path::new(&path), &suffix);
    let s = |d: &plist::Dictionary, k: &str| d.get(k).and_then(|v| v.as_string()).filter(|v| !v.is_empty()).map(String::from);
    let kind = info["ApplicationType"].as_str().unwrap_or("");
    let bid = info["CFBundleIdentifier"].as_str().unwrap_or("");
    let tags: Vec<&str> = plist.get("SBAppTags").and_then(|t| t.as_array()).into_iter().flatten().filter_map(|t| t.as_string()).collect();
    let name = s(&loc, "CFBundleName").or_else(|| s(&plist, "CFBundleName")).map(Value::from).or_else(|| info.get("CFBundleExecutable").cloned());
    let groups: Map<String, Value> = info["GroupContainers"].as_object().into_iter().flatten().map(|(g, p)| (g.clone(), json!(file_url(&linux_path(p.as_str().unwrap_or("")))))).collect();
    let user = kind == "User";
    let mut d = json!({
        "ApplicationType": kind, "Bundle": file_url(&path), "CFBundleIdentifier": bid, "GroupContainers": groups, "Path": path, "SBAppTags": tags,
        // Apple's values: an app installed by a developer (every User app in a simulator) is removable
        "IsAppClip": plist.get("NSAppClip").is_some_and(|v| v.as_dictionary().is_some()) as i64,
        "IsDeveloperApp": user as i64, "IsFirstParty": bid.starts_with("com.apple.") as i64, "IsHidden": tags.contains(&"hidden") as i64, "IsRemovable": user as i64,
    });
    for k in ["CFBundleDisplayName", "CFBundleExecutable", "CFBundleShortVersionString", "CFBundleVersion"] {
        if let Some(v) = info.get(k).filter(|v| !v.is_null()) {
            d[k] = v.clone();
        }
    }
    if let Some(n) = name.filter(|n| !n.is_null()) {
        d["CFBundleName"] = n;
    }
    if user {
        d["BundleContainer"] = json!(file_url(&Path::new(&path).parent().unwrap_or(Path::new("/")).to_string_lossy()));
    }
    if let Some(dc) = info["DataContainer"].as_str().filter(|s| !s.is_empty()) {
        d["DataContainer"] = json!(file_url(&linux_path(dc)));
    }
    d
}

/// simctl appinfo <device> <bundle id>: the installed app's information, as Foundation prints a dictionary
pub fn appinfo(dev: &Dev, bid: &str) -> Result<String> {
    need_booted(dev)?;
    let r = request(dev, "container", json!({"bundle": bid}), 60)?;
    if !ok(&r) {
        let first = format!("Simulator device failed to lookup application properties for {bid}.");
        let why = "No application record found for that bundle identifier";
        return Err(sim_error("NSPOSIXErrorDomain", 3, &[&first, why], Some(("NSPOSIXErrorDomain", 3, &["Application not found", why]))));
    }
    Ok(nsdesc(&appinfo_dict(dev, &r["app"])))
}

/// simctl install_app_data <device> <path.xcappdata>: the app's data container replaced by the package's AppData/ (the
/// app named by AppDataInfo.plist's CFBundleIdentifier, terminated first when it runs), with Apple's checks and
/// messages. (On Apple's iOS 27.2 simulator the replacement itself fails: containermanagerd error 55.)
pub fn install_app_data(dev: &Dev, pkg: &str) -> Result<()> {
    need_booted(dev)?;
    let pkg = std::path::absolute(pkg).unwrap_or_else(|_| PathBuf::from(pkg));
    let (infop, appdata) = (pkg.join("AppDataInfo.plist"), pkg.join("AppData"));
    let bad = |why: &str, hint: &str, under: &str| {
        let lines = ["Simulator device failed to install application data container.", why, hint];
        sim_error("NSPOSIXErrorDomain", 22, &lines, Some(("NSPOSIXErrorDomain", 22, &[under, why])))
    };
    if !(infop.is_file() && appdata.is_dir()) {
        let why = format!(
            "The data package was not valid. (AppDataInfo.plist exists = {}, AppData exists = {}, AppData is directory = {})",
            infop.exists() as i32,
            appdata.exists() as i32,
            appdata.is_dir() as i32
        );
        return Err(bad(&why, "Provide a path to a valid app data package.", "Failed to install the requested app data package"));
    }
    let bid = plist_dict(&infop).and_then(|p| p.get("CFBundleIdentifier")?.as_string().map(String::from)).unwrap_or_default();
    let r = if bid.is_empty() { json!({}) } else { request(dev, "container", json!({"bundle": bid}), 60)? };
    if !ok(&r) {
        let why = "The app data package corresponds to an app that isn't currently installed.";
        return Err(bad(why, "Provide install the app first, then try again.", "Failed to install the requested application data container"));
    }
    let Some(dc) = r["app"]["DataContainer"].as_str().filter(|s| !s.is_empty()) else {
        return Err(sim_error(
            "com.apple.containermanager",
            55,
            &["Simulator device failed to install application data container.", "Could not get the existing data container location for the app."],
            None,
        ));
    };
    let dc = PathBuf::from(linux_path(dc));
    if pidof(dev, &bid, 0.0)?.is_some() {
        let _ = request(dev, "terminate", json!({"bundle": bid}), 60);
        let end = Instant::now() + Duration::from_secs(10);
        while pidof(dev, &bid, 0.0)?.is_some() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    let io = |e: std::io::Error| anyhow::anyhow!("x86sim install_app_data: {e}");
    // containermanagerd's record of the container stays
    for e in std::fs::read_dir(&dc).map_err(io)?.flatten().filter(|e| e.file_name() != ".com.apple.mobile_container_manager.metadata.plist") {
        let p = e.path();
        if p.is_dir() && !p.is_symlink() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) }.map_err(io)?;
    }
    for e in std::fs::read_dir(&appdata).map_err(io)?.flatten() {
        copy_tree(&e.path(), &dc.join(e.file_name())).map_err(io)?;
    }
    // the layout containermanagerd gives every app container, where the package leaves a folder out
    for sub in ["Documents", "Library", "Library/Caches", "Library/Preferences", "SystemData", "tmp"] {
        std::fs::create_dir_all(dc.join(sub)).map_err(io)?;
    }
    // cfprefsd keeps the preferences it read: the app's next start must read the package's
    if std::fs::read_dir(dc.join("Library/Preferences")).map_err(io)?.next().is_some() {
        restart_cfprefsd(dev);
    }
    Ok(())
}

/// A file, symlink (as a link) or directory copied with its mode and times
fn copy_tree(s: &Path, t: &Path) -> std::io::Result<()> {
    let m = std::fs::symlink_metadata(s)?;
    if m.file_type().is_symlink() {
        return std::os::unix::fs::symlink(std::fs::read_link(s)?, t);
    }
    if m.is_dir() {
        std::fs::create_dir(t)?;
        for e in std::fs::read_dir(s)? {
            let e = e?;
            copy_tree(&e.path(), &t.join(e.file_name()))?;
        }
    } else {
        std::fs::copy(s, t)?;
    }
    std::fs::set_permissions(t, m.permissions())?;
    std::fs::File::open(t)?.set_times(std::fs::FileTimes::new().set_accessed(m.accessed()?).set_modified(m.modified()?))
}

/// Host PIDs inside `dev`'s `launchd_sim` subtree whose executable (argv[0], or argv[1] under arm64host/mldr)
/// ends with `suffix` (e.g. `"/CoreSimulatorBridge"` or `"/openurl"`).
fn dev_daemon_pids(dev: &Dev, suffix: &str) -> Vec<u32> {
    let Some(pids) = dev_subtree_pids(dev) else { return Vec::new() };
    let mut out = Vec::new();
    for p in pids {
        let Ok(cl) = std::fs::read(format!("/proc/{p}/cmdline")) else { continue };
        let mut parts = cl.split(|c| *c == 0).take(2).map(|a| String::from_utf8_lossy(a));
        let a0 = parts.next().unwrap_or_default();
        let a1 = parts.next().unwrap_or_default();
        let matches = a0.ends_with(suffix)
            || ((a0.ends_with("/arm64host") || a0.ends_with("/mldr")) && a1.ends_with(suffix));
        if matches {
            out.push(p);
        }
    }
    out
}

/// True when `com.x86sim.openurl` is alive inside `dev`'s `launchd_sim` subtree.
pub(crate) fn openurl_alive(dev: &Dev) -> bool {
    !dev_daemon_pids(dev, "/openurl").is_empty()
}

/// Restarts `dev`'s `CoreSimulatorBridge` process(es) so `launchd_sim` (`KeepAlive: true`) respawns a fresh bridge
/// instance when a prior call wedged CoreSimulatorBridge (issue #89). Sends `SIGTERM`, waits briefly, and escalates
/// to `SIGKILL` if the wedged process does not exit. Scoped strictly to `dev`'s subtree.
pub(crate) fn restart_bridge(dev: &Dev) -> bool {
    let pids = dev_daemon_pids(dev, "/CoreSimulatorBridge");
    let mut signaled = Vec::new();
    for &p in &pids {
        // SAFETY: plain libc call on a live PID belonging to this device's launchd_sim subtree
        if unsafe { libc::kill(p as i32, libc::SIGTERM) } == 0 {
            signaled.push(p);
        }
    }
    if signaled.is_empty() {
        return false;
    }
    let deadline = Instant::now() + Duration::from_millis(300);
    while Instant::now() < deadline {
        if signaled.iter().all(|&p| pid_is_zombie(p)) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    for &p in &signaled {
        if !pid_is_zombie(p) {
            // SAFETY: plain libc call escalating on a still-live wedged CoreSimulatorBridge in dev's subtree
            unsafe { libc::kill(p as i32, libc::SIGKILL) };
        }
    }
    true
}

/// Ends the device's cfprefsd processes (TERM, by pid; launchd starts them on demand, clients reconnect)
fn restart_cfprefsd(dev: &Dev) {
    let mark = format!("{DVIEW}{}/data", crate::devlife::realpath(&dev.dir).display());
    for p in proc_pids() {
        let comm = std::fs::read_to_string(format!("/proc/{p}/comm")).unwrap_or_default();
        let cl = std::fs::read(format!("/proc/{p}/cmdline")).unwrap_or_default();
        let env = std::fs::read(format!("/proc/{p}/environ")).unwrap_or_default();
        if matches!(comm.trim(), "cfprefsd" | "mldr") && cl.split(|c| *c == 0).next().is_some_and(|a| a.ends_with(b"/cfprefsd")) && env.windows(mark.len()).any(|w| w == mark.as_bytes()) {
            // SAFETY: plain libc call, by pid
            unsafe { libc::kill(p as i32, libc::SIGTERM) };
        }
    }
}

/// simctl icloud_sync <device>: a device nobody signed into iCloud answers BRCloudDocsErrorDomain 153, as Apple's
pub fn icloud_sync(dev: &Dev) -> Result<()> {
    need_booted(dev)?;
    let under: &[&str] = &["The operation couldn\u{2019}t be completed. (BRCloudDocsErrorDomain error 153.)"];
    Err(sim_error("BRCloudDocsErrorDomain", 153, &["Simulator device failed to trigger iCloud sync."], Some(("BRCloudDocsErrorDomain", 153, under))))
}

/// Validates a bundle identifier before using it in `--console` host paths: strict `[A-Za-z0-9._-]+`,
/// no `..`, no leading `.` or `-`, no path separators, NULs, or control characters.
pub fn validate_console_bundle_id(bundle: &str) -> Result<()> {
    anyhow::ensure!(
        !bundle.is_empty()
            && !bundle.starts_with(['.', '-'])
            && !bundle.contains("..")
            && bundle.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')),
        "x86sim launch: invalid bundle identifier {bundle:?}"
    );
    Ok(())
}

/// Opens (creating if needed) `<data>/tmp/x86sim-console` using `openat(..., O_DIRECTORY | O_NOFOLLOW)` at every step
/// so guest-planted symlinks at `tmp` or `x86sim-console` are refused without TOCTOU races.
pub fn open_console_dir(data: &Path) -> Result<std::os::fd::OwnedFd> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let c_data = CString::new(data.as_os_str().as_bytes()).context("x86sim launch: invalid device data path")?;
    // SAFETY: c_data is NUL-terminated
    let raw = unsafe { libc::open(c_data.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    anyhow::ensure!(raw >= 0, "x86sim launch: {}: {}", data.display(), std::io::Error::last_os_error());
    // SAFETY: raw >= 0 is exclusively owned by us
    let data_fd = unsafe { OwnedFd::from_raw_fd(raw) };

    let step = |parent: &OwnedFd, name: &str, display: &Path| -> Result<OwnedFd> {
        let c = CString::new(name).context("x86sim launch: invalid console dir name")?;
        // SAFETY: c is NUL-terminated and parent is a valid directory fd
        if unsafe { libc::mkdirat(parent.as_raw_fd(), c.as_ptr(), 0o755) } != 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EEXIST) {
                return Err(e).with_context(|| format!("x86sim launch: {}", display.display()));
            }
        }
        // SAFETY: O_DIRECTORY | O_NOFOLLOW refuses symlinks and non-directories atomically
        let fd = unsafe { libc::openat(parent.as_raw_fd(), c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        anyhow::ensure!(fd >= 0, "x86sim launch: refusing to follow symlink at {}: {}", display.display(), std::io::Error::last_os_error());
        // SAFETY: fd >= 0 is exclusively owned by us
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    };

    let tmp_fd = step(&data_fd, "tmp", &data.join("tmp"))?;
    step(&tmp_fd, "x86sim-console", &data.join("tmp/x86sim-console"))
}

/// Atomically creates or truncates a console log file inside `console_dir` without following symlinks (`O_NOFOLLOW`).
/// A pre-existing symlink with the same name is unlinked first so its host target is never touched.
pub fn create_console_file(console_dir: &std::os::fd::OwnedFd, name: &str) -> Result<()> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};

    anyhow::ensure!(
        !name.is_empty() && name != "." && name != ".." && !name.contains('/') && !name.contains('\0'),
        "x86sim launch: invalid console file name {name:?}"
    );
    let c = CString::new(name).context("x86sim launch: invalid console file name")?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: c is NUL-terminated and st is a valid out-parameter
    if unsafe { libc::fstatat(console_dir.as_raw_fd(), c.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } == 0
        && (st.st_mode & libc::S_IFMT) == libc::S_IFLNK
    {
        // SAFETY: unlinks only the symlink entry itself inside console_dir
        if unsafe { libc::unlinkat(console_dir.as_raw_fd(), c.as_ptr(), 0) } != 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| format!("x86sim launch: unlinking symlink {name:?}"));
        }
    }
    // SAFETY: O_NOFOLLOW refuses any symlink raced in after unlinkat; O_NONBLOCK prevents blocking on a raced FIFO
    let fd = unsafe {
        libc::openat(
            console_dir.as_raw_fd(),
            c.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            0o644 as libc::c_uint,
        )
    };
    anyhow::ensure!(fd >= 0, "x86sim launch: {name}: {}", std::io::Error::last_os_error());
    // SAFETY: fd >= 0 is exclusively owned by us; verify regular file via fstat then close
    let f = unsafe { std::fs::File::from_raw_fd(fd) };
    anyhow::ensure!(f.metadata()?.is_file(), "x86sim launch: {name} is not a regular file");
    Ok(())
}

/// Reads bytes appended after `*pos` to a console file inside `console_dir`, using `openat(..., O_NOFOLLOW)`
/// and `fstat` regular-file verification so guest-planted symlinks or FIFOs are never read.
pub fn read_console_from(console_dir: &std::os::fd::OwnedFd, name: &str, pos: &mut u64) -> Vec<u8> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};

    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return vec![];
    }
    let Ok(c) = CString::new(name) else { return vec![] };
    // SAFETY: c is NUL-terminated and console_dir is a valid directory fd; O_NONBLOCK avoids hanging on a FIFO
    let fd = unsafe {
        libc::openat(
            console_dir.as_raw_fd(),
            c.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return vec![];
    }
    // SAFETY: fd >= 0 is exclusively owned by us
    let mut f = unsafe { std::fs::File::from_raw_fd(fd) };
    if !f.metadata().is_ok_and(|m| m.is_file()) {
        return vec![];
    }
    let mut b = vec![];
    let _ = f.seek(SeekFrom::Start(*pos)).and_then(|_| f.read_to_end(&mut b));
    *pos += b.len() as u64;
    b
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exit::code;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("simctl-test-{tag}-{}-{}", std::process::id(), rand_hex(6)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn nsdesc_websheet() {
        let d = json!({"ApplicationType": "System", "Bundle": "file:///r/iOS%2027.2.simruntime/RuntimeRoot/Applications/WebSheet.app/",
             "CFBundleDisplayName": "WebSheet", "CFBundleExecutable": "WebSheet", "CFBundleIdentifier": "com.apple.WebSheet",
             "CFBundleName": "WebSheet", "CFBundleShortVersionString": "1.0", "CFBundleVersion": "1.0", "GroupContainers": {},
             "IsAppClip": 0, "IsDeveloperApp": 0, "IsFirstParty": 1, "IsHidden": 1, "IsRemovable": 0,
             "Path": "/r/iOS 27.2.simruntime/RuntimeRoot/Applications/WebSheet.app", "SBAppTags": ["hidden"]});
        let want = "{\n    ApplicationType = System;\n    Bundle = \"file:///r/iOS%2027.2.simruntime/RuntimeRoot/Applications/WebSheet.app/\";\n    CFBundleDisplayName = WebSheet;\n    CFBundleExecutable = WebSheet;\n    CFBundleIdentifier = \"com.apple.WebSheet\";\n    CFBundleName = WebSheet;\n    CFBundleShortVersionString = \"1.0\";\n    CFBundleVersion = \"1.0\";\n    GroupContainers =     {\n    };\n    IsAppClip = 0;\n    IsDeveloperApp = 0;\n    IsFirstParty = 1;\n    IsHidden = 1;\n    IsRemovable = 0;\n    Path = \"/r/iOS 27.2.simruntime/RuntimeRoot/Applications/WebSheet.app\";\n    SBAppTags =     (\n        hidden\n    );\n}";
        assert_eq!(nsdesc(&d), want);
        // Apple's monitor lines: quoted keys with '_', numbers bare; an array of dictionaries
        assert_eq!(nsdesc(&json!({"new_state": 2, "notification": "device_state"})), "{\n    \"new_state\" = 2;\n    notification = \"device_state\";\n}");
        assert_eq!(nsdesc(&json!([{"a": 1}])), "(\n        {\n        a = 1;\n    }\n)");
        assert_eq!(nsdesc(&json!("café \"x\"")), "\"caf\\U00e9 \\\"x\\\"\"");
        assert_eq!(nsdesc(&json!([])), "(\n)");
        assert_eq!(nsdesc(&json!(true)), "1");
        assert_eq!(file_url("/a/iOS 27.2.simruntime/X.app"), "file:///a/iOS%2027.2.simruntime/X.app/");
        assert_eq!(file_url("/caf\u{e9}"), "file:///caf%C3%A9/");
    }

    #[test]
    fn errors() {
        let e = sim_error("com.apple.CoreSimulator.SimError", 405, &["Unable to lookup in current state: Shutdown"], None);
        assert_eq!(code(&e), 149);
        assert_eq!(e.to_string(), "An error was encountered processing the command (domain=com.apple.CoreSimulator.SimError, code=405):\nUnable to lookup in current state: Shutdown");
        let r = json!({"ok": false, "nserror": {"error_domain": "FBSOpenApplicationServiceErrorDomain", "error_code": 4, "description": "The request to open \"x\" failed.",
            "userInfo": {"NSLocalizedFailureReason": "why"}}});
        let e = check_bridge(r, "launch", Some("x")).unwrap_err();
        assert_eq!(code(&e), 4);
        assert_eq!(e.to_string(), "An error was encountered processing the command (domain=FBSOpenApplicationServiceErrorDomain, code=4):\nSimulator device failed to launch x.\nwhy\nUnderlying error (domain=FBSOpenApplicationServiceErrorDomain, code=4):\n\tThe request to open \"x\" failed.\n\twhy");
        assert_eq!(check(json!({"ok": false, "error": "nope"}), "privacy").unwrap_err().to_string(), "x86sim privacy: nope");
        assert_eq!(latlon(" 37.33, -122.03").unwrap(), [37.33, -122.03]);
        assert_eq!(code(&latlon("1,2,3").unwrap_err()), 2);
        assert_eq!((spawn_exit(Some(3 << 8)), spawn_exit(Some(6)), spawn_exit(None)), (3, 134, 1));
    }

    // spawn's program in the simulator: a name in the runtime's PATH, a path in its root; nothing for a missing one,
    // a ".." path or a root outside Darling's view
    #[test]
    fn spawn_runtime_program() {
        let r = tmp("spawnrt");
        for p in ["usr/bin/log", "bin/launchctl", "usr/libexec/testmanagerd"] {
            std::fs::create_dir_all(r.join(p).parent().unwrap()).unwrap();
            std::fs::write(r.join(p), "").unwrap();
        }
        let rs = r.to_string_lossy().into_owned();
        let root = format!("{DVIEW}{rs}");
        assert_eq!(runtime_program(&root, "log"), Some(format!("{root}/usr/bin/log")));
        assert_eq!(runtime_program(&root, "launchctl"), Some(format!("{root}/bin/launchctl")));
        assert_eq!(runtime_program(&root, "/usr/libexec/testmanagerd"), Some(format!("{root}/usr/libexec/testmanagerd")));
        assert_eq!(runtime_program(&root, "testmanagerd"), None);
        assert_eq!(runtime_program(&root, "/usr/bin/../libexec/testmanagerd"), None);
        assert_eq!(runtime_program(&rs, "log"), None);
        std::fs::remove_dir_all(r).unwrap();
    }

    #[test]
    fn spawn_env_defaults_and_overrides() {
        let base = Map::new();
        let host_env = prepare_spawn_env(&base, true);
        assert_eq!(host_env.get("X86SIM_SPAWN_UID"), Some(&json!("501")));
        assert_eq!(host_env.get("XPC_SERVICE_NAME"), Some(&json!("0")));
        assert_eq!(host_env.get("XPC_FLAGS"), Some(&json!("0x0")));

        let rt_env = prepare_spawn_env(&base, false);
        assert_eq!(rt_env.get("X86SIM_SPAWN_UID"), None);
        assert_eq!(rt_env.get("XPC_SERVICE_NAME"), Some(&json!("0")));
        assert_eq!(rt_env.get("XPC_FLAGS"), Some(&json!("0x0")));

        let mut explicit = Map::new();
        explicit.insert("X86SIM_SPAWN_UID".into(), json!("0"));
        explicit.insert("XPC_SERVICE_NAME".into(), json!("com.example.custom"));
        let overridden = prepare_spawn_env(&explicit, true);
        assert_eq!(overridden.get("X86SIM_SPAWN_UID"), Some(&json!("0")));
        assert_eq!(overridden.get("XPC_SERVICE_NAME"), Some(&json!("com.example.custom")));
    }

    #[test]
    fn spawn_stages_temp_app_bundle_and_preserves_sibling_plist() {
        let root = tmp("spawnstage");
        let data = root.join("data");
        std::fs::create_dir_all(data.join("tmp")).unwrap();
        let src_dir = root.join("src");
        std::fs::create_dir_all(&src_dir).unwrap();

        // 1. Bare executable (with XML-special char) gets a temporary .app bundle + minimal unconfigured Info.plist
        let bare = src_dir.join("test&1.kexe");
        std::fs::write(&bare, b"macho").unwrap();
        let (rel, cleanup, is_dir) = stage_spawn_binary(&data, &bare, &Map::new()).unwrap();
        assert!(is_dir);
        assert!(rel.starts_with("tmp/x86sim-spawn-") && rel.ends_with(".app/test&1.kexe"), "rel={rel}");
        assert!(data.join(&rel).is_file());
        let pl = plist::Value::from_file(cleanup.join("Info.plist")).unwrap();
        let dict = pl.as_dictionary().unwrap();
        let bid = dict.get("CFBundleIdentifier").and_then(|v| v.as_string()).unwrap();
        assert!(bid.starts_with("com.darwinkit.spawn.test-1."), "bid={bid}");
        assert_eq!(dict.get("CFBundleExecutable").and_then(|v| v.as_string()), Some("test&1.kexe"));
        assert_eq!(dict.get("CFBundlePackageType").and_then(|v| v.as_string()), Some("APPL"));
        assert!(dict.get("NSCalendarsFullAccessUsageDescription").is_none());
        std::fs::remove_dir_all(&cleanup).unwrap();

        // 2. Sibling Info.plist is preserved verbatim
        let bundled_dir = root.join("Custom.app");
        std::fs::create_dir_all(&bundled_dir).unwrap();
        let bundled_exe = bundled_dir.join("Custom");
        std::fs::write(&bundled_exe, b"macho").unwrap();
        let custom_plist = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>com.example.custom</string></dict></plist>";
        std::fs::write(bundled_dir.join("Info.plist"), custom_plist).unwrap();
        let (_, cleanup2, is_dir2) = stage_spawn_binary(&data, &bundled_exe, &Map::new()).unwrap();
        assert!(is_dir2);
        assert_eq!(std::fs::read_to_string(cleanup2.join("Info.plist")).unwrap(), custom_plist);
        std::fs::remove_dir_all(&cleanup2).unwrap();

        // 3. Explicit X86SIM_SPAWN_NO_BUNDLE=1 opt-out stages flat file
        let mut flat_env = Map::new();
        flat_env.insert("X86SIM_SPAWN_NO_BUNDLE".into(), json!("1"));
        let (rel3, cleanup3, is_dir3) = stage_spawn_binary(&data, &bare, &flat_env).unwrap();
        assert!(!is_dir3);
        assert!(rel3.ends_with("-test&1.kexe"));
        assert!(cleanup3.is_file());
        std::fs::remove_file(&cleanup3).unwrap();

        std::fs::remove_dir_all(root).unwrap();
    }

    // appinfo_dict: Apple's keys from host/openurl's answer + the bundle's files (CFBundleName from an XML
    // InfoPlist~iphone.strings, a binary Info.plist's SBAppTags and NSAppClip, a User app's BundleContainer)
    #[test]
    fn appinfo_from_bundle() {
        let d = tmp("appinfo");
        std::fs::write(d.join("sim.env"), "SIMULATOR_LEGACY_ASSET_SUFFIX=iphone\n").unwrap();
        let app = d.join("data/Containers/Bundle/Application/AAAA/Demo.app");
        std::fs::create_dir_all(app.join("en.lproj")).unwrap();
        let mut info = plist::Dictionary::new();
        info.insert("CFBundleName".into(), "Plain".into());
        info.insert("SBAppTags".into(), plist::Value::Array(vec!["hidden".into()]));
        info.insert("NSAppClip".into(), plist::Value::Dictionary(plist::Dictionary::new()));
        plist::Value::Dictionary(info).to_file_binary(app.join("Info.plist")).unwrap();
        std::fs::write(app.join("en.lproj/InfoPlist~iphone.strings"), "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>CFBundleName</key><string>Demo Local</string></dict></plist>").unwrap();
        let dc = d.join("data/Containers/Data/Application/BBBB");
        let (a, c) = (app.to_string_lossy().into_owned(), dc.to_string_lossy().into_owned());
        let info = json!({"ApplicationType": "User", "CFBundleIdentifier": "com.example.demo", "CFBundleDisplayName": "Demo",
            "CFBundleExecutable": "Demo", "CFBundleVersion": "1", "Path": format!("{DVIEW}{a}"),
            "DataContainer": format!("{DVIEW}{c}"), "GroupContainers": {"group.example": "/Volumes/SystemRoot/g x"}});
        let r = appinfo_dict(&Dev::new(&d), &info);
        assert_eq!(r["CFBundleName"], "Demo Local");
        assert_eq!([&r["IsHidden"], &r["IsAppClip"], &r["IsDeveloperApp"], &r["IsFirstParty"], &r["IsRemovable"]], [&json!(1), &json!(1), &json!(1), &json!(0), &json!(1)]);
        assert_eq!((r["Path"].as_str(), r["Bundle"].clone()), (Some(a.as_str()), json!(format!("file://{a}/"))));
        assert_eq!(r["BundleContainer"], format!("file://{}/", app.parent().unwrap().display()));
        assert_eq!(r["DataContainer"], format!("file://{c}/"));
        assert_eq!(r["GroupContainers"], json!({"group.example": "file:///g%20x/"}));
        assert!(r.get("CFBundleShortVersionString").is_none());
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn privacy_services_include_calendar_add() {
        assert!(PRIVACY_SERVICES.contains(&"calendar"));
        assert!(PRIVACY_SERVICES.contains(&"calendar-add"));
        assert!(PRIVACY_SERVICES.contains(&"photos-add"));
        assert!(PRIVACY_SERVICES.contains(&"contacts-limited"));
        // Reject grant without bundle id (exit code 2), reject unknown service (exit code 2)
        let d = tmp("privacy_args");
        let dev = Dev::new(&d);
        let err_missing_bid = privacy_cmd(&dev, &["grant".into(), "calendar-add".into()]).unwrap_err();
        assert_eq!(code(&err_missing_bid), 2);
        let err_bad_svc = privacy_cmd(&dev, &["grant".into(), "not-a-service".into(), "com.example.app".into()]).unwrap_err();
        assert_eq!(code(&err_bad_svc), 2);
        assert!(err_bad_svc.to_string().contains("calendar-add"));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn transient_openurl_error_classifies_bridge_malformed_and_permanent_errors() {
        for msg in [
            "x86sim ui: openurl queue remained busy for 20s (req:ui age=20.0s)",
            "x86sim ui: no CoreSimulatorBridge (look up: 1102)",
            "x86sim ui: CoreSimulatorBridge did not answer",
            "x86sim ui: CoreSimulatorBridge did not answer (connection lost)",
            "x86sim ui: CoreSimulatorBridge unexpected reply id 71 (expected 1136)",
            "x86sim ui: CoreSimulatorBridge short reply (12 bytes)",
            "x86sim ui: CoreSimulatorBridge invalid complex reply (8 bytes)",
            "x86sim ui: CoreSimulatorBridge invalid descriptor count 99",
            "x86sim ui: CoreSimulatorBridge unexpected descriptor type 2",
            "x86sim ui: no answer in 30 s",
            "x86sim ui: mach_msg 0x10000003",
        ] {
            assert!(is_transient_openurl_error(msg), "should be transient: {msg}");
        }
        for msg in [
            "x86sim ui: CoreSimulatorBridge: MIG error -303",
            "x86sim ui: CoreSimulatorBridge: MIG error -304",
            "x86sim ui: content_size: one of extra-small...",
        ] {
            assert!(!is_transient_openurl_error(msg), "must NOT be transient: {msg}");
        }
    }

    #[test]
    fn launch_with_recovery_handles_spawned_pid_bridge_restart_and_permanent_errors() {
        // 1. Bridge timed out AFTER FrontBoard actually spawned a new PID -> recycle bridge and return PID without duplicate launch.
        let mut calls1 = 0;
        let mut restarts1 = 0;
        let mut sleeps1 = vec![];
        let pid1 = launch_with_recovery(
            "com.example.app",
            None,
            || {
                calls1 += 1;
                anyhow::bail!("x86sim launch: CoreSimulatorBridge did not answer")
            },
            |_wait, disk_only| {
                assert!(disk_only);
                Ok(Some(4242))
            },
            || {
                restarts1 += 1;
                true
            },
            |d| sleeps1.push(d),
        )
        .unwrap();
        assert_eq!((pid1, calls1, restarts1), (4242, 1, 1));
        assert!(sleeps1.is_empty());

        // 2. Bridge timed out with NO process started -> restart bridge once, wait 750ms, retry succeeds.
        let mut calls2 = 0;
        let mut restarts2 = 0;
        let mut sleeps2 = vec![];
        let pid2 = launch_with_recovery(
            "com.example.app",
            None,
            || {
                calls2 += 1;
                if calls2 == 1 {
                    anyhow::bail!("x86sim launch: CoreSimulatorBridge did not answer")
                } else {
                    Ok(json!({"ok": true, "pid": 5151}))
                }
            },
            |_, _| Ok(None),
            || {
                restarts2 += 1;
                true
            },
            |d| sleeps2.push(d),
        )
        .unwrap();
        assert_eq!((pid2, calls2, restarts2), (5151, 2, 1));
        assert_eq!(sleeps2, vec![Duration::from_millis(750)]);

        // 3. Permanent FBSOpenApplicationServiceErrorDomain code 4 fails fast on attempt 1 with exit code 4 preserved.
        let mut calls3 = 0;
        let mut restarts3 = 0;
        let err3 = launch_with_recovery(
            "com.missing.app",
            None,
            || {
                calls3 += 1;
                check_bridge(
                    json!({"ok": false, "nserror": {"error_domain": "FBSOpenApplicationServiceErrorDomain", "error_code": 4, "description": "not found", "userInfo": {}}}),
                    "launch",
                    Some("com.missing.app"),
                )
            },
            |_, _| Ok(None),
            || {
                restarts3 += 1;
                true
            },
            |_| {},
        )
        .unwrap_err();
        assert_eq!((calls3, restarts3, code(&err3)), (1, 0, 4));
    }

    #[test]
    fn launch_console_bundle_id_rejects_traversal_and_control_chars() {
        assert!(validate_console_bundle_id("com.example.App").is_ok());
        assert!(validate_console_bundle_id("com.apple.MobileSMS").is_ok());
        assert!(validate_console_bundle_id("org.my-app_1.Test").is_ok());
        assert!(validate_console_bundle_id("../../../etc/passwd").is_err());
        assert!(validate_console_bundle_id("com.example..evil").is_err());
        assert!(validate_console_bundle_id("com.example/App").is_err());
        assert!(validate_console_bundle_id("com.example\\App").is_err());
        assert!(validate_console_bundle_id("-rf").is_err());
        assert!(validate_console_bundle_id(".hidden").is_err());
        assert!(validate_console_bundle_id("com.example.App\n").is_err());
        assert!(validate_console_bundle_id("com.example.App\0").is_err());
        assert!(validate_console_bundle_id("").is_err());
    }

    #[test]
    fn console_dir_and_read_refuse_guest_symlinks() {
        let root = std::env::temp_dir().join(format!("x86sim-console-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data = root.join("data");
        let secret = root.join("host-secret.txt");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(&secret, b"TOP_SECRET").unwrap();

        let dirfd = open_console_dir(&data).unwrap();
        create_console_file(&dirfd, "com.example.App.stdout").unwrap();
        let out_file = data.join("tmp/x86sim-console/com.example.App.stdout");
        std::fs::write(&out_file, b"hello ").unwrap();
        let mut pos = 0u64;
        assert_eq!(read_console_from(&dirfd, "com.example.App.stdout", &mut pos), b"hello ");
        assert_eq!(pos, 6);
        std::fs::OpenOptions::new().append(true).open(&out_file).unwrap().write_all(b"world").unwrap();
        assert_eq!(read_console_from(&dirfd, "com.example.App.stdout", &mut pos), b"world");
        assert_eq!(pos, 11);

        // Guest swaps the console stdout file for a symlink to a host secret: O_NOFOLLOW refuses to read it
        std::fs::remove_file(&out_file).unwrap();
        std::os::unix::fs::symlink(&secret, &out_file).unwrap();
        let mut pos2 = 0u64;
        assert!(read_console_from(&dirfd, "com.example.App.stdout", &mut pos2).is_empty());
        assert_eq!(pos2, 0);

        // Re-creating replaces the symlink without truncating or modifying the host secret
        create_console_file(&dirfd, "com.example.App.stdout").unwrap();
        assert_eq!(std::fs::read(&secret).unwrap(), b"TOP_SECRET");
        assert!(!std::fs::symlink_metadata(&out_file).unwrap().file_type().is_symlink());

        // Symlinked tmp or x86sim-console directories are rejected by open_console_dir
        let data2 = root.join("data2");
        std::fs::create_dir_all(&data2).unwrap();
        std::os::unix::fs::symlink(&root, data2.join("tmp")).unwrap();
        assert!(open_console_dir(&data2).is_err());

        let data3 = root.join("data3/tmp");
        std::fs::create_dir_all(&data3).unwrap();
        std::os::unix::fs::symlink(&root, data3.join("x86sim-console")).unwrap();
        assert!(open_console_dir(&root.join("data3")).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }
}
