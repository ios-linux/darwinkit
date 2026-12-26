//! What an app is doing on a phone (`x86sim app-state`, MCP `app_state`): installed or not, its process(es) (the
//! Darwin pid inside the phone, as simctl launch answers), state (foreground / background from the app's own simax
//! reader, suspended when its process is stopped or does not answer), memory and CPU, uptime, and how its last run
//! ended (launchd's exit line). Processes are found in /proc below the phone's launchd_sim, by the app's executable
//! path, as simctl's pidof (crate::simctl::pidof) does.
use crate::instance::Instance;
use crate::json::Schema;
use crate::procs::{mb, status_kb};
use anyhow::{bail, Result};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Default, JsonSchema)]
pub struct Proc {
    /// the pid inside the phone (Darling's pid namespace)
    pub pid: u32,
    /// the Linux pid
    pub host_pid: u32,
    /// foreground, background, suspended, running (no UI reader: not a UIKit process, or not yet)
    pub state: String,
    pub memory_mb: f64,
    /// over the last fraction of a second
    pub cpu_pct: f64,
    pub uptime_ms: u64,
}

#[derive(Debug, Clone, Serialize, Default, JsonSchema)]
pub struct Exit {
    /// launchd's time of the line (the phone's clock)
    pub when: String,
    /// "exit(3)", "SIGABRT", "SIGKILL" ...
    pub how: String,
    /// launchd's line as it is
    pub line: String,
    /// why it died, when that was recorded (an abort reason)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default, JsonSchema)]
pub struct AppState {
    pub bundle_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub installed: bool,
    pub running: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub processes: Vec<Proc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_exit: Option<Exit>,
    /// not an installed app but a process of the system (SpringBoard, a daemon), found by its launchd label
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub system: bool,
}

/// `x86sim app-state --json`, MCP app_state: what the apps are doing
#[derive(Debug, Clone, Serialize, Default, JsonSchema)]
pub struct AppStates {
    pub schema: Schema<1>,
    pub phone: String,
    /// the app asked for, or every running app
    pub apps: Vec<AppState>,
}

/// Installed apps (simctl listapps --json): bundle id -> its Info (Path, CFBundleExecutable, CFBundleDisplayName ...)
/// A device that is off answers at once (its openurl cannot answer: listapps waited its whole 60 s, and sim_capture
/// with it)
pub fn installed(inst: &Instance) -> Result<HashMap<String, Value>> {
    let dev = crate::simctl::Dev::of(inst);
    if !dev.running() {
        bail!("{} is off (start it: sim_start)", inst.name);
    }
    let apps = crate::simctl::listapps(&dev).map_err(|e| anyhow::anyhow!("listapps: {e}"))?;
    Ok(apps.into_iter().collect())
}

/// Resolves installed user and system apps directly from `Info.plist` on disk (zero `host/openurl` IPC),
/// returning the exact fields `app_state`, `why`, and `kill_app` consume (`Path`, `CFBundleExecutable`,
/// `CFBundleDisplayName`, `CFBundleName`). Short-circuits immediately when `target` is matched.
pub(crate) fn installed_on_disk_in(dev: &Path, runtime_root: &Path, target: Option<&str>) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    let ls = |d: PathBuf| std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| e.path());
    let user_apps = ls(dev.join("data/Containers/Bundle/Application")).flat_map(ls);
    let sys_apps = ls(runtime_root.join("Applications"))
        .chain(ls(runtime_root.join("System/Library/CoreServices")));
    for (is_system, app) in user_apps
        .map(|p| (false, p))
        .chain(sys_apps.map(|p| (true, p)))
    {
        if !app.extension().is_some_and(|x| x == "app")
            || app.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'))
        {
            continue;
        }
        let Some(info) = crate::simctl::plist_dict(&app.join("Info.plist")) else {
            continue;
        };
        let Some(bid) = info.get("CFBundleIdentifier").and_then(|v| v.as_string()) else {
            continue;
        };
        if target.is_some_and(|want| want != bid) {
            continue;
        }
        let exe = info
            .get("CFBundleExecutable")
            .and_then(|v| v.as_string())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| app.file_stem().unwrap_or_default().to_string_lossy().into_owned());
        let path = if is_system {
            app.strip_prefix(runtime_root)
                .map(|rel| format!("/{}", rel.to_string_lossy()))
                .unwrap_or_else(|_| app.to_string_lossy().into_owned())
        } else {
            app.to_string_lossy().into_owned()
        };
        let mut entry = serde_json::Map::new();
        entry.insert("Path".into(), json!(path));
        entry.insert("CFBundleExecutable".into(), json!(exe));
        if let Some(name) = info.get("CFBundleDisplayName").and_then(|v| v.as_string()) {
            entry.insert("CFBundleDisplayName".into(), json!(name));
        }
        if let Some(name) = info.get("CFBundleName").and_then(|v| v.as_string()) {
            entry.insert("CFBundleName".into(), json!(name));
        }
        out.insert(bid.to_string(), Value::Object(entry));
        if target.is_some() {
            break;
        }
    }
    out
}

