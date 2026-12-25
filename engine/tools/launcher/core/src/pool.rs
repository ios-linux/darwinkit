//! Phone pool: phones kept booted at their home screen for agents and CI to take and give back
//! (`x86sim pool up|take|release|renew|status|down|ksm`, MCP pool_status / phone_take / phone_release, the hub's
//! Pool section).
//!
//! - Members of pool P are the phones "<P>-1", "<P>-2", ... (var/device-a64-<P>-<n>), cloned from "<P>-template", a
//!   phone of the pool's model booted once to its home screen and stopped (so a clone never pays the first boot's
//!   LaunchServices / data migration work). A clone is `cp -a --reflink=auto` of the template (on btrfs / XFS a
//!   reflink: a 3.6 GB phone in well under a second and no extra disk until it diverges), then crate::repath (the
//!   data's absolute paths) and crate::mksimdevice (its own UDID, jobs and sim.env), as device create does.
//! - State: var/pool/<P>.json, read and written under flock(var/pool/<P>.lock): a take is atomic across processes
//!   (two agents never get one phone), and the lock is held only for the read-modify-write, never across a boot.
//! - Leases: holder (text), holder pid + its start time (a reused pid is not the holder), expiry. Any pool command
//!   first reaps leases whose holder process is gone or whose time is up: the phone is reset with the lease's mode and
//!   then free again. The MCP server takes with its own pid: an agent session that ends frees its phones.
//! - Holders and the queue (crate::queue, docs/LIMITS.md): a lease is a hold of the device, renewed by its holder's
//!   use; a member its holder parked, or whose MCP lease ran out, stays as it is until a take waits: then it is reset
//!   and handed over. A free member is the pool's own hold, parked: a boot that waits for a device slot may have its
//!   room (it is stopped, and booted again by the next take that waits). Takes that wait get free members in the
//!   queue's order; the first in line with none free gets a parked one, or has a member that is off booted for it.
//! - Reset on release (in a background worker, `x86sim pool _reset`, so release returns at once; the phone is
//!   "resetting" until the worker is done, and a take never gets it before): none | apps (uninstall the apps installed
//!   during the lease: their data goes with them; then Home) | restart (a fresh boot) | erase (stop, re-clone from the
//!   template, boot).
//! - Memory: `up N` boots phones one at a time and each only while MemAvailable stays above a reserve after the
//!   measured cost of one phone (its processes' PSS plus its share of the GPU helper, re-measured from the pool's
//!   running phones; 1500 MB until measured). systemd-oomd ends the whole user session when memory runs out, so a
//!   larger N is cut down rather than risked (--force overrides).
//! - KSM: pool phones are started from a process with PR_SET_MEMORY_MERGE (Linux 6.4+, no root), inherited by the
//!   whole phone (Darling, launchd_sim, every app): when /sys/kernel/mm/ksm/run is 1 their identical pages (the same
//!   runtime, the same translated code) are merged. Turning KSM on needs root: `x86sim pool ksm on` runs the two sudo
//!   commands in the open (on a terminal only); nothing is ever run with sudo behind the user's back.
//! - Paired watches (`up N --watch [MODEL]`, a take with `paired_watch`): member "<P>-<n>" gets the watch
//!   "<P>-<n>-watch", cloned from "<P>-watch-template" (the iPhone's watchOS version, the newest model unless one is
//!   given) and paired with it (crate::pairs, set to start and stop together). A paired take is a member whose phone and
//!   watch are both at their home screen; a pool without watches gets one for the member taken (it is leased while its
//!   watch is made and booted). A reset acts on both: apps uninstalls those installed on either during the lease,
//!   restart boots both again, erase re-clones both (same folders, same UDIDs: the pair stays).
use crate::aot::repo_root;
use crate::instance::{self, Instance};
use crate::queue::{self, Hold, Who};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const RESETS: [&str; 4] = ["none", "apps", "restart", "erase"];
pub const DEFAULT_TTL_S: u64 = queue::DEFAULT_TTL_S;
const DEFAULT_COST_MB: f64 = 1500.0;
/// a paired watch's share, until measured
const DEFAULT_WATCH_MB: f64 = 900.0;
pub const DEFAULT_RESERVE_MB: f64 = 3072.0;