/// Fast-path installed-app lookup for `app_state`/`why`/`kill_app`: reads `Info.plist` directly on disk
/// so steady-state status polls never contend on single-threaded `host/openurl` (`listapps`), falling back
/// to `simctl::listapps` only on a cache miss for a non-running system/non-standard bundle.
fn installed_fast(inst: &Instance, bundle: Option<&str>) -> Result<HashMap<String, Value>> {
    let dev = crate::simctl::Dev::of(inst);
    if !dev.running() {
        bail!("{} is off (start it: sim_start)", inst.name);
    }
    let disk = installed_on_disk_in(&inst.dir, &inst.runtime_root, bundle);
    match bundle {
        Some(b) => {
            if disk.contains_key(b) {
                return Ok(disk);
            }
            if system_state(inst, b).running {
                return Ok(disk);
            }
            installed(inst)
        }
        None => {
            if !disk.is_empty() {
                return Ok(disk);
            }
            installed(inst)
        }
    }
}

pub(crate) fn read(p: &str) -> String {
    std::fs::read(p).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()
}

/// A path inside Darling as the Linux path
pub(crate) fn linux_path(p: &str) -> String {
    for pre in ["/private/Volumes/SystemRoot", "/Volumes/SystemRoot"] {
        if let Some(r) = p.strip_prefix(pre) {
            if r.starts_with('/') {
                return r.to_string();
            }
        }
    }
    p.to_string()
}

pub(crate) struct Row {
    pub ppid: u32,
    pub comm: String,
    pub ticks: u64,
    pub start: u64,
    pub state: char,
}

pub(crate) fn scan() -> HashMap<u32, Row> {
    let mut m = HashMap::new();
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
        let stat = read(&format!("/proc/{pid}/stat"));
        let Some((head, rest)) = stat.rsplit_once(')') else { continue };
        let f: Vec<&str> = rest.split_whitespace().collect();
        let n = |i: usize| f.get(i).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
        m.insert(
            pid,
            Row {
                ppid: n(1) as u32,
                comm: head.split_once('(').map(|x| x.1.to_string()).unwrap_or_default(),
                ticks: n(11) + n(12),
                start: n(19),
                state: f.first().and_then(|s| s.chars().next()).unwrap_or('?'),
            },
        );
    }
    m
}

/// The phone's processes: its launchd_sim and everything below it (Linux pids)
pub(crate) fn phone_pids(inst: &Instance, procs: &HashMap<u32, Row>) -> Vec<u32> {
    let markers: Vec<String> = inst.dir_forms().iter().map(|d| format!("/Volumes/SystemRoot{d}/data/var/run/launchd_bootstrap.plist")).collect();
    let Some(l) = procs
        .iter()
        .find(|(p, r)| {
            r.comm == "launchd_sim" && {
                let c = read(&format!("/proc/{p}/cmdline"));
                markers.iter().any(|m| c.contains(m))
            }
        })
        .map(|(p, _)| *p)
    else {
        return vec![];
    };
    let mut kids: HashMap<u32, Vec<u32>> = HashMap::new();
    for (p, r) in procs {
        kids.entry(r.ppid).or_default().push(*p);
    }
    let (mut out, mut work) = (vec![], vec![l]);
    while let Some(p) = work.pop() {
        out.push(p);
        work.extend(kids.get(&p).into_iter().flatten().copied());
    }
    out
}

pub(crate) fn ns_pid(p: u32) -> u32 {
    crate::simctl::nspid(p).unwrap_or(p)
}

/// The Linux pids of an app's process(es) on the phone: its executable (or arm64host loading it) by path
fn app_pids(app: &Value, pids: &[u32]) -> Vec<u32> {
    let exe = app["CFBundleExecutable"].as_str().unwrap_or("");
    let path = linux_path(app["Path"].as_str().unwrap_or(""));
    if exe.is_empty() || path.is_empty() {
        return vec![];
    }
    let tail = format!("/{exe}");
    pids.iter()
        .copied()
        .filter(|p| {
            let cl = read(&format!("/proc/{p}/cmdline"));
            let mut a = cl.split('\0');
            let a0 = a.next().unwrap_or("");
            (a0.ends_with(&tail) && a0.contains(&path)) || (a0.ends_with("/arm64host") && a.next().is_some_and(|x| x.ends_with(&tail) && x.contains(&path)))
        })
        .collect()
}

const INFO_QUERY_TIMEOUT_MS: u64 = 1200;
const INFO_SIMAX_TIMEOUT_SECS: f64 = 0.9;

fn info_query() -> Value {
    // Keep simax's main-thread wait strictly below INFO_QUERY_TIMEOUT_MS so a hung main thread
    // returns {"error": "busy: ..."} instead of timing out the socket and being misclassified as "suspended".
    json!({"op": "info", "timeout": INFO_SIMAX_TIMEOUT_SECS})
}

fn classify_info_reply_with_suspended(
    reply: Result<Value>,
    pid: u32,
    host_state: Option<char>,
    sb_suspended: Option<&HashSet<u32>>,
) -> String {
    match reply {
        Ok(v) if v["error"].as_str().is_some_and(|e| e.starts_with("busy")) => "busy (main thread not answering)".into(),
        Ok(v) => match v["state"].as_str().unwrap_or("") {
            "active" => "foreground".into(),
            "inactive" => "foreground (inactive)".into(),
            "background" => "background".into(),
            s => s.to_string(),
        },
        // When simax's single-threaded listen_thread is already blocked in an in-flight snapshot
        // waiting on a hung main thread, info times out on the socket even though FrontBoard has NOT
        // suspended the app. Cross-check SpringBoard's FBProcessManager suspended set when available.
        Err(_) => {
            if matches!(host_state, Some('R' | 'S' | 'D'))
                && sb_suspended.is_some_and(|set| !set.contains(&pid))
            {
                "busy (main thread not answering)".into()
            } else {
                "suspended".into()
            }
        }
    }
}

fn springboard_suspended(inst: &Instance, eps: &[crate::ax::Endpoint]) -> Option<HashSet<u32>> {
    let sb = eps
        .iter()
        .find(|e| crate::ax::fg_bundle(&e.sock) == "com.apple.springboard")?;
    let sb_pid = crate::ax::pid_of_sock(&sb.sock);
    let reply = crate::ax::ask_pid(
        inst,
        sb_pid,
        &info_query(),
        Duration::from_millis(INFO_QUERY_TIMEOUT_MS),
    )
    .ok()?;
    let list = reply["suspended"].as_array()?;
    Some(
        list.iter()
            .filter_map(|v| v.as_u64())
            .map(|p| p as u32)
            .collect(),
    )
}

/// The app's state from its own simax reader (foreground / background), or what its process says (suspended / busy)
fn ui_state(inst: &Instance, pid: u32, host_pid: u32, procs: &HashMap<u32, Row>) -> String {
    let host_state = procs.get(&host_pid).map(|r| r.state);
    if matches!(host_state, Some('T' | 't')) {
        return "suspended".into();
    }
    let eps = crate::ax::endpoints(inst);
    let has_reader = eps.iter().any(|e| crate::ax::pid_of_sock(&e.sock) == pid);
    if !has_reader {
        return "running".into();
    }
    let reply = crate::ax::ask_pid(
        inst,
        pid,
        &info_query(),
        Duration::from_millis(INFO_QUERY_TIMEOUT_MS),
    );
    let sb_suspended = if reply.is_err() {
        springboard_suspended(inst, &eps)
    } else {
        None
    };
    classify_info_reply_with_suspended(reply, pid, host_state, sb_suspended.as_ref())
}

/// The state dir and Darling prefix this boot of the phone uses
fn dirs(inst: &Instance) -> (PathBuf, PathBuf) {
    match crate::instance::Monitor::default().poll(std::slice::from_ref(inst)).into_iter().next() {
        Some(s) => (s.state_dir, s.prefix),
        None => (inst.state_dir.clone(), inst.prefix.clone()),
    }
}