/// what stays free after one more phone: DEFAULT_RESERVE_MB, or the host's X86SIM_MIN_FREE_MEM when larger
pub fn default_reserve_mb() -> f64 {
    crate::limits::status().map(|s| crate::limits::headroom(&s).0).unwrap_or(0.0).max(DEFAULT_RESERVE_MB)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Lease {
    pub holder: String,
    pub holder_pid: Option<u32>,
    /// the holder's start time (/proc/<pid>/stat field 22): a pid reused by another process is not the holder
    pub holder_start: Option<u64>,
    pub taken: u64,
    pub expires: u64,
    /// reset mode when it is released (or reaped)
    pub reset: String,
    /// bundle ids installed when it was taken (reset "apps" removes the others)
    pub apps_at_take: Vec<String>,
    /// the same for its paired watch
    #[serde(default)]
    pub watch_apps_at_take: Vec<String>,
    /// it has a hold in the queue (crate::queue), which has its expiry and says whether it is parked
    #[serde(default)]
    pub held: bool,
    /// when its time is up it is parked, not reset (a holder whose use renews it: an MCP session)
    #[serde(default)]
    pub parks: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Member {
    /// device folder (device-a64-pool-1)
    pub id: String,
    /// "free" | "leased" | "resetting"
    pub state: String,
    pub lease: Option<Lease>,
    /// the reset worker's pid while resetting
    pub worker: Option<u32>,
    /// its start time (proc_start): a pid reused by another process (another pool worker even) is not our worker
    #[serde(default)]
    pub worker_start: Option<u64>,
    /// last event (reaped: holder gone, reset failed: ...)
    pub note: String,
    /// its paired watch's folder (device-a64-pool-1-watch)
    #[serde(default)]
    pub watch: Option<String>,
}

impl Member {
    /// Free again, with no lease
    fn free(&mut self, note: String) {
        self.state = "free".into();
        self.lease = None;
        self.note = note;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct State {
    pub pool: String,
    pub model: String,
    /// measured memory of one booted phone (MB), 0 = not yet (a member with a watch: both)
    pub cost_mb: f64,
    /// the model of the members' paired watches ("" = members have none)
    #[serde(default)]
    pub watch_model: String,
    /// the saved state (x86sim saved) the template was made from ("" = a new device of the model)
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub from: String,
    pub members: BTreeMap<String, Member>,
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn dir() -> PathBuf {
    repo_root().join("var/pool")
}

fn check_name(pool: &str) -> Result<()> {
    anyhow::ensure!(!pool.is_empty() && pool.len() <= 16 && pool.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'), "pool name: 1-16 of a-z 0-9 -");
    Ok(())
}

/// How many pool devices the process `pid` holds now (every pool; an MCP session's process: share/mcphttp)
pub fn leases_held_by(pid: u32) -> usize {
    let start = proc_start(pid);
    std::fs::read_dir(dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| std::fs::read(e.path()).ok().and_then(|b| serde_json::from_slice::<State>(&b).ok()))
        .map(|st| st.members.values().filter_map(|m| m.lease.as_ref()).filter(|l| l.holder_pid == Some(pid) && (l.holder_start.is_none() || l.holder_start == start)).count())
        .sum()
}

/// Start time of a process (clock ticks since boot), None if it is gone
pub fn proc_start(pid: u32) -> Option<u64> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let f: Vec<&str> = s.rsplit(')').next()?.split_whitespace().collect();
    // a zombie (exited, not yet waited for) is gone
    if f.first() == Some(&"Z") || f.first() == Some(&"X") {
        return None;
    }
    f.get(19)?.parse().ok()
}

/// The member's reset worker still runs (its pid, with the start time recorded)
fn worker_running(m: &Member) -> bool {
    m.worker.and_then(proc_start).is_some_and(|s| m.worker_start == Some(s))
}

fn holder_alive(l: &Lease) -> bool {
    match l.holder_pid {
        None => true,
        Some(p) => proc_start(p).is_some_and(|s| l.holder_start.is_none_or(|h| h == s)),
    }
}

/// The pool's state under its lock: `f` reads and changes it; it is saved when `f` returns Ok.
pub fn with_state<T>(pool: &str, f: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
    let lock = lock_pool(pool)?;
    let path = dir().join(format!("{pool}.json"));
    let mut st: State = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_else(|| State { pool: pool.into(), ..Default::default() });
    let r = f(&mut st)?;
    crate::aot::write_json(&path, &st)?;
    // a free member is the pool's own in the queue, parked: a boot that waits may have its room
    let free: Vec<String> = st.members.values().filter(|m| m.state == "free").map(|m| hold_key(&m.id)).collect();
    let _ = queue::with(|q| {
        for k in free {
            if !q.holds.get(&k).is_some_and(|h| h.who.pid.is_none() && h.pool == st.pool && h.parked.is_some()) {
                q.holds.insert(k, Hold::free_member(&st.pool));
            }
        }
    });
    drop(lock);
    Ok(r)
}

/// A member's key in the queue: its folder's real path
fn hold_key(id: &str) -> String {
    crate::devlife::realpath(&var_dir(id)).display().to_string()
}

/// The pool's lock, held (exclusive) until the file is dropped. The lock file can be removed (down --delete, holding
/// it): a waiter that then gets the lock on the removed file sees it is no longer the one at the path and opens again,
/// so two processes never both "hold" it.
fn lock_pool(pool: &str) -> Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    check_name(pool)?;
    std::fs::create_dir_all(dir())?;
    let path = dir().join(format!("{pool}.lock"));
    for _ in 0..100 {
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path)?;
        // SAFETY: flock on an fd we own; released when `lock` is dropped
        anyhow::ensure!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } == 0, "locking the pool");
        let (held, now) = (lock.metadata()?, std::fs::metadata(&path));
        if now.is_ok_and(|n| n.ino() == held.ino() && n.dev() == held.dev()) {
            return Ok(lock);
        }
    }
    anyhow::bail!("locking the pool: its lock file keeps changing")
}

pub fn template_name(pool: &str) -> String {
    format!("{pool}-template")
}

/// A device's folder (var/<id>)
fn var_dir(id: &str) -> PathBuf {
    repo_root().join("var").join(id)
}

fn member_dir(name: &str) -> PathBuf {
    var_dir(&format!("device-a64-{name}"))
}

/// A pool's template (phone or watch): kept for cloning, never offered for pairing
pub fn is_template(id: &str) -> bool {
    pools().iter().any(|p| id == format!("device-a64-{}", template_name(p)) || id == format!("device-a64-{}", watch_template_name(p)))
}

pub fn watch_template_name(pool: &str) -> String {
    format!("{pool}-watch-template")
}

/// The paired watch's name for member folder device-a64-<P>-<n>: <P>-<n>-watch
fn watch_name_of(member_id: &str) -> String {
    format!("{}-watch", member_id.strip_prefix("device-a64-").unwrap_or(member_id))
}

/// Gives member `id` (a phone, off or running) its paired watch: the pool's watch template (made and booted once if
/// needed: the phone's watchOS version, the pool's watch model), a clone of it, and a pair set to go together. Does not
/// boot it. Returns the watch's folder.
pub fn ensure_watch(pool: &str, id: &str, log: &mut dyn FnMut(&str)) -> Result<String> {
    let phone = instance::find(id).with_context(|| format!("{id} vanished"))?;
    let want = with_state(pool, |st| Ok(st.watch_model.clone()))?;
    let tname = watch_template_name(pool);
    let tpl = match instance::find(&format!("device-a64-{tname}")) {
        Some(t) => t,
        None => {
            let rt = crate::pairs::watch_runtime_for(&phone)?;
            let model = if want.is_empty() || want == "auto" { crate::pairs::watch_model_for(&rt)? } else { want.clone() };
            log(&format!("creating {tname} ({model})"));
            let d = crate::sim::create_device(&model, &tname, &rt)?;
            anyhow::ensure!(d == member_dir(&tname), "device create made {} (expected {})", d.display(), member_dir(&tname).display());
            instance::load(&d)
        }
    };
    with_state(pool, |st| {
        if st.watch_model.is_empty() || st.watch_model == "auto" {
            st.watch_model = tpl.model.clone();
        }
        Ok(())
    })?;
    anyhow::ensure!(!running(&tpl.id), "{} is running: stop it first (watches are copied from it)", tpl.name);
    prepare_template(&tpl, log)?;
    wait_gone(&tpl.dir, 30)?;
    let wname = watch_name_of(id);
    if !member_dir(&wname).exists() {
        let t0 = Instant::now();
        clone_phone(&tpl, &wname)?;
        log(&format!("{wname}: cloned from {} in {:.1} s", tpl.name, t0.elapsed().as_secs_f64()));
    }
    let w = instance::find(&format!("device-a64-{wname}")).context("the new watch vanished")?;
    let pairs = crate::pairs::list();
    match pairs.iter().find(|p| p.watch == w.udid) {
        Some(p) if p.phone == phone.udid => {
            if !p.active {
                crate::pairs::activate(&p.id)?;
            }
            if !p.together {
                crate::pairs::set_together(&p.id, true)?;
            }
        }
        other => {
            if let Some(p) = other {
                crate::pairs::unpair(&p.id)?;
            }
            let pid = crate::pairs::pair(&w, &phone)?;
            log(&format!("{wname} paired with {} (pair {pid})", phone.name));
        }
    }
    with_state(pool, |st| {
        if let Some(m) = st.members.get_mut(id) {
            m.watch = Some(w.id.clone());
        }
        Ok(())
    })?;
    Ok(w.id)
}

/// Boots member `id` and its watch (if any) and waits for both home screens. A running phone whose pairing changed
/// since its boot is restarted for it (crate::pairs::apply).
fn bring_up_as(id: &str, watch: Option<&str>, who: &Who, wait_s: u64) -> Result<()> {
    let dev = var_dir(id);
    if !running(id) {
        crate::sim::start_as(&dev, wait_s, who)?;
    } else {
        let udids: Vec<String> = std::iter::once(id).chain(watch).filter_map(instance::find).map(|i| i.udid).collect();
        let u: Vec<&str> = udids.iter().map(String::as_str).collect();
        if !crate::pairs::apply(&u)?.is_empty() {
            std::thread::sleep(Duration::from_secs(5));
        }
    }
    wait_home(id, 900)?;
    if let Some(w) = watch {
        // the phone's start started it (pairs: together); one that is still off is started here
        if !running(w) {
            crate::sim::start_as(&var_dir(w), wait_s, who)?;
        }
        wait_home(w, 900)?;
    }
    Ok(())
}

fn bring_up(id: &str, watch: Option<&str>) -> Result<()> {
    bring_up_as(id, watch, &Who::me("pool"), 0)
}

/// Live state of the pool's phones (state, home) by folder
fn live() -> BTreeMap<String, instance::Summary> {
    instance::summaries(0).into_iter().map(|s| (s.id.clone(), s)).collect()
}

/// booted, at its home screen, and its SpringBoard answers (a hung phone is no use to a taker)
fn ready(s: Option<&instance::Summary>) -> bool {
    // and its input answers (health.rs; a phone without input by design counts): a cold start could reach home with
    // a dead input socket, and every touch of its taker failed
    s.is_some_and(|s| s.state == "running" && s.home && !s.hung && s.input.as_deref().is_none_or(|i| i == "ready" || i.starts_with("none:")))
}

/// Free members whose SpringBoard stopped answering (instance::Summary::hung) are restarted. Under the lock.
fn recycle_hung(st: &mut State, lv: &BTreeMap<String, instance::Summary>) {
    let hung: Vec<String> = st.members.values().filter(|m| m.state == "free" && lv.get(&m.id).is_some_and(|s| s.hung)).map(|m| m.id.clone()).collect();
    for id in hung {
        let why = format!("SpringBoard does not answer ({})", lv[&id].hung_reason);
        if let Err(e) = spawn_reset(st, &id, "restart", &why) {
            st.members.get_mut(&id).unwrap().note = format!("{why}; restart failed to start: {e:#}");
        }
    }
}

/// Bundle ids of the apps installed on a phone (its Containers/Bundle/Application/*/*.app), read from the files
pub fn installed_apps(dev: &Path) -> Vec<String> {
    let root = dev.join("data/Containers/Bundle/Application");
    let mut plists = vec![];
    for c in std::fs::read_dir(&root).into_iter().flatten().flatten() {
        for a in std::fs::read_dir(c.path()).into_iter().flatten().flatten() {
            if a.path().extension().is_some_and(|e| e == "app") {
                plists.push(a.path().join("Info.plist"));
            }
        }
    }
    let mut v: Vec<String> = plists.iter().filter_map(|p| plist::Value::from_file(p).ok()?.into_dictionary()?.get("CFBundleIdentifier")?.as_string().map(String::from)).collect();
    v.sort();
    v.dedup();
    v
}

/// Starts the background reset of a member (marks it resetting). Called under the lock.
fn spawn_reset(st: &mut State, id: &str, mode: &str, why: &str) -> Result<()> {
    let m = st.members.get_mut(id).context("not a member")?;
    let apps = m.lease.as_ref().map(|l| l.apps_at_take.join(",")).unwrap_or_default();
    let watch_apps = m.lease.as_ref().map(|l| l.watch_apps_at_take.join(",")).unwrap_or_default();
    let log = std::fs::File::create(dir().join(format!("{}.{id}.reset.log", st.pool)))?;
    let mut cmd = Command::new(crate::aot::bin());
    cmd.args(["pool", "_reset", &st.pool, id, mode, &apps, &watch_apps]).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    use std::os::unix::process::CommandExt;
    // SAFETY: setsid in the child before exec: the worker outlives the caller (an MCP server, a CLI)
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn().context("starting the reset worker")?;
    m.state = "resetting".into();
    m.worker = Some(child.id());
    m.worker_start = proc_start(child.id());
    // a long-lived caller (the MCP server, the hub) waits for it, so it leaves no zombie
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    m.note = format!("{why}; reset {mode}");
    m.lease = None;
    // (the worker holds it from here on, while it runs: reset_worker)
    let _ = queue::release(&var_dir(id), None);
    Ok(())
}

/// A lease ends: the member is reset as the lease said (none: free at once). Under the lock.
fn end_lease(st: &mut State, id: &str, why: &str, mode: Option<&str>) {
    let lease_mode = st.members[id].lease.as_ref().map(|l| l.reset.clone()).filter(|m| !m.is_empty()).unwrap_or_else(|| "apps".into());
    let mode = mode.unwrap_or(&lease_mode);
    if mode == "none" {
        st.members.get_mut(id).unwrap().free(format!("{why}; no reset"));
    } else if let Err(e) = spawn_reset(st, id, mode, why) {
        st.members.get_mut(id).unwrap().note = format!("{why}; reset failed to start: {e:#}");
    }
}

/// Frees leases whose holder is gone or whose time is up, and settles members whose reset worker ended. Under the lock.
fn reap(st: &mut State) {
    let t = now();
    let holds = queue::with(|q| q.holds.clone()).unwrap_or_default();
    let ids: Vec<String> = st.members.keys().cloned().collect();
    for id in ids {
        let m = st.members[&id].clone();
        match m.state.as_str() {
            "leased" => {
                let Some(l) = &m.lease else {
                    st.members.get_mut(&id).unwrap().state = "free".into();
                    continue;
                };
                let hold = holds.get(&hold_key(&id)).filter(|h| h.who.holder == l.holder);
                let expires = hold.map_or(l.expires as f64, |h| h.expires);
                if !holder_alive(l) {
                    end_lease(st, &id, &format!("holder {} (pid {}) is gone", l.holder, l.holder_pid.unwrap_or(0)), None);
                } else if l.held && hold.is_none() {
                    // its room went to a boot that waited (crate::limits), which stops it: cleaned while it is off
                    end_lease(st, &id, &format!("parked by {}: its room went to a waiter", l.holder), Some(if l.reset == "none" { "none" } else { "clean" }));
                } else if !l.parks && t as f64 >= expires {
                    end_lease(st, &id, &format!("lease of {} expired", l.holder), None);
                }
            }
            "resetting" if !worker_running(&m) => {
                let mm = st.members.get_mut(&id).unwrap();
                mm.state = "free".into();
                mm.worker = None;
                mm.worker_start = None;
            }
            _ => {}
        }
    }
}

/// Keeps the measured cost when there is one now
fn remeasure(st: &mut State, lv: &BTreeMap<String, instance::Summary>) {
    let m = measure(st, lv);
    if m > 0.0 {
        st.cost_mb = m;
    }
}

/// Measured memory of one booted pool phone: its PSS plus its share of the GPU helper (0 if none is up)
fn measure(st: &State, lv: &BTreeMap<String, instance::Summary>) -> f64 {
    let v: Vec<f64> = st
        .members
        .keys()
        .filter_map(|id| lv.get(id))
        .filter(|s| s.state == "running" && s.home)
        .map(|s| {
            let one = |s: &instance::Summary| s.memory_mb + s.gpu_memory_mb.unwrap_or(0.0) / s.gpu_shared_by.unwrap_or(1).max(1) as f64;
            let w = st.members.get(&s.id).and_then(|m| m.watch.as_ref()).and_then(|w| lv.get(w)).filter(|w| w.state == "running").map(one).unwrap_or(0.0);
            one(s) + w
        })
        .collect();
    if v.is_empty() {
        0.0
    } else {
        v.iter().sum::<f64>() / v.len() as f64
    }
}

pub fn mem_available_mb() -> f64 {
    std::fs::read_to_string("/proc/meminfo")
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix("MemAvailable:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<f64>().ok())
        .map(|k| k / 1024.0)
        .unwrap_or(0.0)
}

// ---- KSM ----

/// `x86sim pool ksm --json`: the kernel's same-page merging, which pool devices opt in to
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct Ksm {
    pub schema: crate::json::Schema<1>,
    /// /sys/kernel/mm/ksm exists
    pub available: bool,
    /// /sys/kernel/mm/ksm/run == 1
    pub running: bool,
    pub pages_to_scan: u64,
    pub sleep_millisecs: u64,
    /// MB saved now (pages_sharing * page size)
    pub saved_mb: f64,
    /// the commands that turn it on (root), scanning at the boot rate
    pub enable: Vec<String>,
    /// the pages a scan once the pool's devices are up (X86SIM_KSM_IDLE_SCAN, default 100)
    pub idle_pages: u64,
    /// the commands that slow it to idle_pages (root)
    pub idle: Vec<String>,
}

/// ksmd's pages a scan while devices boot (every new device's memory is new to it)
pub const KSM_BOOT_PAGES: u64 = 1000;

/// ksmd's pages a scan once a pool is up: 1000 pages / 20 ms kept 0.15-0.3 of a core busy with eight devices,
/// 100 pages 0.02-0.05, and their memory still merged (the devices change little of it once booted)
pub fn ksm_idle_pages() -> u64 {
    std::env::var("X86SIM_KSM_IDLE_SCAN").ok().and_then(|v| v.trim().parse().ok()).filter(|&n| n > 0).unwrap_or(100)
}

/// Sets ksmd's pages a scan without sudo when this user may (a udev rule or tmpfiles.d entry that opened it up);
/// false when it needs root
pub fn ksm_set_pages(n: u64) -> bool {
    std::fs::write("/sys/kernel/mm/ksm/pages_to_scan", n.to_string()).is_ok()
}

pub fn ksm() -> Ksm {
    let r = |f: &str| std::fs::read_to_string(format!("/sys/kernel/mm/ksm/{f}")).ok().and_then(|s| s.trim().parse::<u64>().ok());
    // SAFETY: plain libc call
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as f64;
    Ksm {
        schema: Default::default(),
        available: Path::new("/sys/kernel/mm/ksm/run").exists(),
        running: r("run") == Some(1),
        pages_to_scan: r("pages_to_scan").unwrap_or(0),
        sleep_millisecs: r("sleep_millisecs").unwrap_or(0),
        saved_mb: r("pages_sharing").unwrap_or(0) as f64 * page / 1048576.0,
        enable: vec![format!("echo {KSM_BOOT_PAGES} | sudo tee /sys/kernel/mm/ksm/pages_to_scan"), "echo 1 | sudo tee /sys/kernel/mm/ksm/run".into()],
        idle_pages: ksm_idle_pages(),
        idle: vec![format!("echo {} | sudo tee /sys/kernel/mm/ksm/pages_to_scan", ksm_idle_pages())],
    }
}

/// Marks this process (and so every phone it starts: the flag is inherited across fork and exec) for KSM merging.
/// Unprivileged; does nothing until KSM runs.
pub fn opt_in_ksm() -> bool {
    // SAFETY: prctl(PR_SET_MEMORY_MERGE = 67, 1); fails harmlessly on kernels before 6.4
    unsafe { libc::prctl(67, 1, 0, 0, 0) == 0 }
}

// ---- clone ----

/// Whether `cp --reflink` really reflinks where phones live (btrfs, XFS): tried on a small file in var/pool
pub fn reflink_supported() -> bool {
    let d = dir();
    let _ = std::fs::create_dir_all(&d);
    let (a, b) = (d.join(".reflink-probe"), d.join(".reflink-probe2"));
    let _ = std::fs::write(&a, b"x");
    let ok = Command::new("cp").args(["--reflink=always"]).arg(&a).arg(&b).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    let _ = std::fs::remove_file(&a);
    let _ = std::fs::remove_file(&b);
    ok
}

/// Makes phone `name` (var/device-a64-<name>) as a copy of the template `tpl` (off): reflink copy, then its own paths
/// (crate::repath) and identity (crate::mksimdevice: UDID, jobs, sim.env), as device create does for its base.
pub fn clone_phone(tpl: &Instance, name: &str) -> Result<PathBuf> {
    let dst = member_dir(name);
    anyhow::ensure!(!name.is_empty() && !name.contains('/') && !name.contains(".."), "bad device name {name:?}");
    anyhow::ensure!(!dst.exists(), "{} exists", dst.display());
    let out = Command::new("cp").args(["-a", "--reflink=auto"]).arg(&tpl.dir).arg(&dst).output()?;
    if !out.status.success() {
        let _ = std::fs::remove_dir_all(&dst);
        bail!("copying {}: {}", tpl.dir.display(), String::from_utf8_lossy(&out.stderr).trim());
    }
    if let Err((d, e)) = crate::devlife::clean_copy(&dst) {
        let _ = std::fs::remove_dir_all(&dst);
        bail!("cleaning {}: {e}", d.display());
    }
    std::fs::write(dst.join("name"), format!("{name}\n"))?;
    let root = repo_root();
    // without it the clone's apps would run in the template's containers: a failure is fatal
    // --force: the copy has never booted (a fresh dir, or the erased phone after wait_gone), and the script's own
    // "booted" check also matches any shell whose command line mentions the dir
    let still = crate::repath::repath(&dst, &tpl.dir, true, &mut std::io::sink());
    if let Err(e) = still.as_ref().map_err(|e| format!("{e:#}")).and_then(|b| if b.is_empty() { Ok(()) } else { Err(format!("{} file(s) still have the template's paths: {}", b.len(), b.join(", "))) })
    {
        let _ = std::fs::remove_dir_all(&dst);
        bail!("repath {name}: {e}");
    }
    let env = crate::mksimdevice::Env::process()
        .set("X86SIM_ARCH", "arm64")
        .set("X86SIM_DEVICE", &dst)
        .set("X86SIM_RUNTIME", &tpl.runtime_root)
        .set("X86SIM_STATE", root.join("var/run-a64"))
        .set("X86SIM_JOBLOG", "1");
    crate::mksimdevice::make(&dst, &[], &env)?;
    Ok(dst)
}

// ---- boot helpers ----

/// Waits until the phone is running and at its home screen (restarting a stalled first boot once)
pub fn wait_home(id: &str, secs: u64) -> Result<()> {
    let t0 = Instant::now();
    let mut restarted = false;
    let mut mon = instance::Monitor::default();
    loop {
        let insts: Vec<Instance> = instance::list().into_iter().filter(|i| i.id == id).collect();
        let inst = insts.first().context("device vanished")?.clone();
        let sts = mon.poll(&insts);
        if let Some(s) = sts.first() {
            if s.phase == instance::Phase::Running && s.home {
                let left = Duration::from_secs(secs.saturating_sub(t0.elapsed().as_secs())).min(Duration::from_secs(60));
                let inp = crate::health::wait_input(&inst, left);
                if inp.ready() || matches!(inp, crate::health::InputState::None(_)) {
                    let fixed = crate::devctl::reconcile_preboot_ax(&inst.dir);
                    if !fixed.is_empty() {
                        tracing::info!(component = "pool", device = %inst.id, "reconciled pre-boot accessibility settings after first-boot migration: {}", fixed.join(", "));
                    }
                    return Ok(());
                }
                if crate::devlife::launchd_pid(&inst.dir) != s.launchd_pid {
                    // bootwatch restarted this device while we waited for input; keep waiting for the new boot.
                    continue;
                }
                if !restarted && !crate::bootwatch::restarted_recently(&inst.dir) {
                    restarted = true;
                    let why = format!("home screen up, input never came up ({}) (pool)", inp.describe());
                    crate::bootwatch::note_restart(&inst.dir, &why);
                    crate::sim::restart(&inst.dir)?;
                } else {
                    bail!("{id}: home screen up, input never came up ({})", inp.describe());
                }
            }
            // once, and not when the boot watchdog (bootwatch.rs) just did
            if !restarted && instance::first_boot_stalled(s) && !crate::bootwatch::restarted_recently(&inst.dir) {
                restarted = true;
                crate::bootwatch::note_restart(&inst.dir, "first boot idle before its home screen (pool)");
                crate::sim::restart(&inst.dir)?;
            }
            // off for a moment while the watchdog restarts it: still booting
            if s.phase == instance::Phase::Off && t0.elapsed().as_secs() > 60 && !crate::bootwatch::restarted_recently(&inst.dir) {
                bail!("{id} stopped while booting (see {})", instance::boot_log(&inst).display());
            }
        }
        anyhow::ensure!(t0.elapsed().as_secs() < secs, "{id}: no home screen after {secs} s");
        std::thread::sleep(Duration::from_secs(3));
    }
}

fn running(id: &str) -> bool {
    live().get(id).is_some_and(|s| s.state != "off")
}

/// Waits up to `secs` for a device to be off; whether it is
fn wait_stopped(id: &str, secs: u64) -> bool {
    for _ in 0..secs {
        if !running(id) {
            return true;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    !running(id)
}

/// Waits until a stopped phone has no process left (up to `secs`)
fn wait_gone(dev: &Path, secs: u64) -> Result<()> {
    for _ in 0..secs {
        if crate::devlife::data_procs(dev) == 0 {
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    bail!("{}: {} process(es) still run after its stop", dev.display(), crate::devlife::data_procs(dev))
}

/// Boots the pool's template once to its home screen and stops it: clones start from a phone that booted
pub fn prepare_template(tpl: &Instance, log: &mut dyn FnMut(&str)) -> Result<()> {
    if instance::home_marker(&tpl.dir).exists() {
        return Ok(());
    }
    log(&format!("preparing {}: first boot (once; its clones skip it)", tpl.name));
    opt_in_ksm();
    crate::sim::start(&tpl.dir)?;
    let r = wait_home(&tpl.id, 1200);
    crate::sim::stop(&tpl.dir)?;
    r?;
    // its stop must be complete before it is copied
    wait_stopped(&tpl.id, 60);
    wait_gone(&tpl.dir, 90)
}

#[derive(Debug, Clone, Default)]
pub struct UpOpts {
    pub model: String,
    /// iOS version / build (as sim_add_device), default 27.2
    pub os: String,
    pub preset: Option<String>,
    pub reserve_mb: f64,
    pub force: bool,
    /// give each member a paired watch: Some("") / Some("auto") the newest model for the phone's watchOS, else a model
    pub watch: Option<String>,
    /// make the template from this saved state (x86sim saved restore) instead of a new device of the model
    pub from: Option<String>,
}

/// The pool's template made from a saved state (core saved.rs restore), when it has none yet; the pool takes
/// the state's model. A pool made from one state is not switched to another (down --delete first).
fn template_from_saved(pool: &str, from: &str, log: &mut dyn FnMut(&str)) -> Result<()> {
    let tname = template_name(pool);
    let have = instance::find(&format!("device-a64-{tname}")).is_some();
    let was = with_state(pool, |st| Ok(st.from.clone()))?;
    if have {
        anyhow::ensure!(
            was == from,
            "pool {pool}'s template was made from {} (down --delete to make it from {from})",
            if was.is_empty() { "a new device".to_string() } else { format!("saved {was}") }
        );
        return Ok(());
    }
    log(&format!("making {tname} from saved {from}"));
    crate::saved::restore(from, &tname, false).map_err(|e| anyhow::anyhow!("saved restore {from}: {e}"))?;
    let d = member_dir(&tname);
    anyhow::ensure!(d.join("runtime").exists(), "saved restore {from} made no {}", d.display());
    let model = std::fs::read_to_string(d.join("model")).map(|s| s.trim().to_string()).unwrap_or_default();
    with_state(pool, |st| {
        if st.model.is_empty() || st.members.is_empty() {
            st.model = model.clone();
        }
        st.from = from.to_string();
        Ok(())
    })
}

/// Makes the pool N phones big and boots those that are off, one at a time, while memory allows. Returns the
/// members booted and running.
pub fn up(pool: &str, n: usize, o: &UpOpts, log: &mut dyn FnMut(&str)) -> Result<Vec<String>> {
    check_name(pool)?;
    if let Some(f) = o.from.as_deref().filter(|f| !f.is_empty()) {
        template_from_saved(pool, f, log)?;
    }
    let model = with_state(pool, |st| {
        if st.model.is_empty() {
            st.model = if o.model.is_empty() { "iPhone 17 Pro".into() } else { o.model.clone() };
        } else if !o.model.is_empty() && o.model != st.model {
            bail!("pool {pool} is of {} devices (down --delete to change the model)", st.model);
        }
        if let Some(w) = &o.watch {
            if st.watch_model.is_empty() || (w != "auto" && !w.is_empty() && *w != st.watch_model && instance::find(&format!("device-a64-{}", watch_template_name(pool))).is_none()) {
                st.watch_model = if w.is_empty() { "auto".into() } else { w.clone() };
            }
        }
        Ok(st.model.clone())
    })?;
    let with_watches = with_state(pool, |st| Ok(!st.watch_model.is_empty()))?;
    // the template
    let tname = template_name(pool);
    let tpl = match instance::find(&format!("device-a64-{tname}")) {
        Some(t) => t,
        None => {
            log(&format!("creating {tname} ({model})"));
            let rt = pick_runtime(&model, if o.os.is_empty() { "27.2" } else { &o.os })?;
            let d = crate::sim::create_device(&model, &tname, &rt)?;
            // only ever a phone dir of ours under var/ (never a path made of a script's report)
            anyhow::ensure!(d == member_dir(&tname), "device create made {} (expected {})", d.display(), member_dir(&tname).display());
            if let Some(p) = &o.preset {
                crate::features::apply_preset(&d, p)?;
            }
            instance::load(&d)
        }
    };
    anyhow::ensure!(!running(&tpl.id), "{} is running: stop it first (clones are copied from it)", tpl.name);
    prepare_template(&tpl, log)?;
    wait_gone(&tpl.dir, 30)?;
    // members 1..n (clones)
    let reflink = reflink_supported();
    for i in 1..=n {
        let name = format!("{pool}-{i}");
        let id = format!("device-a64-{name}");
        if !member_dir(&name).exists() {
            let t0 = Instant::now();
            clone_phone(&tpl, &name)?;
            log(&format!("{name}: cloned from {} in {:.1} s ({})", tpl.name, t0.elapsed().as_secs_f64(), if reflink { "reflink" } else { "full copy: this file system has no reflinks" }));
        }
        with_state(pool, |st| {
            st.members.entry(id.clone()).or_insert_with(|| Member { id: id.clone(), state: "free".into(), ..Default::default() });
            Ok(())
        })?;
        if with_watches {
            ensure_watch(pool, &id, log)?;
        }
    }
    // boot those that are off, one at a time, within memory
    opt_in_ksm();
    {
        let k = ksm();
        if k.running && k.pages_to_scan < KSM_BOOT_PAGES && (1..=n).any(|i| !running(&format!("device-a64-{pool}-{i}"))) {
            ksm_set_pages(KSM_BOOT_PAGES);
        }
    }
    let mut up = vec![];
    for i in 1..=n {
        let id = format!("device-a64-{pool}-{i}");
        let lv = live();
        if lv.get(&id).is_some_and(|s| s.state != "off") {
            let watch = with_state(pool, |st| Ok(st.members.get(&id).and_then(|m| m.watch.clone())))?;
            bring_up(&id, watch.as_deref())?;
            up.push(id);
            continue;
        }
        let cost = with_state(pool, |st| {
            remeasure(st, &lv);
            Ok(if st.cost_mb > 0.0 {
                st.cost_mb
            } else if !st.watch_model.is_empty() {
                DEFAULT_COST_MB + DEFAULT_WATCH_MB
            } else {
                DEFAULT_COST_MB
            })
        })?;
        // the host limits (crate::limits: devices running, free memory, load) always; --force does not pass them
        if let Err(e) = crate::limits::check(Some(&member_dir(&format!("{pool}-{i}")))) {
            log(&format!("stopping at {} of {n} devices: {e:#}", up.len()));
            break;
        }
        let avail = mem_available_mb();
        let reserve = if o.reserve_mb > 0.0 { o.reserve_mb } else { default_reserve_mb() };
        if avail - cost < reserve && !o.force {
            log(&format!(
                "stopping at {} of {n} devices: {avail:.0} MB available, one more needs ~{cost:.0} MB and {reserve:.0} MB stay free (--reserve-mb / --force){}",
                up.len(),
                if ksm().running { "" } else { "; KSM is off: `x86sim pool ksm on` lets devices share identical memory" }
            ));
            break;
        }
        let watch = with_state(pool, |st| Ok(st.members.get(&id).and_then(|m| m.watch.clone())))?;
        log(&format!("booting {pool}-{i}{} ({avail:.0} MB available, ~{cost:.0} MB per device)", if watch.is_some() { " and its watch" } else { "" }));
        bring_up(&id, watch.as_deref())?;
        log(&format!("{pool}-{i}: at its home screen"));
        up.push(id);
    }
    // every device is up: ksmd can scan slower (it merged the boots' memory; little changes now)
    let k = ksm();
    if k.running && !up.is_empty() && k.pages_to_scan > k.idle_pages {
        if ksm_set_pages(k.idle_pages) {
            log(&format!("KSM: {} pages a scan now that the devices are up (was {})", k.idle_pages, k.pages_to_scan));
        } else {
            log(&format!(
                "KSM scans {} pages every {} ms; with the devices up, `x86sim pool ksm idle` slows it to {} (less CPU, merging goes on; needs root)",
                k.pages_to_scan, k.sleep_millisecs, k.idle_pages
            ));
        }
    }
    // measure now that they are up
    let lv = live();
    with_state(pool, |st| {
        remeasure(st, &lv);
        Ok(())
    })?;
    Ok(up)
}

fn pick_runtime(model: &str, want: &str) -> Result<PathBuf> {
    let model_id = crate::sim::models().into_iter().find(|m| m.0 == model || m.1 == model).map(|m| m.1).with_context(|| format!("no model {model:?} (x86sim device models)"))?;
    let pname = crate::sim::platform_name(crate::sim::model_platform(&model_id));
    let c: Vec<_> = crate::sim::runtimes()
        .into_iter()
        .filter(|r| r.0.starts_with(&format!("{pname} ")) && (r.0.starts_with(&format!("{pname} {want} ")) || r.0.contains(want)))
        .filter(|r| crate::sim::runtime_allows(&r.1, &model_id))
        .collect();
    c.iter().find(|r| !crate::sim::runtime_restricted_to(&r.1).is_empty()).or(c.first()).map(|r| r.1.clone()).with_context(|| format!("no {pname} {want} runtime for {model}"))
}

// ---- take / release ----

#[derive(Debug, Clone, Default)]
pub struct TakeOpts {
    pub holder: String,
    pub holder_pid: Option<u32>,
    pub ttl_s: u64,
    pub reset: String,
    /// wait up to this long for a free phone
    pub wait_s: u64,
    /// a phone with its paired watch, both booted (a member without one gets one: ensure_watch)
    pub paired_watch: bool,
    /// those the holder works with and its rank among them (crate::queue; "": X86SIM_GROUP / X86SIM_PRIORITY)
    pub group: String,
    pub priority: String,
    /// its lease is renewed by its use and parks the device when it runs out (an MCP session)
    pub parks: bool,
}

impl TakeOpts {
    fn who(&self) -> Result<Who> {
        let env = Who::me("cli");
        let holder = if self.holder.is_empty() { "?".to_string() } else { self.holder.clone() };
        let pid = self.holder_pid.map(|p| p as i64);
        Who { group: if self.group.is_empty() { std::env::var("X86SIM_GROUP").ok().filter(|g| !g.is_empty()).unwrap_or_else(|| holder.clone()) } else { self.group.clone() }, holder, pid, start: pid.and_then(crate::limits::proc_start), priority: env.priority }
            .priority(Some(&self.priority))
    }
}

/// how long a take waits for the parked device it was given to be reset, whatever its own wait
const HANDOVER_WAIT_S: f64 = 120.0;

/// `x86sim pool take --json`, MCP phone_take: a leased device
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct Taken {
    pub schema: crate::json::Schema<1>,
    /// the phone's name (as x86sim / MCP tools take it)
    pub phone: String,
    pub id: String,
    pub path: PathBuf,
    /// when the lease ends (unix seconds)
    pub expires: u64,
    pub ttl_ms: u64,
    pub reset: String,
    /// its paired watch's name (paired_watch), released and reset with it
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watch_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watch_path: Option<PathBuf>,
}

/// Takes a booted, free phone of the pool (atomic across processes); with `paired_watch`, one whose paired watch is
/// booted too (a free phone without one gets one, made and booted while it is held). A take waits in the pool's
/// queue (crate::queue): free phones go to those ahead first. The first in line with none free is given a parked
/// one (reset, then handed over) or, when it waits, has a member that is off booted for it (through the host's own
/// queue for a device slot, as the taker).
pub fn take(pool: &str, o: &TakeOpts) -> Result<Taken> {
    let reset = if o.reset.is_empty() { "apps".to_string() } else { o.reset.clone() };
    anyhow::ensure!(RESETS.contains(&reset.as_str()), "reset: one of {}", RESETS.join(", "));
    let ttl = if o.ttl_s == 0 { DEFAULT_TTL_S } else { o.ttl_s };
    let who = o.who()?;
    let ticket = queue::Ticket::new();
    let line = dir().join(pool).display().to_string();
    let t0 = Instant::now();
    let mut until = o.wait_s as f64;
    loop {
        let lv = live();
        // a phone made ready here while it is held: its watch (re)made, or booted because it was off
        let mut setup: Option<String> = None;
        let mut cancelled = false;
        let mut handed = false;
        // (one that is off: it is its taker's in the queue only once it is up, so its boot waits for a device slot as
        // any other does)
        let mut boots = false;
        let got = with_state(pool, |st| {
            reap(st);
            recycle_hung(st, &lv);
            let Some(ahead) = queue::pool_wait(&line, &ticket.0, &who)? else {
                cancelled = true;
                return Ok(None);
            };
            let free = |m: &&Member| m.state == "free" && ready(lv.get(&m.id));
            let watch_ready = |m: &Member| m.watch.as_ref().is_some_and(|w| ready(lv.get(w)));
            let nfree = st.members.values().filter(free).count();
            let id = if nfree <= ahead {
                None
            } else if o.paired_watch {
                st.members.values().filter(free).find(|m| watch_ready(m)).map(|m| m.id.clone())
            } else {
                // without a watch asked for: a phone that has none first (its watch stays for paired takes)
                st.members.values().filter(free).find(|m| m.watch.is_none()).or_else(|| st.members.values().find(|m| free(m))).map(|m| m.id.clone())
            };
            let (id, prov) = match id {
                Some(id) => (id, false),
                // no free pair: a free phone gets its watch (one that has an off or missing one, else any)
                None if o.paired_watch && nfree > ahead => {
                    let pick = st.members.values().filter(free).find(|m| m.watch.is_some()).or_else(|| st.members.values().find(|m| free(m))).map(|m| m.id.clone());
                    match pick {
                        Some(id) => (id, true),
                        None => return Ok(None),
                    }
                }
                // the next in line and none free: one being reset is on its way; else a parked one is reset for it;
                // else, for a taker that waits, one that is off is booted
                None if ahead == 0 && nfree == 0 && !st.members.values().any(|m| m.state == "resetting") => {
                    let holds = queue::with(|q| q.holds.clone())?;
                    let t = crate::limits::now();
                    let parked = |m: &&Member| m.state == "leased" && m.lease.as_ref().is_some_and(|l| l.held) && ready(lv.get(&m.id)) && holds.get(&hold_key(&m.id)).is_some_and(|h| h.yields(t));
                    let off = |m: &&Member| m.state == "free" && lv.get(&m.id).is_some_and(|s| s.state == "off");
                    if let Some(id) = st.members.values().find(parked).map(|m| m.id.clone()) {
                        let by = st.members[&id].lease.as_ref().map(|l| l.holder.clone()).unwrap_or_default();
                        end_lease(st, &id, &format!("parked by {by}: given to {}", who.holder), None);
                        handed = true;
                        return Ok(None);
                    }
                    match st.members.values().find(off).filter(|_| o.wait_s > 0).map(|m| m.id.clone()) {
                        Some(id) => {
                            boots = true;
                            (id, true)
                        }
                        None => return Ok(None),
                    }
                }
                None => return Ok(None),
            };
            let dev = lv[&id].path.clone();
            let w = st.members[&id].watch.clone();
            let l = Lease {
                holder: who.holder.clone(),
                holder_pid: o.holder_pid,
                holder_start: o.holder_pid.and_then(proc_start),
                taken: now(),
                expires: now() + ttl,
                reset: reset.clone(),
                apps_at_take: installed_apps(&dev),
                watch_apps_at_take: w.as_ref().map(|w| installed_apps(&var_dir(w))).unwrap_or_default(),
                held: !boots,
                parks: o.parks,
            };
            anyhow::ensure!(o.holder_pid.is_none() || l.holder_start.is_some(), "holder pid {} is not running", o.holder_pid.unwrap_or(0));
            if boots {
                queue::release(&dev, None)?;
            } else {
                queue::hold(&dev, Hold { pool: pool.into(), ..Hold::new(who.clone(), ttl) })?;
            }
            queue::with(|q| q.waiters.remove(&ticket.0))?;
            let m = st.members.get_mut(&id).unwrap();
            m.state = "leased".into();
            m.note = if prov { "leased; being made ready for its taker (booted, its paired watch)".into() } else { String::new() };
            let expires = l.expires;
            m.lease = Some(l);
            if prov {
                setup = Some(id.clone());
            }
            let wi = w.as_ref().and_then(|w| lv.get(w));
            Ok(Some(Taken {
                phone: lv[&id].name.clone(),
                id: id.clone(),
                path: dev,
                expires,
                ttl_ms: ttl * 1000,
                reset: reset.clone(),
                watch: if o.paired_watch { wi.map(|s| s.name.clone()) } else { None },
                watch_id: if o.paired_watch { w.clone() } else { None },
                watch_path: if o.paired_watch { wi.map(|s| s.path.clone()) } else { None },
                ..Default::default()
            }))
        })?;
        anyhow::ensure!(!cancelled, "taken out of the queue of pool {pool}");
        if handed {
            until = until.max(t0.elapsed().as_secs_f64() + HANDOVER_WAIT_S);
        }
        if let (Some(mut t), Some(id)) = (got.clone(), setup) {
            let left = (until - t0.elapsed().as_secs_f64()).max(0.0) as u64;
            let r = (|| -> Result<Option<String>> {
                let w = if o.paired_watch { Some(ensure_watch(pool, &id, &mut |s| tracing::info!(component = "pool", device = %id, "{s}"))?) } else { None };
                bring_up_as(&id, w.as_deref(), &who, left)?;
                Ok(w)
            })();
            match r {
                Ok(w) => {
                    let wi = w.as_ref().map(|w| instance::find(w).context("the watch vanished")).transpose()?;
                    with_state(pool, |st| {
                        if let Some(l) = st.members.get_mut(&id).and_then(|m| m.lease.as_mut()) {
                            if let Some(wi) = &wi {
                                l.watch_apps_at_take = installed_apps(&wi.dir);
                            }
                            if !l.held {
                                l.held = true;
                                queue::hold(&t.path, Hold { pool: pool.into(), ..Hold::new(who.clone(), ttl) })?;
                            }
                        }
                        if let Some(m) = st.members.get_mut(&id) {
                            m.note.clear();
                        }
                        Ok(())
                    })?;
                    if let Some(wi) = wi {
                        t.watch = Some(wi.name);
                        t.watch_id = Some(wi.id);
                        t.watch_path = Some(wi.dir);
                    }
                    return Ok(t);
                }
                Err(e) => {
                    with_state(pool, |st| {
                        if let Some(m) = st.members.get_mut(&id) {
                            m.free(format!("making it ready for its taker failed: {e:#}"));
                        }
                        Ok(())
                    })?;
                    return Err(e.context(format!("making {} ready (booted, its paired watch)", t.phone)));
                }
            }
        }
        if let Some(t) = got {
            return Ok(t);
        }
        if t0.elapsed().as_secs_f64() >= until {
            let s = status(pool)?;
            let off = s.members.iter().filter(|m| !m.ready && m.state == "free").count();
            bail!(
                "no free device in pool {pool} ({} members: {} leased, {} resetting, {} not booted){}",
                s.members.len(),
                s.members.iter().filter(|m| m.state == "leased").count(),
                s.members.iter().filter(|m| m.state == "resetting").count(),
                off,
                if s.members.is_empty() {
                    format!(": x86sim pool up N --pool {pool}")
                } else if off > 0 && o.wait_s == 0 {
                    ": a take that waits (wait_s / --wait) has one booted".to_string()
                } else {
                    String::new()
                }
            );
        }
        crate::cancel::check()?;
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn member_of(st: &State, phone: &str) -> Result<String> {
    let inst = instance::find(phone).with_context(|| format!("no device {phone:?}"))?;
    // a member's paired watch names its member (released, renewed together)
    if let Some(m) = st.members.values().find(|m| m.watch.as_deref() == Some(inst.id.as_str())) {
        return Ok(m.id.clone());
    }
    anyhow::ensure!(st.members.contains_key(&inst.id), "{phone} is not in pool {}", st.pool);
    Ok(inst.id)
}

/// Gives a phone back: it is reset in the background (`reset`: none | apps | restart | erase; default the lease's)
pub fn release(pool: &str, phone: &str, reset: Option<&str>) -> Result<String> {
    with_state(pool, |st| {
        reap(st);
        let id = member_of(st, phone)?;
        let m = &st.members[&id];
        anyhow::ensure!(m.state == "leased", "{phone} is not taken ({}{})", m.state, if m.note.is_empty() { String::new() } else { format!(": {}", m.note) });
        let mode = reset.map(String::from).or_else(|| m.lease.as_ref().map(|l| l.reset.clone())).filter(|s| !s.is_empty()).unwrap_or_else(|| "apps".into());
        anyhow::ensure!(RESETS.contains(&mode.as_str()), "reset: one of {}", RESETS.join(", "));
        if mode == "none" {
            st.members.get_mut(&id).unwrap().free("released (no reset)".into());
        } else {
            spawn_reset(st, &id, &mode, "released")?;
        }
        Ok(mode)
    })
}

/// Extends a lease
pub fn renew(pool: &str, phone: &str, ttl_s: u64) -> Result<u64> {
    with_state(pool, |st| {
        reap(st);
        let id = member_of(st, phone)?;
        let m = st.members.get_mut(&id).unwrap();
        let l = m.lease.as_mut().filter(|_| m.state == "leased").with_context(|| format!("{phone} is not taken"))?;
        l.expires = now() + if ttl_s == 0 { DEFAULT_TTL_S } else { ttl_s };
        if l.held {
            queue::renew(&var_dir(&id), ttl_s)?;
        }
        Ok(l.expires)
    })
}

/// The reset worker (`x86sim pool _reset`): runs detached, then the member is free again (reap sees the worker gone).
/// A member with a paired watch: the watch is reset the same way.
pub fn reset_worker(pool: &str, id: &str, mode: &str, apps_at_take: &[String], watch_apps_at_take: &[String]) -> Result<()> {
    opt_in_ksm();
    let inst = instance::find(id).context("device vanished")?;
    let watch = with_state(pool, |st| Ok(st.members.get(id).and_then(|m| m.watch.clone())))?.and_then(|w| instance::find(&w));
    let _s = tracing::info_span!("reset", component = "pool", device = %inst.name, mode).entered();
    let say = |s: &str| tracing::info!("{s}");
    // a phone whose SpringBoard stopped answering is restarted whatever the mode: uninstalling and Home need it
    let hung = instance::summaries(0).into_iter().any(|s| s.id == id && s.hung);
    if hung {
        say("SpringBoard does not answer: restarting");
    }
    let mode = if hung && mode == "apps" { "restart" } else { mode };
    // a reset of a running phone keeps its device slot while it is off (erase); one that is off already (its room went
    // to a waiter) has none and waits for one as any boot does
    if running(id) && mode != "clean" {
        let me = std::process::id() as i64;
        queue::hold(&inst.dir, Hold { pool: pool.into(), ttl: 0.0, expires: 0.0, ..Hold::new(Who::pool(pool, Some(me)), 0) })?;
    }
    let new_on = |d: &Instance, before: &[String]| installed_apps(&d.dir).iter().any(|a| !before.contains(a));
    // a fresh clone of the template in the same folder: the same UDID (crate::mksimdevice), so a pair still names it
    let reclone = |d: &Instance, tpl: &str| -> Result<()> {
        let t = instance::find(&format!("device-a64-{tpl}")).with_context(|| format!("the pool's {tpl} is gone"))?;
        std::fs::remove_dir_all(&d.dir)?;
        clone_phone(&t, d.id.strip_prefix("device-a64-").unwrap_or(&d.id)).map(|_| ())
    };
    // the apps installed on a device during the lease go (it is running)
    let uninstall_new = |d: &Instance, before: &[String]| {
        let now_apps = installed_apps(&d.dir);
        for a in now_apps.iter().filter(|a| !before.contains(a)) {
            match crate::apps::uninstall(d, a) {
                Ok(_) => say(&format!("{}: uninstalled {a}", d.name)),
                Err(e) => say(&format!("{}: uninstall {a}: {e:#}", d.name)),
            }
        }
        crate::hid::Hid::new(&d.sock).press_for("home", 100);
    };
    match mode {
        // its room went to a waiter while it was parked, and it is stopped: what the lease left on it goes with a
        // fresh clone (it stays off: the next take that waits boots it)
        "clean" => {
            for (d, before, tpl) in std::iter::once((&inst, apps_at_take, template_name(pool))).chain(watch.as_ref().map(|w| (w, watch_apps_at_take, watch_template_name(pool)))) {
                anyhow::ensure!(wait_stopped(&d.id, 120), "{} did not stop", d.id);
                wait_gone(&d.dir, 90)?;
                if new_on(d, before) {
                    reclone(d, &tpl)?;
                    say(&format!("{}: apps were left on it: a fresh clone of the template", d.name));
                }
            }
        }
        "apps" => {
            let off = !running(id) || watch.as_ref().is_some_and(|w| !running(&w.id));
            if off && (new_on(&inst, apps_at_take) || watch.as_ref().is_some_and(|w| new_on(w, watch_apps_at_take))) {
                say("off: apps left; booting instead");
                bring_up(id, watch.as_ref().map(|w| w.id.as_str()))?;
            }
            if running(id) {
                uninstall_new(&inst, apps_at_take);
            }
            if let Some(w) = watch.as_ref().filter(|w| running(&w.id)) {
                uninstall_new(w, watch_apps_at_take);
            }
            say("home");
        }
        "restart" => {
            crate::sim::restart(&inst.dir)?;
            if let Some(w) = &watch {
                crate::sim::restart(&w.dir)?;
            }
            std::thread::sleep(Duration::from_secs(5));
            bring_up(id, watch.as_ref().map(|w| w.id.as_str()))?;
            say("restarted");
        }
        "erase" => {
            let devs: Vec<(&Instance, String)> = std::iter::once((&inst, template_name(pool))).chain(watch.as_ref().map(|w| (w, watch_template_name(pool)))).collect();
            for (_, tpl) in &devs {
                instance::find(&format!("device-a64-{tpl}")).with_context(|| format!("the pool's {tpl} is gone"))?;
            }
            // the phone's stop also stops its watch (pairs: together); one still up is stopped after it
            for (d, _) in &devs {
                if running(&d.id) {
                    crate::sim::stop(&d.dir)?;
                }
                anyhow::ensure!(wait_stopped(&d.id, 60), "{} did not stop", d.id);
                wait_gone(&d.dir, 90)?;
            }
            for (d, tpl) in &devs {
                reclone(d, tpl)?;
            }
            bring_up(id, watch.as_ref().map(|w| w.id.as_str()))?;
            say("erased (fresh clone of the template) and booted");
        }
        _ => {}
    }
    Ok(())
}

// ---- status / down ----

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct MemberStatus {
    pub phone: String,
    pub id: String,
    /// free | leased | resetting
    pub state: String,
    /// booted, at its home screen and its SpringBoard answers
    pub ready: bool,
    /// running but its SpringBoard does not answer (it is restarted when free)
    pub hung: bool,
    /// off | starting | running | stopping
    pub phase: String,
    pub memory_mb: f64,
    pub holder: Option<String>,
    pub holder_pid: Option<u32>,
    /// the time left on the lease
    pub expires_in_ms: Option<i64>,
    /// its holder parked it, or its lease ran out: the next take that waits gets it (reset first)
    pub parked: bool,
    pub reset: Option<String>,
    pub note: String,
    /// its paired watch, if it has one
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watch: Option<WatchStatus>,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct WatchStatus {
    pub phone: String,
    pub id: String,
    pub ready: bool,
    pub phase: String,
    pub memory_mb: f64,
}

/// `x86sim pool status --json`, MCP pool_status
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct PoolStatus {
    pub schema: crate::json::Schema<1>,
    pub pool: String,
    pub model: String,
    pub template: Option<String>,
    /// the members' paired watch model ("" = no watches)
    pub watch_model: String,
    pub members: Vec<MemberStatus>,
    /// members whose phone and paired watch are both free and ready (phone_take paired_watch)
    pub free_pairs: usize,
    pub free: usize,
    pub cost_mb: f64,
    pub mem_available_mb: f64,
    /// phones that could still boot now (by available memory, the cost and the default reserve, and the host's
    /// device limit)
    pub room_for: usize,
    /// the host limits and their use (crate::limits::status)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limits: Option<crate::limits::Status>,
    pub ksm: Ksm,
    pub reflink: bool,
}

pub fn status(pool: &str) -> Result<PoolStatus> {
    let lv = live();
    let st = with_state(pool, |st| {
        reap(st);
        recycle_hung(st, &lv);
        remeasure(st, &lv);
        Ok(st.clone())
    })?;
    let t = now() as i64;
    let holds = queue::with(|q| q.holds.clone()).unwrap_or_default();
    let hold = |m: &Member| holds.get(&hold_key(&m.id)).filter(|_| m.lease.as_ref().is_some_and(|l| l.held));
    let members: Vec<MemberStatus> = st
        .members
        .values()
        .map(|m| {
            let s = lv.get(&m.id);
            MemberStatus {
                phone: s.map(|s| s.name.clone()).unwrap_or_else(|| m.id.clone()),
                id: m.id.clone(),
                state: m.state.clone(),
                ready: ready(s),
                hung: s.is_some_and(|s| s.hung),
                phase: s.map(|s| s.state.clone()).unwrap_or_else(|| "missing".into()),
                memory_mb: s.map(|s| s.memory_mb).unwrap_or(0.0),
                holder: m.lease.as_ref().map(|l| l.holder.clone()),
                holder_pid: m.lease.as_ref().and_then(|l| l.holder_pid),
                expires_in_ms: m.lease.as_ref().map(|l| (hold(m).map_or(l.expires as i64, |h| h.expires as i64) - t) * 1000),
                parked: hold(m).is_some_and(|h| h.yields(crate::limits::now())),
                reset: m.lease.as_ref().map(|l| l.reset.clone()),
                note: m.note.clone(),
                watch: m.watch.as_ref().map(|w| {
                    let s = lv.get(w);
                    WatchStatus {
                        phone: s.map(|s| s.name.clone()).unwrap_or_else(|| w.clone()),
                        id: w.clone(),
                        ready: ready(s),
                        phase: s.map(|s| s.state.clone()).unwrap_or_else(|| "missing".into()),
                        memory_mb: s.map(|s| s.memory_mb).unwrap_or(0.0),
                    }
                }),
            }
        })
        .collect();
    let cost = if st.cost_mb > 0.0 { st.cost_mb } else { DEFAULT_COST_MB };
    let avail = mem_available_mb();
    let lim = crate::limits::status_now().ok();
    let (floor, slots) = lim.as_ref().and_then(|l| serde_json::to_value(l).ok()).as_ref().map(crate::limits::headroom).unwrap_or((0.0, None));
    let by_mem = ((avail - floor.max(DEFAULT_RESERVE_MB)) / cost).floor().max(0.0) as usize;
    Ok(PoolStatus {
        pool: pool.into(),
        model: st.model.clone(),
        template: instance::find(&format!("device-a64-{}", template_name(pool))).map(|t| t.name),
        watch_model: st.watch_model.clone(),
        free: members.iter().filter(|m| m.state == "free" && m.ready).count(),
        free_pairs: members.iter().filter(|m| m.state == "free" && m.ready && m.watch.as_ref().is_some_and(|w| w.ready)).count(),
        members,
        cost_mb: (cost * 10.0).round() / 10.0,
        mem_available_mb: avail.round(),
        room_for: slots.map_or(by_mem, |n| n.min(by_mem)),
        limits: lim,
        ksm: ksm(),
        reflink: reflink_supported(),
        ..Default::default()
    })
}

/// `x86sim pool up N --json`: the pool's devices at their home screen
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct Up {
    pub schema: crate::json::Schema<1>,
    pub pool: String,
    pub running: Vec<String>,
}

/// Pools with a state file (var/pool/*.json)
pub fn pools() -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir()).into_iter().flatten().flatten().filter_map(|e| e.file_name().to_string_lossy().strip_suffix(".json").map(String::from)).collect();
    v.sort();
    v
}

/// Stops the pool's phones (leased ones only with `force`); `delete`: removes them, the template and the state too
pub fn down(pool: &str, delete: bool, force: bool, log: &mut dyn FnMut(&str)) -> Result<()> {
    let st = with_state(pool, |st| {
        reap(st);
        Ok(st.clone())
    })?;
    let busy: Vec<&String> = st.members.values().filter(|m| m.state != "free").map(|m| &m.id).collect();
    anyhow::ensure!(force || busy.is_empty(), "taken or resetting: {} (--force to stop them anyway)", busy.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "));
    for id in st.members.keys() {
        // a reset worker still running would boot it again
        if let Some(p) = st.members[id].worker.filter(|_| worker_running(&st.members[id])) {
            // SAFETY: the worker pid recorded for this member, checked to be our worker (pid and start time)
            unsafe {
                libc::kill(p as i32, libc::SIGTERM);
            }
        }
        if running(id) {
            log(&format!("stopping {id}"));
            crate::sim::stop(&var_dir(id))?;
        }
        if let Some(w) = st.members[id].watch.as_ref().filter(|w| running(w)) {
            log(&format!("stopping {w}"));
            crate::sim::stop(&var_dir(w))?;
        }
    }
    if delete {
        let mut ids: Vec<String> = st.members.keys().cloned().collect();
        ids.extend(st.members.values().filter_map(|m| m.watch.clone()));
        ids.push(format!("device-a64-{}", template_name(pool)));
        ids.push(format!("device-a64-{}", watch_template_name(pool)));
        // the members' pairs go with them
        let udids: Vec<String> = ids.iter().filter_map(|i| instance::find(i)).map(|i| i.udid).collect();
        for p in crate::pairs::list().into_iter().filter(|p| udids.contains(&p.watch) || udids.contains(&p.phone)) {
            crate::pairs::unpair(&p.id)?;
        }
        let mut mon = instance::Monitor::default();
        for id in ids {
            let Some(inst) = instance::find(&id) else { continue };
            let mut ok = false;
            for _ in 0..60 {
                let s = mon.poll(std::slice::from_ref(&inst));
                if s.first().is_none_or(|s| s.phase == instance::Phase::Off && s.launchd_pid.is_none()) {
                    ok = true;
                    break;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            anyhow::ensure!(ok, "{id} did not stop");
            // as `x86sim device delete`: also the prefix's overlay work folder, which holds a root-owned dir
            let d = crate::devdelete::delete(&inst, false, false)?;
            log(&format!("deleted {id}"));
            for l in &d.left {
                log(&format!("{id}: left behind: {l}"));
            }
        }
        // removed while holding the lock (lock_pool: a waiter on the old file opens the path again)
        let lock = lock_pool(pool)?;
        let _ = std::fs::remove_file(dir().join(format!("{pool}.json")));
        let _ = std::fs::remove_file(dir().join(format!("{pool}.lock")));
        drop(lock);
        for e in std::fs::read_dir(dir()).into_iter().flatten().flatten() {
            if e.file_name().to_string_lossy().starts_with(&format!("{pool}.device-a64-")) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    } else {
        with_state(pool, |st| {
            for m in st.members.values_mut() {
                m.state = "free".into();
                m.lease = None;
                m.worker = None;
                m.worker_start = None;
            }
            Ok(())
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dead_and_reused_holders() {
        let me = std::process::id();
        let l = Lease { holder_pid: Some(me), holder_start: proc_start(me), ..Default::default() };
        assert!(holder_alive(&l));
        let reused = Lease { holder_pid: Some(me), holder_start: proc_start(me).map(|s| s + 1), ..Default::default() };
        assert!(!holder_alive(&reused));
        let gone = Lease { holder_pid: Some(0x3fff_fff0), holder_start: Some(1), ..Default::default() };
        assert!(!holder_alive(&gone));
        assert!(holder_alive(&Lease::default()));
    }

    #[test]
    fn workers_by_pid_and_start_time() {
        let me = std::process::id();
        let m = |pid: Option<u32>, start: Option<u64>| Member { worker: pid, worker_start: start, ..Default::default() };
        assert!(worker_running(&m(Some(me), proc_start(me))));
        // the pid reused by another process (here: this test, under another start time) is not our worker
        assert!(!worker_running(&m(Some(me), proc_start(me).map(|s| s + 1))));
        assert!(!worker_running(&m(Some(0x3fff_fff0), Some(1))));
        assert!(!worker_running(&m(None, None)));
    }

    #[test]
    fn a_removed_lock_file_is_not_held_twice() {
        // a pool name of this test's own; its lock and state live in var/pool
        let pool = format!("t{}", std::process::id() % 100000);
        let a = lock_pool(&pool).unwrap();
        let p = dir().join(format!("{pool}.lock"));
        let (tx, rx) = std::sync::mpsc::channel();
        let pool2 = pool.clone();
        let waiter = std::thread::spawn(move || {
            let l = lock_pool(&pool2).unwrap();
            use std::os::unix::fs::MetadataExt;
            tx.send(l.metadata().unwrap().ino()).unwrap();
            l
        });
        std::thread::sleep(Duration::from_millis(200));
        // removed while held (down --delete); a third process opens the new file
        std::fs::remove_file(&p).unwrap();
        drop(a);
        let ino = rx.recv().unwrap();
        use std::os::unix::fs::MetadataExt;
        assert_eq!(ino, std::fs::metadata(&p).unwrap().ino(), "the waiter holds the file at the path, not the removed one");
        drop(waiter.join().unwrap());
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn names() {
        assert!(check_name("pool").is_ok());
        assert!(check_name("wt-pool").is_ok());
        assert!(check_name("../x").is_err());
        assert!(check_name("").is_err());
    }
}