/// launchd's lines of the phone this boot, lossy text: launchd's own log in the prefix (complete), else the state dir's
/// copy (the boot tails it only for the boot's first SECS seconds: a launcher boot stops copying early, and exits
/// after that were missing)
pub(crate) fn launchd_log(inst: &Instance) -> String {
    let (state, prefix) = dirs(inst);
    let own = prefix.join(format!("private/var/tmp/com.apple.CoreSimulator.SimDevice.{}/launchd.log", inst.udid));
    let t = read(&own.to_string_lossy());
    if !t.is_empty() {
        return t;
    }
    read(&state.join("launchd.log").to_string_lossy())
}

/// The newest abort line in a file: simshim's records ("<time> abort_with_reason namespace 1 code 0x2a: ...") or the
/// translator's ("_abort_with_payload: namespace 6 code 0x4: Symbol not found: ... (lr 0x...)"). The translator's own
/// fatal message ("translator fatal: dynarmic assertion failed: ...") comes first: it is why that process died.
fn abort_line(text: &str) -> Option<String> {
    if let Some(l) = text.lines().filter_map(|l| l.split_once("translator fatal: ")).next_back() {
        return Some(format!("translator: {}", l.1.trim()));
    }
    let l = text.lines().rev().find(|l| (l.contains("abort_with_payload") || l.contains("abort_with_reason")) && l.contains("namespace"))?;
    let i = l.find("namespace")?;
    let mut r = l[i..].to_string();
    if let Some(j) = r.rfind(" (lr 0x") {
        r.truncate(j);
    }
    // namespace 6 is dyld's (OS_REASON_DYLD): its reason says what it could not do
    if r.starts_with("namespace 6 ") {
        r = format!("dyld: {}", r.split_once(": ").map(|x| x.1).unwrap_or(&r));
    }
    Some(r)
}

/// Why a process of `exe` aborted, newest first by file time: simshim's records in the device's log folder
/// (data/var/log/x86sim-exit/<exe>.<pid>.log) and the translator's process logs (<prefix>/private/var/tmp/x86sim-a64
/// and .prev, <exe>.<pid>.log: dyld's halts come before libsimshim is loaded). `pid`: only that process's; else the
/// newest within `max_age`.
pub fn abort_reason(inst: &Instance, exe: &str, pid: Option<u32>, max_age: Duration) -> Option<String> {
    if exe.is_empty() {
        return None;
    }
    let prefix = dirs(inst).1;
    let roots = [inst.dir.join("data/var/log/x86sim-exit"), prefix.join("private/var/tmp/x86sim-a64"), prefix.join("private/var/tmp/x86sim-a64.prev")];
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = vec![];
    for d in roots {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            let Some(rest) = n.strip_prefix(&format!("{exe}.")).and_then(|r| r.strip_suffix(".log")) else { continue };
            if pid.is_some_and(|p| rest != p.to_string()) || rest.parse::<u32>().is_err() {
                continue;
            }
            let Ok(t) = e.metadata().and_then(|m| m.modified()) else { continue };
            if pid.is_none() && t.elapsed().unwrap_or_default() > max_age {
                continue;
            }
            files.push((t, e.path()));
        }
    }
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    files.into_iter().find_map(|(_, p)| abort_line(&read(&p.to_string_lossy())))
}

/// The pid of launchd's line ("... [1853]) <Notice>: exited ...")
fn line_pid(l: &str) -> Option<u32> {
    let head = l.split(") <").next()?;
    let i = head.rfind(" [")?;
    head[i + 2..].trim_end_matches(']').parse().ok()
}

/// launchd's exit lines of an app's job (UIKitApplication:<bid>[...]), oldest first
fn exit_lines<'a>(log: &'a str, bundle: &str) -> impl DoubleEndedIterator<Item = &'a str> + 'a {
    let key = format!("UIKitApplication:{bundle}[");
    log.lines().filter(move |l| l.contains(&key) && (l.contains("exited due to") || l.contains("exited with")))
}

/// The last "exited due to ..." line of an app's job in launchd's log
pub fn last_exit_in(log: &str, bundle: &str) -> Option<Exit> {
    exit_lines(log, bundle).next_back().map(exit_of)
}

/// The last "exited due to ..." line in launchd's log matching both `bundle` and exact Darwin `pid`
/// (avoids picking up a stale exit from an earlier run or a pre-launch `terminate`, darwinkit#111).
pub fn last_exit_for_pid(log: &str, bundle: &str, pid: u32) -> Option<Exit> {
    exit_lines(log, bundle).rev().find(|l| line_pid(l) == Some(pid)).map(exit_of)
}

fn exit_of(l: &str) -> Exit {
    let when = l.split(" (").next().unwrap_or("").trim().to_string();
    let how = l.split_once("exited due to ").or_else(|| l.split_once("exited with ")).map(|(_, r)| r.split(", ran for").next().unwrap_or(r).trim().to_string()).unwrap_or_default();
    Exit { when, how, line: l.trim().to_string(), reason: None }
}

fn sample(procs: &HashMap<u32, Row>, pids: &[u32]) -> HashMap<u32, u64> {
    pids.iter().filter_map(|p| procs.get(p).map(|r| (*p, r.ticks))).collect()
}

/// The state of one app, or (bundle None) of every app running on the phone
pub fn app_state(inst: &Instance, bundle: Option<&str>) -> Result<Vec<AppState>> {
    let apps = installed_fast(inst, bundle)?;
    if let Some(b) = bundle.filter(|b| !apps.contains_key(*b)) {
        return Ok(vec![system_state(inst, b)]);
    }
    let log = launchd_log(inst);
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    let btime: f64 = read("/proc/stat").lines().find_map(|l| l.strip_prefix("btime ")).and_then(|v| v.trim().parse().ok()).unwrap_or(0.0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    let procs = scan();
    let pids = phone_pids(inst, &procs);
    let want: Vec<String> = match bundle {
        Some(b) => vec![b.to_string()],
        None => apps.keys().cloned().collect(),
    };
    let found: Vec<(String, Vec<u32>)> = want.iter().map(|b| (b.clone(), apps.get(b).map(|a| app_pids(a, &pids)).unwrap_or_default())).collect();
    // CPU over a short window
    let all: Vec<u32> = found.iter().flat_map(|f| f.1.iter().copied()).collect();
    let t0 = sample(&procs, &all);
    let procs2 = if all.is_empty() {
        procs
    } else {
        std::thread::sleep(Duration::from_millis(300));
        scan()
    };
    let t1 = sample(&procs2, &all);
    let mut out = vec![];
    for (b, hp) in found {
        let app = apps.get(&b);
        if bundle.is_none() && hp.is_empty() {
            continue;
        }
        let processes: Vec<Proc> = hp
            .iter()
            .filter(|p| procs2.contains_key(p))
            .map(|&p| {
                let pid = ns_pid(p);
                let start = procs2.get(&p).map(|r| r.start).unwrap_or(0) as f64 / hz + btime;
                let cpu = (t1.get(&p).copied().unwrap_or(0).saturating_sub(t0.get(&p).copied().unwrap_or(0))) as f64 / hz / 0.3 * 100.0;
                Proc {
                    pid,
                    host_pid: p,
                    state: ui_state(inst, pid, p, &procs2),
                    memory_mb: mb(status_kb(&read(&format!("/proc/{p}/status")), "VmRSS:")),
                    cpu_pct: cpu.round(),
                    uptime_ms: ((now - start).max(0.0) * 1000.0) as u64,
                }
            })
            .collect();
        out.push(AppState {
            name: app.and_then(|a| a["CFBundleDisplayName"].as_str().or(a["CFBundleName"].as_str())).map(String::from),
            installed: app.is_some(),
            running: !processes.is_empty(),
            processes,
            last_exit: last_exit_in(&log, &b).map(|mut e| {
                let exe = app.and_then(|a| a["CFBundleExecutable"].as_str()).unwrap_or("");
                e.reason = line_pid(&e.line).and_then(|p| abort_reason(inst, exe, Some(p), Duration::ZERO));
                e
            }),
            bundle_id: b,
            system: false,
        });
    }
    out.sort_by(|a, b| a.bundle_id.cmp(&b.bundle_id));
    Ok(out)
}

/// A bundle id that is no installed app: a process of the system whose launchd label (or app bundle id) it is,
/// case-insensitively (com.apple.springboard finds com.apple.SpringBoard), as procs lists them
fn system_state(inst: &Instance, b: &str) -> AppState {
    let ps: Vec<crate::procs::GuestProc> = crate::procs::list(inst, None, None)
        .unwrap_or_default()
        .into_iter()
        .filter(|p| p.label.as_deref().is_some_and(|l| l.eq_ignore_ascii_case(b)) || p.bundle_id.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(b)))
        .collect();
    AppState {
        bundle_id: b.to_string(),
        name: ps.first().map(|p| p.name.clone()),
        installed: false,
        running: !ps.is_empty(),
        system: !ps.is_empty(),
        processes: ps
            .iter()
            .map(|p| Proc {
                pid: p.pid,
                host_pid: p.host_pid,
                state: if p.state == "T" { "suspended".into() } else { "running".into() },
                memory_mb: p.rss_mb,
                cpu_pct: p.cpu_pct,
                uptime_ms: p.uptime_ms,
            })
            .collect(),
        last_exit: None,
    }
}

/// Is a process with this pid (inside the phone) alive on it
pub fn alive(inst: &Instance, pid: u32) -> bool {
    let procs = scan();
    phone_pids(inst, &procs).into_iter().any(|p| ns_pid(p) == pid && procs.get(&p).is_some_and(|r| r.state != 'Z' && r.state != 'X'))
}

/// Why a launch failed, from what launchd logged since (`n0` exit lines before it): "; exit(3) at ..."
fn why(inst: &Instance, bundle: &str, n0: usize) -> String {
    let exe = installed_fast(inst, Some(bundle)).ok().and_then(|a| a.get(bundle).and_then(|x| x["CFBundleExecutable"].as_str().map(String::from))).unwrap_or_default();
    // launchd writes the line a moment after the process ends
    for _ in 0..8 {
        let log = launchd_log(inst);
        let ex: Vec<&str> = exit_lines(&log, bundle).collect();
        if let Some(l) = ex.last().filter(|_| ex.len() > n0) {
            let e = exit_of(l);
            let reason = line_pid(&e.line).and_then(|p| abort_reason(inst, &exe, Some(p), Duration::ZERO));
            return format!(": {} at {}{}", e.how, e.when, reason.map(|r| format!("; reason: {r}")).unwrap_or_default());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    // no exit line (no process at all): an abort recorded in the last half minute
    abort_reason(inst, &exe, None, Duration::from_secs(30)).map(|r| format!("; reason: {r}")).unwrap_or_default()
}

/// How long a launched app must stay alive to count as started
pub const LAUNCH_WATCH: Duration = Duration::from_secs(3);

/// Launches an app (apps::launch_env, simctl launch) and checks it started: a pid came back and the process is still
/// alive after LAUNCH_WATCH. Else an error with launchd's exit line (exit code, signal). Answers the helper's line.
pub fn launch_checked(inst: &Instance, bundle: &str, args: &[String], env: &[(String, String)]) -> Result<String> {
    let n0 = exit_lines(&launchd_log(inst), bundle).count();
    let a = match crate::apps::launch_env(inst, bundle, args, env) {
        Ok(a) => a,
        Err(e) => bail!("{e:#}{}", why(inst, bundle, n0)),
    };
    let pid: i64 = a.rsplit(": ").next().and_then(|p| p.trim().parse().ok()).unwrap_or(-1);
    if pid <= 0 {
        bail!("launching {bundle}: no process started (pid {pid}){}", why(inst, bundle, n0));
    }
    let t0 = std::time::Instant::now();
    while t0.elapsed() < LAUNCH_WATCH {
        if !alive(inst, pid as u32) {
            let secs = t0.elapsed().as_secs_f64();
            bail!("{bundle} (pid {pid}) died within {secs:.1} s of its launch{}", why(inst, bundle, n0));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(a)
}

/// Kills an app's process(es) with SIGKILL, as a crash or the kernel would end them (`app_terminate signal=kill`):
/// its own processes only, found below the phone's launchd_sim by the app's executable path, signalled by pid. Waits
/// until they are gone (3 s). Answers the pids (inside the phone) it killed.
pub fn kill_app(inst: &Instance, bundle: &str) -> Result<Vec<u32>> {
    let apps = installed_fast(inst, Some(bundle))?;
    let app = apps.get(bundle).ok_or_else(|| anyhow::anyhow!("{bundle} is not installed on {}", inst.name))?;
    let procs = scan();
    let hp = app_pids(app, &phone_pids(inst, &procs));
    anyhow::ensure!(!hp.is_empty(), "{bundle} is not running");
    let pids: Vec<u32> = hp.iter().map(|p| ns_pid(*p)).collect();
    for p in &hp {
        unsafe {
            libc::kill(*p as i32, libc::SIGKILL);
        }
    }
    let t0 = std::time::Instant::now();
    while t0.elapsed() < Duration::from_secs(3) {
        let now = scan();
        if hp.iter().all(|p| now.get(p).is_none_or(|r| r.state == 'Z' || r.state == 'X')) {
            return Ok(pids);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("{bundle}: pid(s) {pids:?} still there 3 s after SIGKILL")
}

impl AppState {
    pub fn text(&self) -> String {
        let mut s = format!("{}{}: ", self.bundle_id, self.name.as_deref().map(|n| format!(" ({n})")).unwrap_or_default());
        if !self.system && !self.installed {
            s += "not installed, and no running process has that launchd label (sim_processes / x86sim ps lists every process)";
        } else if !self.system && !self.running {
            s += "installed, not running";
        } else {
            let what = if self.system { "system process" } else { "running" };
            s += &self.processes.iter().map(|p| format!("{what}, pid {} {}, {:.0} MB, {:.0}% CPU, up {} s", p.pid, p.state, p.memory_mb, p.cpu_pct, p.uptime_ms / 1000)).collect::<Vec<_>>().join("; ");
        }
        if let Some(e) = &self.last_exit {
            s += &format!("\n  last exit: {} at {}", e.how, e.when);
            if let Some(r) = &e.reason {
                s += &format!("\n  reason: {r}");
            }
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_lines() {
        let log = "2026-11-25 13:43:07.474116 (user/1000/UIKitApplication:com.x.a[2957][rb-legacy] [1853]) <Notice>: Successfully spawned a[1853]\n\
2026-11-25 13:43:15.140071 (user/1000/UIKitApplication:com.x.a[2957][rb-legacy] [1853]) <Notice>: exited due to SIGKILL, ran for 12276414149556ms\n\
2026-11-25 13:50:01.000001 (user/1000/UIKitApplication:com.x.a[2958][rb-legacy] [1900]) <Notice>: exited due to exit(3), ran for 5ms\n\
2026-11-25 13:51:01.000001 (user/1000/UIKitApplication:com.x.ab[2959][rb-legacy] [1901]) <Notice>: exited due to SIGABRT | sent by x86forms[1901], ran for 9ms\n";
        let e = last_exit_in(log, "com.x.a").unwrap();
        assert_eq!(e.how, "exit(3)");
        assert_eq!(e.when, "2026-11-25 13:50:01.000001");
        assert_eq!(last_exit_in(log, "com.x.ab").unwrap().how, "SIGABRT | sent by x86forms[1901]");
        assert!(last_exit_in(log, "com.x").is_none());
        assert_eq!(linux_path("/Volumes/SystemRoot/srv/x/a.app"), "/srv/x/a.app");
        assert_eq!(linux_path("/Applications/A.app"), "/Applications/A.app");
        assert_eq!(line_pid("2026-11-25 13:43:15.140071 (user/1000/UIKitApplication:com.x.a[2957][rb-legacy] [1853]) <Notice>: exited due to SIGKILL"), Some(1853));
        assert_eq!(
            abort_line("x\n[a64] _abort_with_payload: namespace 6 code 0x4: Symbol not found: _x86sim_no_such_symbol | Referenced from: /x (lr 0x1234)\n").as_deref(),
            Some("dyld: Symbol not found: _x86sim_no_such_symbol | Referenced from: /x")
        );
        assert_eq!(abort_line("2026-11-25T13:00:00Z abort_with_reason namespace 1 code 0x2a: test abort\n").as_deref(), Some("namespace 1 code 0x2a: test abort"));
        assert_eq!(
            abort_line("_abort_with_payload: namespace 6 code 0x4: x (lr 0x1)\ntranslator fatal: dynarmic assertion failed: !conf.shared_translations: dynarmic: shared code cache full (67108864 bytes)\nSIGABRT (code -6 pid 7) on tid 7\n").as_deref(),
            Some("translator: dynarmic assertion failed: !conf.shared_translations: dynarmic: shared code cache full (67108864 bytes)")
        );
    }

    #[test]
    fn info_query_distinguishes_busy_from_suspended() {
        let q = info_query();
        assert_eq!(q["op"].as_str(), Some("info"));
        let simax_timeout = q["timeout"].as_f64().expect("timeout must be present");
        assert!(
            simax_timeout > 0.05 && (simax_timeout * 1000.0) < INFO_QUERY_TIMEOUT_MS as f64,
            "simax timeout {simax_timeout}s must be strictly below socket timeout {INFO_QUERY_TIMEOUT_MS}ms"
        );
        assert_eq!(
            classify_info_reply_with_suspended(
                Ok(json!({"error": "busy: the main thread did not answer in time"})),
                100,
                Some('S'),
                None,
            ),
            "busy (main thread not answering)"
        );
        assert_eq!(classify_info_reply_with_suspended(Ok(json!({"state": "active"})), 100, Some('S'), None), "foreground");
        assert_eq!(classify_info_reply_with_suspended(Ok(json!({"state": "inactive"})), 100, Some('S'), None), "foreground (inactive)");
        assert_eq!(classify_info_reply_with_suspended(Ok(json!({"state": "background"})), 100, Some('S'), None), "background");
        assert_eq!(classify_info_reply_with_suspended(Err(anyhow::anyhow!("timeout")), 100, Some('S'), None), "suspended");
        let sb_with_pid: HashSet<u32> = [100].into_iter().collect();
        assert_eq!(
            classify_info_reply_with_suspended(Err(anyhow::anyhow!("timeout")), 100, Some('S'), Some(&sb_with_pid)),
            "suspended"
        );
        let sb_without_pid: HashSet<u32> = [200].into_iter().collect();
        assert_eq!(
            classify_info_reply_with_suspended(Err(anyhow::anyhow!("timeout")), 100, Some('S'), Some(&sb_without_pid)),
            "busy (main thread not answering)"
        );
        assert_eq!(
            classify_info_reply_with_suspended(Err(anyhow::anyhow!("timeout")), 100, Some('T'), Some(&sb_without_pid)),
            "suspended"
        );
    }

    #[test]
    fn installed_on_disk_resolves_user_and_system_bundles_without_openurl() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("x86sim-appstate-disk-{}-{nanos}", std::process::id()));
        let dev = root.join("dev");
        let rr = root.join("rr");
        let user_app = dev.join("data/Containers/Bundle/Application/UUID-1/Demo.app");
        let sys_app = rr.join("Applications/SysApp.app");
        std::fs::create_dir_all(&user_app).unwrap();
        std::fs::create_dir_all(&sys_app).unwrap();
        std::fs::write(
            user_app.join("Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>dev.demo.app</string>
<key>CFBundleExecutable</key><string>DemoBin</string>
<key>CFBundleDisplayName</key><string>Demo App</string>
</dict></plist>"#,
        )
        .unwrap();
        std::fs::write(
            sys_app.join("Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>com.apple.SysApp</string>
<key>CFBundleExecutable</key><string>SysApp</string>
<key>CFBundleName</key><string>SysApp</string>
</dict></plist>"#,
        )
        .unwrap();

        let one = installed_on_disk_in(&dev, &rr, Some("dev.demo.app"));
        assert_eq!(one.len(), 1);
        let entry = &one["dev.demo.app"];
        assert_eq!(entry["Path"].as_str(), Some(user_app.to_string_lossy().as_ref()));
        assert_eq!(entry["CFBundleExecutable"].as_str(), Some("DemoBin"));
        assert_eq!(entry["CFBundleDisplayName"].as_str(), Some("Demo App"));

        let all = installed_on_disk_in(&dev, &rr, None);
        assert_eq!(all.len(), 2);
        assert_eq!(all["com.apple.SysApp"]["Path"].as_str(), Some("/Applications/SysApp.app"));
        assert_eq!(all["com.apple.SysApp"]["CFBundleExecutable"].as_str(), Some("SysApp"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn last_exit_for_pid_matches_exact_pid_and_ignores_stale_exits() {
        let log = "\
2026-12-26 11:30:00 (user/0/UIKitApplication:me.parlor.ios.uitests.xctrunner[abc] [1200]) <Notice>: exited due to exit(3), ran for 120ms\n\
2026-12-26 11:37:20 (user/0/UIKitApplication:me.parlor.ios.uitests.xctrunner[def] [2398]) <Notice>: exited due to SIGKILL | sent by runningboardd[42], ran for 64000ms\n";
        let e2398 = last_exit_for_pid(log, "me.parlor.ios.uitests.xctrunner", 2398).unwrap();
        assert_eq!(e2398.how, "SIGKILL | sent by runningboardd[42]");
        let e1200 = last_exit_for_pid(log, "me.parlor.ios.uitests.xctrunner", 1200).unwrap();
        assert_eq!(e1200.how, "exit(3)");
        assert!(last_exit_for_pid(log, "me.parlor.ios.uitests.xctrunner", 9999).is_none());
    }
}
