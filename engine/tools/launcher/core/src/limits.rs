//! Host resource limits (docs/LIMITS.md): devices running at once, the free memory and load a boot needs, the memory
//! of all devices together, each device's caps. `x86sim ctl limits`, the boot's gate, the hub, MCP and pool use it.
//!
//! State: <run dir>/x86sim-limits/{lock,claims.json}, shared by every checkout. A device counts while its
//! darlingserver hosts launchd_sim, or while a boot that passed the gate is still starting (its claim: the owner lives
//! and its TTL has not run out). Gates take the lock in turn, so two boots racing for the last slot see each other.
use crate::aot::repo_root;
use crate::devlife::realpath;
use crate::exit::fail;
use crate::queue::{Hold, Queue, Waiter, Who};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The exit status at a limit (`x86sim limits gate` / `check`, the boot)
pub const EXIT_LIMIT: i32 = 3;
/// how long the launcher's claim holds a slot for the boot it spawns, until that one's own gate takes it over
const CLAIM_TTL_S: u64 = 120;

/// Host-wide settings (limits.env): name, default, what it is (tooltips, MCP)
pub const GLOBAL: [(&str, &str, &str); 10] = [
    ("X86SIM_MAX_DEVICES", "0", "Devices running at once, from every entry point (0 = no limit)"),
    ("X86SIM_COUNT_WATCHES", "1", "A running Apple Watch counts toward the device limit (1) or not (0)"),
    ("X86SIM_MIN_FREE_MEM", "3G", "Free memory (MemAvailable) a boot needs, e.g. 5G (0 = off)"),
    ("X86SIM_MAX_LOAD", "2x", "1-minute load a boot must be under: 2x = twice the CPUs, or a number (0 = off)"),
    ("X86SIM_TOTAL_MEM_MAX", "", "Memory for all devices together (x86sim.slice MemoryMax), e.g. 24G (empty = none)"),
    ("X86SIM_MEM_MAX", "12G", "Default memory cap of each device (MemoryMax)"),
    ("X86SIM_CPU_QUOTA", "", "Default CPU cap of each device (CPUQuota), e.g. 400% = four cores (empty = none)"),
    ("X86SIM_CPU_WEIGHT", "40", "Default CPU weight of each device (desktop apps: 100)"),
    ("X86SIM_IO_MAX", "40M", "Default disk read/write cap of each device, bytes/s (0 = no scope at all)"),
    ("X86SIM_DEVICE_SWAP", "auto", "May devices swap: auto (only when every active swap is zram), on, off"),
];

/// The host-wide limits the gate reads
pub const GLOBAL_KEYS: [&str; 6] = ["X86SIM_MAX_DEVICES", "X86SIM_COUNT_WATCHES", "X86SIM_MIN_FREE_MEM", "X86SIM_MAX_LOAD", "X86SIM_TOTAL_MEM_MAX", "X86SIM_DEVICE_SWAP"];
/// launcher.json field -> variable (the boot's scope / the boot)
pub const DEVICE_KEYS: [(&str, &str); 5] =
    [("mem_max", "X86SIM_MEM_MAX"), ("cpu_quota", "X86SIM_CPU_QUOTA"), ("cpu_weight", "X86SIM_CPU_WEIGHT"), ("io_max", "X86SIM_IO_MAX"), ("io_iops", "X86SIM_IO_IOPS")];

/// What `x86sim limits set` takes: the GLOBAL names and the per-device default of io_iops
fn settable(k: &str) -> bool {
    k == "X86SIM_IO_IOPS" || GLOBAL.iter().any(|g| g.0 == k)
}

fn env_set(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}

/// '5G' / '512M' / '5120' (MB) / '' -> MB (0 = off); None if unreadable
pub fn size_mb(v: &str) -> Option<f64> {
    let v = v.trim().to_uppercase();
    let v = v.trim_end_matches('B');
    if matches!(v, "" | "0" | "OFF" | "NONE" | "INFINITY") {
        return Some(0.0);
    }
    let (num, mul) = match v.char_indices().next_back()? {
        (i, 'K') => (&v[..i], 1.0 / 1024.0),
        (i, 'M') => (&v[..i], 1.0),
        (i, 'G') => (&v[..i], 1024.0),
        (i, 'T') => (&v[..i], 1024.0 * 1024.0),
        _ => (v, 1.0),
    };
    num.trim().parse::<f64>().ok().map(|f| f * mul)
}

/// '2x' -> 2 * ncpu; '24' -> 24; '0' / '' -> 0 (off); None if unreadable
pub fn load_max(v: &str, ncpu: usize) -> Option<f64> {
    let v = v.trim().to_lowercase();
    match v.strip_suffix('x') {
        _ if matches!(v.as_str(), "" | "0" | "off") => Some(0.0),
        Some(n) => n.trim().parse::<f64>().ok().map(|f| f * ncpu as f64),
        None => v.parse().ok(),
    }
}

/// The CPUs online
pub fn nproc() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1)
}

/// The host-wide limits in effect
#[derive(Debug, Clone)]
pub struct Limits {
    pub max_devices: u64,
    pub count_watches: bool,
    pub min_free_mb: f64,
    pub max_load: f64,
    pub total_mem_max: String,
    /// the GLOBAL_KEYS' values (setting or default)
    pub raw: BTreeMap<String, String>,
    pub nproc: usize,
}

impl Limits {
    pub fn raw(&self, k: &str) -> &str {
        self.raw.get(k).map(String::as_str).unwrap_or("")
    }
}

pub fn limits() -> Limits {
    limits_from(&crate::config::load())
}

pub fn limits_from(cfg: &HashMap<String, String>) -> Limits {
    let default = |k: &str| GLOBAL.iter().find(|g| g.0 == k).map_or("", |g| g.1).to_string();
    let raw: BTreeMap<String, String> = GLOBAL_KEYS.iter().map(|k| (k.to_string(), cfg.get(*k).cloned().unwrap_or_else(|| default(k)))).collect();
    let nproc = nproc();
    Limits {
        max_devices: raw["X86SIM_MAX_DEVICES"].trim().parse().unwrap_or(0),
        count_watches: !matches!(raw["X86SIM_COUNT_WATCHES"].as_str(), "0" | "no" | "false" | "off"),
        min_free_mb: size_mb(&raw["X86SIM_MIN_FREE_MEM"]).unwrap_or(0.0),
        max_load: load_max(&raw["X86SIM_MAX_LOAD"], nproc).unwrap_or(0.0),
        total_mem_max: raw["X86SIM_TOTAL_MEM_MAX"].clone(),
        raw,
        nproc,
    }
}

/// <run dir>/x86sim-limits (X86SIM_LIMITS_DIR: tests), made 0700
pub fn state_dir() -> PathBuf {
    let d = env_set("X86SIM_LIMITS_DIR").map(PathBuf::from).unwrap_or_else(|| crate::rundir::run_dir().join("x86sim-limits"));
    use std::os::unix::fs::DirBuilderExt;
    let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&d);
    d
}

/// Start time of pid (clock ticks since boot), None when it is gone (or a zombie)
pub fn proc_start(pid: i64) -> Option<i64> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut rest = s.rsplit_once(')')?.1.split_whitespace();
    if matches!(rest.next()?, "Z" | "X") {
        return None;
    }
    rest.nth(18)?.parse().ok()
}

/// A device folder (path) whose runtime is a watchOS one
pub fn is_watch(device: &str) -> bool {
    std::fs::read_to_string(Path::new(device).join("runtime")).is_ok_and(|r| r.trim().starts_with("watchos-"))
}

/// {real device path: darlingserver pid} of every running device on this host (any checkout): a darlingserver that
/// names a device (X86SIM_DEVICE) and hosts its launchd_sim. X86SIM_LIMITS_SCAN=0: none; X86SIM_LIMITS_PROC: another
/// /proc (tests).
pub fn running_devices() -> BTreeMap<String, u32> {
    if std::env::var("X86SIM_LIMITS_SCAN").as_deref() == Ok("0") {
        return BTreeMap::new();
    }
    running_devices_in(Path::new(&env_set("X86SIM_LIMITS_PROC").unwrap_or_else(|| "/proc".into())))
}

pub fn running_devices_in(proc: &Path) -> BTreeMap<String, u32> {
    let mut comm: HashMap<u32, String> = HashMap::new();
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for e in std::fs::read_dir(proc).into_iter().flatten().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let (Ok(c), Ok(st)) = (std::fs::read_to_string(e.path().join("comm")), std::fs::read_to_string(e.path().join("stat"))) else { continue };
        let Some(ppid) = st.rsplit_once(')').and_then(|r| r.1.split_whitespace().nth(1)?.parse().ok()) else { continue };
        comm.insert(pid, c.trim().to_string());
        children.entry(ppid).or_default().push(pid);
    }
    let hosts_phone = |pid: u32| {
        let mut work = children.get(&pid).cloned().unwrap_or_default();
        while let Some(p) = work.pop() {
            if comm[&p] == "launchd_sim" {
                return true;
            }
            work.extend(children.get(&p).into_iter().flatten());
        }
        false
    };
    let device_of = |pid: u32| {
        let env = std::fs::read(proc.join(pid.to_string()).join("environ")).ok()?;
        let v = env.split(|b| *b == 0).find_map(|kv| kv.strip_prefix(b"X86SIM_DEVICE=")).filter(|v| !v.is_empty())?;
        Some(realpath(Path::new(&*String::from_utf8_lossy(v))).display().to_string())
    };
    comm.iter().filter(|(pid, c)| *c == "darlingserver" && hosts_phone(**pid)).filter_map(|(pid, _)| Some((device_of(*pid)?, *pid))).collect()
}

/// A boot let through and still starting: owned by `pid` (the same process: `start`), until `ttl` s after `t` (0: no
/// TTL)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claim {
    pub pid: i64,
    pub start: i64,
    pub t: f64,
    #[serde(default)]
    pub ttl: f64,
}

impl Claim {
    pub fn valid(&self, now: f64) -> bool {
        (self.ttl == 0.0 || now - self.t <= self.ttl) && proc_start(self.pid) == Some(self.start)
    }

    /// Releases the boot concurrency claim for `device` as soon as the simulator reaches Home,
    /// freeing the startup slot immediately instead of waiting for `CLAIM_TTL_S` / post-boot sleep.
    /// Returns `Ok(true)` if a matching claim was removed, or `Ok(false)` if none existed.
    pub fn release_at_home(device: &Path, owner: Option<i64>) -> Result<bool> {
        let real = realpath(device).display().to_string();
        Self::release_at_home_in(&state_dir(), &real, owner)
    }

    /// Like [`Claim::release_at_home`], operating on an explicit limits state directory (for tests).
    pub fn release_at_home_in(dir: &Path, device: &str, owner: Option<i64>) -> Result<bool> {
        let _l = Lock::take(dir)?;
        let mut claims = read_claims(dir);
        if claims.get(device).is_some_and(|c| owner.is_none_or(|o| o == c.pid)) {
            claims.remove(device);
            write_claims(dir, &claims)?;
            return Ok(true);
        }
        Ok(false)
    }
}

type Claims = BTreeMap<String, Claim>;

fn read_claims(d: &Path) -> Claims {
    std::fs::read(d.join("claims.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn write_claims(d: &Path, c: &Claims) -> Result<()> {
    let p = d.join("claims.json");
    let tmp = d.join("claims.json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(c)?).and_then(|_| std::fs::rename(&tmp, &p)).with_context(|| p.display().to_string())
}

pub fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// The host-wide limits lock (flock, exclusive): held while a gate reads, decides and claims. Let go when dropped.
pub(crate) struct Lock {
    _f: std::fs::File,
}

impl Lock {
    pub(crate) fn take(d: &Path) -> Result<Lock> {
        let f = std::fs::OpenOptions::new().append(true).create(true).open(d.join("lock")).with_context(|| format!("{}/lock", d.display()))?;
        // SAFETY: a valid open descriptor (EINTR: try again)
        while unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
            let e = std::io::Error::last_os_error();
            anyhow::ensure!(e.kind() == std::io::ErrorKind::Interrupted, "{}/lock: {e}", d.display());
        }
        Ok(Lock { _f: f })
    }
}

/// What counts now: the running devices, the live claims, and the counted devices (each once, sorted): those two and
/// the devices a holder keeps a slot for while they are off (crate::queue)
fn usage(lim: &Limits, claims: Claims, q: &Queue) -> (BTreeMap<String, u32>, Claims, Vec<String>) {
    let run = running_devices();
    let t = now();
    let live: Claims = claims.into_iter().filter(|(_, c)| c.valid(t)).collect();
    let kept = q.holds.iter().filter(|(d, h)| h.slot(t) && Path::new(d).exists()).map(|(d, _)| d);
    let devs: BTreeSet<&String> = run.keys().chain(live.keys()).chain(kept).collect();
    let counted = devs.into_iter().filter(|x| lim.count_watches || !is_watch(x)).cloned().collect();
    (run, live, counted)
}

pub fn mem_available_mb() -> f64 {
    let s = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    s.lines().find_map(|l| l.strip_prefix("MemAvailable:")?.split_whitespace().next()?.parse::<f64>().ok()).map_or(0.0, |k| k / 1024.0)
}

fn mem_avail() -> f64 {
    env_set("X86SIM_LIMITS_MEMAVAIL_MB").and_then(|v| v.parse().ok()).unwrap_or_else(mem_available_mb)
}

pub fn load1() -> f64 {
    if let Some(v) = env_set("X86SIM_LIMITS_LOAD") {
        return v.parse().unwrap_or(0.0);
    }
    let mut l = [0f64; 3];
    // SAFETY: l holds 3 values
    unsafe { libc::getloadavg(l.as_mut_ptr(), 3) };
    l[0]
}

fn basename(x: &str) -> String {
    Path::new(x).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()
}

fn short(x: &str) -> String {
    basename(x).replace("device-a64-", "")
}

/// Why `need` more counted devices may not boot now beside `others` (empty: they may), and whether stopping a device
/// would help (the device count or memory is short, not only the load)
fn reasons_for(lim: &Limits, need: u64, others: &[String]) -> (Vec<String>, bool) {
    let mut why = vec![];
    if lim.max_devices > 0 && need > 0 && others.len() as u64 + need > lim.max_devices {
        let names: Vec<String> = others.iter().map(|x| short(x)).collect();
        why.push(format!("{} of {} devices running (X86SIM_MAX_DEVICES): {}", others.len(), lim.max_devices, names.join(", ")));
    }
    let avail = mem_avail();
    if lim.min_free_mb > 0.0 && avail < lim.min_free_mb {
        why.push(format!("{:.1} GB of memory available, a boot needs {:.1} GB free (X86SIM_MIN_FREE_MEM)", avail / 1024.0, lim.min_free_mb / 1024.0));
    }
    let room = !why.is_empty();
    let l1 = load1();
    if lim.max_load > 0.0 && l1 >= lim.max_load {
        why.push(format!("load {l1:.1}, a boot needs it under {:.1} (X86SIM_MAX_LOAD={}, {} CPUs)", lim.max_load, lim.raw("X86SIM_MAX_LOAD"), lim.nproc));
    }
    (why, room)
}

/// A boot's question to the gate
pub struct Ask<'a> {
    /// the devices to boot (real paths), together or not at all (a phone with its watch)
    pub devices: &'a [String],
    /// with `claim`: who owns the slots claimed for them when they may boot, for `ttl` seconds too when not 0
    pub owner: i64,
    pub ttl: f64,
    pub claim: bool,
    pub who: &'a Who,
    /// its place in the queue while it is refused (none: it asks once and does not wait)
    pub ticket: Option<&'a str>,
}

/// The gate's answer
#[derive(Debug, Default)]
pub struct Gate {
    /// why not (empty: the devices may boot)
    pub why: Vec<String>,
    /// a device whose room this boot was given (parked, or a pool's free member): the asker stops it
    pub reclaim: Option<String>,
    /// its waiter was told to give up
    pub cancelled: bool,
}

/// A device of this checkout (one this process can stop)
fn ours(device: &str) -> bool {
    Path::new(device).starts_with(realpath(&repo_root().join("var")))
}

/// One attempt. A device that runs, was let through already or is held has its slot; the others need room, after
/// those ahead in the queue (crate::queue). Refused with a ticket, the asker waits in the queue, and when it is the
/// next and a device's room may go to a waiter, that device is named for it to stop.
pub fn try_gate(a: &Ask) -> Result<Gate> {
    let mut g = Gate::default();
    if std::env::var("X86SIM_LIMITS").as_deref() == Ok("0") {
        return Ok(g);
    }
    let lim = limits();
    let d = state_dir();
    let _l = Lock::take(&d)?;
    let mut q = Queue::read(&d);
    let was = serde_json::to_string(&q)?;
    let (run, mut live, counted) = usage(&lim, read_claims(&d), &q);
    let t = now();
    // a device that runs or was let through already (the launcher's gate before its boot) holds its slot
    let new: Vec<&String> = a.devices.iter().filter(|x| !run.contains_key(*x) && !live.contains_key(*x) && !q.holds.get(*x).is_some_and(|h| h.slot(t))).collect();
    let me = Waiter { who: a.who.clone(), devices: a.devices.to_vec(), t, seen: t, ..Default::default() };
    let ticket = a.ticket.unwrap_or("");
    if q.waiters.get(ticket).is_some_and(|w| w.cancelled) {
        q.waiters.remove(ticket);
        g.cancelled = true;
        g.why.push("taken out of the queue".into());
    } else if !new.is_empty() || a.devices.is_empty() {
        let counts = |x: &String| lim.count_watches || !is_watch(x);
        let need = if a.devices.is_empty() { 1 } else { new.iter().filter(|x| counts(x)).count() as u64 };
        let others: Vec<String> = counted.iter().filter(|x| !a.devices.contains(x)).cloned().collect();
        let (why, room) = reasons_for(&lim, need, &others);
        g.why = why;
        // those ahead in the queue: the room is theirs first
        let slots = |w: &Waiter| w.devices.iter().filter(|x| counts(x) && !counted.contains(x)).count() as u64;
        let ahead: u64 = q.ahead("", &counted, ticket, &me).iter().map(|w| slots(w)).sum();
        if g.why.is_empty() && lim.max_devices > 0 && need > 0 && ahead > 0 && others.len() as u64 + ahead + need > lim.max_devices {
            g.why.push(format!("{ahead} waiting ahead for a device slot (x86sim limits)"));
        } else if room && ahead == 0 && a.ticket.is_some() && a.who.may_reclaim() {
            // the next in line: a free pool member's room first, then the device parked the longest
            let since = |h: &Hold| (!(h.who.holder.starts_with("pool:") && h.who.pid.is_none()), h.parked.unwrap_or(h.expires));
            let give = q.holds.iter().filter(|(x, h)| run.contains_key(*x) && ours(x) && !a.devices.contains(x) && h.yields(t));
            g.reclaim = give.min_by(|x, y| since(x.1).partial_cmp(&since(y.1)).unwrap_or(std::cmp::Ordering::Equal)).map(|(x, _)| x.clone());
            if let Some(x) = &g.reclaim {
                q.holds.remove(x);
            }
        }
    }
    if a.claim || a.ticket.is_some() {
        match (g.why.is_empty(), a.ticket) {
            (true, _) => {
                q.waiters.remove(ticket);
            }
            (false, Some(k)) if !g.cancelled => q.waiters.entry(k.into()).or_insert(me).seen = t,
            _ => {}
        }
    }
    if a.claim {
        if let (true, Some(start)) = (g.why.is_empty(), proc_start(a.owner)) {
            // (one let through already is taken over: the boot's own gate after the launcher's)
            for x in a.devices {
                live.insert(x.clone(), Claim { pid: a.owner, start, t, ttl: a.ttl });
            }
        }
        // (ended claims go)
        write_claims(&d, &live)?;
    }
    if serde_json::to_string(&q)? != was {
        q.write(&d)?;
    }
    Ok(g)
}

/// how long a boot waits for the device it was given the room of to stop, whatever its own wait
const RECLAIM_WAIT_S: f64 = 120.0;

/// Gates `devices` (real paths, together), waiting in the queue for up to `wait_s` while at a limit and looking again
/// every 2 s; `say` hears each new reason it waits for. A device whose room it is given (crate::queue) is stopped
/// here. The reasons they may not boot (empty: they may; their slots are claimed for `owner`).
pub fn gate_wait(devices: &[String], owner: i64, ttl: f64, wait_s: f64, who: &Who, say: Option<&dyn Fn(&str)>) -> Result<Vec<String>> {
    let t0 = std::time::Instant::now();
    let ticket = crate::queue::Ticket::new();
    let name = devices.first().map(|x| basename(x)).unwrap_or_default();
    let (mut last, mut until) = (None, wait_s);
    loop {
        let g = try_gate(&Ask { devices, owner, ttl, claim: true, who, ticket: Some(&ticket.0) })?;
        if let Some(x) = &g.reclaim {
            let m = format!("x86sim: making room for {name}: stopping {} (parked)", short(x));
            tracing::info!(component = "limits", "{m}");
            if let Some(say) = say {
                say(&m);
            }
            // (X86SIM_LIMITS_STOP: a command that stops the device instead, for tests)
            let r = match env_set("X86SIM_LIMITS_STOP") {
                Some(c) => Command::new("sh").args(["-c", &c, "sh", x]).status().map(|_| ()).map_err(Into::into),
                None => crate::sim::stop(Path::new(x)),
            };
            if let Err(e) = r {
                tracing::warn!(component = "limits", "stopping {}: {e:#}", short(x));
            }
            until = until.max(t0.elapsed().as_secs_f64() + RECLAIM_WAIT_S);
            continue;
        }
        let left = until - t0.elapsed().as_secs_f64();
        if g.why.is_empty() || g.cancelled || left <= 0.0 {
            return Ok(g.why);
        }
        crate::cancel::check()?;
        if let Some(say) = say.filter(|_| last.as_ref() != Some(&g.why)) {
            say(&format!("x86sim: waiting to boot {name}: {}", g.why.join("; ")));
        }
        last = Some(g.why);
        std::thread::sleep(crate::safe_duration_secs(left.max(0.1), 0.5, 2.0));
    }
}

/// Drops the claim of `device` (a boot that gave up before its container started, or reached Home);
/// only `owner`'s when given.
pub fn release(device: &str, owner: Option<i64>) -> Result<()> {
    let _ = Claim::release_at_home_in(&state_dir(), device, owner)?;
    Ok(())
}

/// Active swap devices from /proc/swaps: (name, is zram)
pub fn swaps() -> Vec<(String, bool)> {
    let s = std::fs::read_to_string("/proc/swaps").unwrap_or_default();
    s.lines().skip(1).filter_map(|l| l.split_whitespace().next()).map(|n| (n.to_string(), n.starts_with("/dev/zram"))).collect()
}

/// (devices may swap, why) for X86SIM_DEVICE_SWAP auto|on|off (the boot's scope decides the same way)
pub fn device_swap(setting: &str) -> (bool, String) {
    match setting.trim().to_lowercase().as_str() {
        "on" | "yes" | "1" | "true" => return (true, "on".into()),
        "off" | "no" | "0" | "false" => return (false, "off".into()),
        _ => {}
    }
    let sw = swaps();
    let disk: Vec<&str> = sw.iter().filter(|s| !s.1).map(|s| s.0.as_str()).collect();
    match (sw.is_empty(), disk.is_empty()) {
        (true, _) => (false, "auto: no swap".into()),
        (false, false) => (false, format!("auto: disk swap {} active (zram only lets devices swap)", disk.join(", "))),
        (false, true) => (true, "auto: zram only".into()),
    }
}

/// `x86sim limits --json`: the host-wide limits and their use
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct Status {
    pub schema: crate::json::Schema<1>,
    pub limits: StatusLimits,
    pub usage: Usage,
    /// a device may start now
    pub can_boot: bool,
    /// why not
    pub reasons: Vec<String>,
    /// the devices someone holds (crate::queue): an agent's session, the hub, a pool
    pub held: Vec<crate::queue::Held>,
    /// boots and pool takes waiting for room, in the order they get it
    pub waiting: Vec<crate::queue::Waiting>,
}

/// `x86sim limits check|gate --json`: may the device start
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct Verdict {
    pub schema: crate::json::Schema<1>,
    pub ok: bool,
    /// why not
    pub reasons: Vec<String>,
}

/// `x86sim limits device NAME --json`: a device's own caps (empty: the host-wide default)
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct DeviceLimits {
    pub schema: crate::json::Schema<1>,
    pub phone: String,
    /// mem_max, cpu_quota, cpu_weight, io_max, io_iops
    pub limits: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct StatusLimits {
    pub max_devices: u64,
    pub count_watches: bool,
    pub min_free_mb: i64,
    pub max_load: f64,
    pub total_mem_max: String,
    pub device_swap: bool,
    pub device_swap_why: String,
    pub settings: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct Usage {
    pub devices: usize,
    pub running: Vec<String>,
    pub starting: Vec<String>,
    pub watches: Vec<String>,
    pub mem_available_mb: i64,
    pub load1: f64,
    pub nproc: usize,
    /// x86sim.slice's MemoryCurrent / MemoryMax (bytes), from systemd
    pub slice: Slice,
}

#[derive(Debug, Clone, Default, Serialize, schemars::JsonSchema)]
pub struct Slice {
    pub memory_current: Option<u64>,
    pub memory_max: Option<u64>,
}

fn slice_status() -> Slice {
    let out = crate::devlife::output_within(Command::new("systemctl").args(["--user", "show", "x86sim.slice", "-p", "MemoryCurrent", "-p", "MemoryMax"]), std::time::Duration::from_secs(5));
    let text = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    let num = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix('=')?.parse().ok());
    Slice { memory_current: num("MemoryCurrent"), memory_max: num("MemoryMax") }
}

fn round(x: f64, digits: i32) -> f64 {
    let m = 10f64.powi(digits);
    (x * m).round() / m
}

/// Devices' short names, sorted
fn names<'a>(it: impl Iterator<Item = &'a String>) -> Vec<String> {
    let mut v: Vec<String> = it.map(|x| short(x)).collect();
    v.sort();
    v
}

/// The limits and what is in use (`x86sim limits status`)
pub fn status_now() -> Result<Status> {
    let lim = limits();
    let d = state_dir();
    let (q, (run, live, counted)) = {
        let _l = Lock::take(&d)?;
        let q = Queue::read(&d);
        let u = usage(&lim, read_claims(&d), &q);
        (q, u)
    };
    let (held, waiting) = crate::queue::view(&q, &run, &counted);
    let all: BTreeSet<&String> = run.keys().chain(live.keys()).collect();
    let (swap, swap_why) = device_swap(lim.raw("X86SIM_DEVICE_SWAP"));
    let mut reasons = reasons_for(&lim, 1, &counted).0;
    let ahead = waiting.iter().filter(|w| w.pool.is_empty()).count();
    if reasons.is_empty() && lim.max_devices > 0 && ahead > 0 && (counted.len() + ahead) as u64 >= lim.max_devices {
        reasons.push(format!("{ahead} waiting ahead for a device slot"));
    }
    Ok(Status {
        schema: Default::default(),
        limits: StatusLimits {
            max_devices: lim.max_devices,
            count_watches: lim.count_watches,
            min_free_mb: lim.min_free_mb.round() as i64,
            max_load: round(lim.max_load, 1),
            total_mem_max: lim.total_mem_max.clone(),
            device_swap: swap,
            device_swap_why: swap_why,
            settings: lim.raw.clone(),
        },
        usage: Usage {
            devices: counted.len(),
            running: names(run.keys()),
            starting: names(live.keys().filter(|x| !run.contains_key(*x))),
            watches: names(all.into_iter().filter(|x| is_watch(x))),
            mem_available_mb: mem_avail().round() as i64,
            load1: round(load1(), 2),
            nproc: lim.nproc,
            slice: slice_status(),
        },
        can_boot: reasons.is_empty(),
        reasons,
        held,
        waiting,
    })
}

impl std::fmt::Display for Status {
    /// `x86sim limits status`'s text
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let (l, u) = (&self.limits, &self.usage);
        let or = |v: String, none: &str| if v.is_empty() || v == "0" { none.to_string() } else { v };
        let starting = if u.starting.is_empty() { String::new() } else { format!(" ({} starting)", u.starting.join(", ")) };
        writeln!(f, "devices    {} running{starting} / {}{}", u.devices, or(l.max_devices.to_string(), "no limit"), if l.count_watches { "" } else { " (watches not counted)" })?;
        if !u.running.is_empty() {
            writeln!(f, "           {}", u.running.join(", "))?;
        }
        let floor = if l.min_free_mb > 0 { format!("{:.1} GB", l.min_free_mb as f64 / 1024.0) } else { "no floor".into() };
        writeln!(f, "memory     {:.1} GB available / boot needs {floor}", u.mem_available_mb as f64 / 1024.0)?;
        writeln!(f, "load       {:.1} / boot needs under {} ({} CPUs)", u.load1, or(l.max_load.to_string(), "no limit"), u.nproc)?;
        let cur = u.slice.memory_current.filter(|c| *c > 0).map_or("-".into(), |c| format!("{:.1} GB", c as f64 / (1u64 << 30) as f64));
        writeln!(f, "all devs   {cur} used / {} (x86sim.slice)", or(l.total_mem_max.clone(), "no cap"))?;
        writeln!(f, "swap       devices {} (X86SIM_DEVICE_SWAP {})", if l.device_swap { "may swap" } else { "do not swap" }, l.device_swap_why)?;
        writeln!(f, "boot now   {}", if self.can_boot { "yes".into() } else { format!("no: {}", self.reasons.join("; ")) })?;
        for h in &self.held {
            let lease = h.expires_in_ms.filter(|_| h.state == "held").map(|ms| format!(", lease {} min", (ms / 60000).max(0))).unwrap_or_default();
            let why = if h.parked_why.is_empty() { String::new() } else { format!(" ({})", h.parked_why) };
            writeln!(f, "{:<10} {:<20} {}{why} by {} [{} {}]{lease}", if h.running { "held" } else { "held, off" }, h.phone, h.state, h.holder, h.group, h.priority)?;
        }
        for w in &self.waiting {
            let what = if w.phones.is_empty() { format!("a device of pool {}", w.pool) } else { w.phones.join(" + ") };
            writeln!(f, "waiting    {}. {what} for {} [{} {}] {} s{}  ({})", w.place, w.holder, w.group, w.priority, w.waited_ms / 1000, if w.front { ", moved to the front" } else { "" }, w.id)?;
        }
        Ok(())
    }
}

/// The per-device limits in the device's launcher.json that the environment does not set (the boot reads them before
/// the configuration: env > device > x86sim.env / limits.env)
pub fn device_vars(device: &Path) -> Vec<(String, String)> {
    let s = launcher_json(device);
    DEVICE_KEYS
        .iter()
        .filter(|(_, var)| std::env::var_os(var).is_none())
        .filter_map(|(field, var)| {
            let v = value_text(s.get(*field)?);
            let v = v.trim();
            (!v.is_empty() && v.chars().all(|c| c.is_alphanumeric() || "%.-_".contains(c))).then(|| (var.to_string(), v.to_string()))
        })
        .collect()
}

/// A launcher.json value as text: a string as it is, a number or true as written, nothing for false / null / ""
fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null | Value::Bool(false) => String::new(),
        Value::Number(n) if n.as_f64() == Some(0.0) => String::new(),
        o => o.to_string(),
    }
}

fn launcher_json(device: &Path) -> serde_json::Map<String, Value> {
    std::fs::read(device.join("launcher.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// A value that is safe in a sourced sh file and in systemd properties
pub fn valid_value(v: &str) -> bool {
    v.chars().count() <= 32 && v.chars().all(|c| c.is_ascii_alphanumeric() || "%.-_".contains(c))
}

/// ~/.config/x86sim/limits.env (X86SIM_LIMITS_CONFIG overrides, as cli/lib/config.sh)
pub fn config_path() -> PathBuf {
    if let Some(p) = env_set("X86SIM_LIMITS_CONFIG") {
        return PathBuf::from(p);
    }
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".into()));
    env_set("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".config")).join("x86sim/limits.env")
}

/// KEY -> value ("" removes it) in limits.env; other lines stay. Answers the file.
pub fn set_config(changes: &BTreeMap<String, String>) -> Result<PathBuf> {
    for (k, v) in changes {
        anyhow::ensure!(settable(k), "{k} is not a limits setting");
        anyhow::ensure!(valid_value(v), "{k}={v:?} is not a size, number or percentage");
    }
    let p = config_path();
    let _guard = crate::devlife::flock_exclusive(&p.with_extension("env.lock")).with_context(|| p.display().to_string())?;
    let old = std::fs::read_to_string(&p).unwrap_or_default();
    let mut lines: Vec<String> = old.lines().filter(|l| !changes.contains_key(l.split('=').next().unwrap_or("").trim())).map(String::from).collect();
    if lines.is_empty() {
        lines.push("# x86Sim host-wide resource limits (docs/LIMITS.md); x86sim.env and the environment override them".into());
    }
    lines.extend(changes.iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| format!("{k}={v}")));
    crate::devlife::atomic_write(&p, (lines.join("\n") + "\n").as_bytes()).with_context(|| p.display().to_string())?;
    Ok(p)
}

/// The settings in limits.env (only the GLOBAL names)
pub fn load_config() -> BTreeMap<String, String> {
    let text = std::fs::read_to_string(config_path()).unwrap_or_default();
    text.lines().filter_map(|l| l.trim().split_once('=')).filter(|(k, _)| GLOBAL.iter().any(|g| g.0 == *k)).map(|(k, v)| (k.to_string(), v.trim().trim_matches(['"', '\'']).to_string())).collect()
}

/// Sets (Some) or removes (None) GLOBAL settings in limits.env (the hub's Settings)
pub fn save_config(changes: &BTreeMap<String, Option<String>>) -> Result<()> {
    for k in changes.keys() {
        anyhow::ensure!(GLOBAL.iter().any(|g| g.0 == k), "{k} is not a limits setting");
    }
    set_config(&changes.iter().map(|(k, v)| (k.clone(), v.clone().unwrap_or_default())).collect())?;
    Ok(())
}

/// A device's own caps in its launcher.json (field -> value, "" = the host-wide default), changed by `changes`
/// first; all of them, in DEVICE_KEYS order
pub fn device_settings(device: &Path, changes: &BTreeMap<String, String>) -> Result<Vec<(String, String)>> {
    for (k, v) in changes {
        anyhow::ensure!(DEVICE_KEYS.iter().any(|f| f.0 == k), "{k} is not a device limit ({})", DEVICE_KEYS.map(|f| f.0).join(", "));
        anyhow::ensure!(valid_value(v), "{k}={v:?} is not a size, number or percentage");
    }
    let _guard = if !changes.is_empty() {
        anyhow::ensure!(device.is_dir(), "no device {}", device.display());
        Some(crate::devlife::flock_exclusive(&device.join("launcher.json.lock")).with_context(|| device.display().to_string())?)
    } else {
        None
    };
    let mut s = launcher_json(device);
    for (k, v) in changes {
        s.insert(k.clone(), Value::String(v.clone()));
    }
    if !changes.is_empty() {
        let p = device.join("launcher.json");
        crate::devlife::atomic_write(&p, serde_json::to_string_pretty(&s)?.as_bytes()).with_context(|| p.display().to_string())?;
    }
    Ok(DEVICE_KEYS.iter().map(|(f, _)| (f.to_string(), s.get(*f).map(value_text).unwrap_or_default())).collect())
}

/// A device dir, folder name (device-a64-x) or name (x) -> its real path
pub fn device_of(arg: &str) -> PathBuf {
    if arg.contains('/') {
        return realpath(Path::new(arg));
    }
    let folder = if arg.starts_with("device-a64") { arg.to_string() } else { format!("device-a64-{arg}") };
    realpath(&repo_root().join("var").join(folder))
}

// ---- for the launcher, hub, MCP and pool ----

/// Claims a slot for each of `devices` to boot together (owned by this process for CLAIM_TTL_S), waiting in the
/// queue as `who` for up to `wait_s`. Err at a limit: "host limit reached: <reasons>" (exit status EXIT_LIMIT).
pub fn gate(devices: &[&Path], wait_s: u64, who: &Who) -> Result<()> {
    let d: Vec<String> = devices.iter().map(|d| realpath(d).display().to_string()).collect();
    verdict(gate_wait(&d, std::process::id() as i64, (CLAIM_TTL_S + wait_s) as f64, wait_s as f64, who, None)?)
}

/// Would `device` (None: any device) be let through now? Claims nothing. Err with the reasons when not.
pub fn check(device: Option<&Path>) -> Result<()> {
    let d: Vec<String> = device.map(|d| realpath(d).display().to_string()).into_iter().collect();
    verdict(try_gate(&Ask { devices: &d, owner: 0, ttl: 0.0, claim: false, who: &Who::me("cli"), ticket: None })?.why)
}

fn verdict(why: Vec<String>) -> Result<()> {
    if why.is_empty() {
        Ok(())
    } else {
        Err(fail(EXIT_LIMIT, format!("host limit reached: {}", why.join("; "))))
    }
}

/// The limits and what is in use, as JSON
pub fn status() -> Result<Value> {
    Ok(serde_json::to_value(status_now()?)?)
}

/// (free memory a boot needs in MB, devices that may still start: None = no device limit) from `status`
pub fn headroom(st: &Value) -> (f64, Option<usize>) {
    let l = &st["limits"];
    let max = l["max_devices"].as_u64().unwrap_or(0) as usize;
    let used = st["usage"]["devices"].as_u64().unwrap_or(0) as usize;
    (l["min_free_mb"].as_f64().unwrap_or(0.0), (max > 0).then(|| max.saturating_sub(used)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values() {
        assert!(valid_value("5G") && valid_value("400%") && valid_value("2x") && valid_value("1.5x") && valid_value(""));
        assert!(!valid_value("5G; rm -rf /") && !valid_value("$(id)") && !valid_value("a b"));
    }

    #[test]
    fn sizes_and_loads() {
        assert_eq!(size_mb("5G"), Some(5120.0));
        assert_eq!(size_mb("512mb"), Some(512.0));
        assert_eq!(size_mb("2048"), Some(2048.0));
        assert_eq!(size_mb(""), Some(0.0));
        assert_eq!(size_mb("lots"), None);
        assert_eq!(load_max("2x", 16), Some(32.0));
        assert_eq!(load_max("1.5x", 8), Some(12.0));
        assert_eq!(load_max("24", 16), Some(24.0));
        assert_eq!(load_max("0", 16), Some(0.0));
        assert_eq!(load_max("high", 16), None);
    }

    #[test]
    fn limits_parse() {
        let c: HashMap<String, String> = [("X86SIM_MAX_DEVICES", "junk"), ("X86SIM_COUNT_WATCHES", "off"), ("X86SIM_MIN_FREE_MEM", "lots")].map(|(k, v)| (k.into(), v.into())).into();
        let l = limits_from(&c);
        assert_eq!((l.max_devices, l.count_watches, l.min_free_mb), (0, false, 0.0));
        assert_eq!(l.raw("X86SIM_MAX_LOAD"), "2x");
    }

    #[test]
    fn claims() {
        let me = std::process::id() as i64;
        let start = proc_start(me).unwrap();
        let c = |ttl: f64, t: f64| Claim { pid: me, start, t, ttl };
        assert!(c(0.0, 0.0).valid(now()));
        assert!(c(30.0, now() - 10.0).valid(now()));
        assert!(!c(30.0, now() - 40.0).valid(now()));
        assert!(!Claim { start: start + 1, ..c(0.0, 0.0) }.valid(now()), "a reused pid is not the owner");
        // a claims file as older tools wrote it: ttl an integer or missing
        let old: Claims = serde_json::from_str(r#"{"/v/a": {"pid": 1, "start": 2, "t": 3.5, "ttl": 0}, "/v/b": {"pid": 1, "start": 2, "t": 3}}"#).unwrap();
        assert_eq!(old.len(), 2);
    }

    #[test]
    fn claim_release_at_home_frees_slot_immediately_and_checks_owner() {
        let dir = std::env::temp_dir().join(format!("x86sim-limits-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let me = std::process::id() as i64;
        let start = proc_start(me).unwrap();
        let mut claims = Claims::new();
        claims.insert("/var/dev-a".into(), Claim { pid: me, start, t: now(), ttl: 120.0 });
        claims.insert("/var/dev-b".into(), Claim { pid: me + 9999, start, t: now(), ttl: 120.0 });
        write_claims(&dir, &claims).unwrap();

        // Wrong owner must not release another boot's claim.
        assert!(!Claim::release_at_home_in(&dir, "/var/dev-b", Some(me)).unwrap());
        assert!(read_claims(&dir).contains_key("/var/dev-b"));

        // Matching owner releases immediately on Home.
        assert!(Claim::release_at_home_in(&dir, "/var/dev-a", Some(me)).unwrap());
        assert!(!read_claims(&dir).contains_key("/var/dev-a"));

        // Idempotent second call returns false.
        assert!(!Claim::release_at_home_in(&dir, "/var/dev-a", Some(me)).unwrap());

        // Owner=None releases unconditionally.
        assert!(Claim::release_at_home_in(&dir, "/var/dev-b", None).unwrap());
        assert!(read_claims(&dir).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_counts_phones_only() {
        let base = std::env::temp_dir().join(format!("x86sim-limits-proc-{}", std::process::id()));
        let p = |pid: u32, ppid: u32, comm: &str, env: &str| {
            let d = base.join(pid.to_string());
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("comm"), format!("{comm}\n")).unwrap();
            std::fs::write(d.join("stat"), format!("{pid} ({comm}) S {ppid} 0 0\n")).unwrap();
            std::fs::write(d.join("environ"), env).unwrap();
        };
        // a phone: darlingserver -> launchd -> launchd_sim; a prefix that names a device but hosts no launchd_sim;
        // an AOT builder that names none
        p(10, 1, "darlingserver", "X86SIM_DEVICE=/v/device-a64-phone\0");
        p(11, 10, "launchd", "");
        p(12, 11, "launchd_sim", "");
        p(20, 1, "darlingserver", "X86SIM_DEVICE=/v/device-a64\0");
        p(21, 20, "launchd", "");
        p(22, 21, "shellspawn", "");
        p(30, 1, "darlingserver", "");
        p(31, 30, "launchd_sim", "");
        let r = running_devices_in(&base);
        assert_eq!(r.into_iter().collect::<Vec<_>>(), vec![("/v/device-a64-phone".to_string(), 10)]);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn config_roundtrip() {
        let dir = std::env::temp_dir().join(format!("x86sim-limits-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("limits.env");
        std::fs::write(&p, "# mine\nX86SIM_MAX_DEVICES=2\nOTHER=1\n").unwrap();
        // SAFETY: this test alone sets this variable
        unsafe { std::env::set_var("X86SIM_LIMITS_CONFIG", &p) };
        assert_eq!(load_config().get("X86SIM_MAX_DEVICES").map(String::as_str), Some("2"));
        let mut c = BTreeMap::from([("X86SIM_MAX_DEVICES".to_string(), Some("3".to_string())), ("X86SIM_MIN_FREE_MEM".to_string(), Some("5G".to_string()))]);
        save_config(&c).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("# mine") && text.contains("OTHER=1") && text.contains("X86SIM_MAX_DEVICES=3") && !text.contains("X86SIM_MAX_DEVICES=2"));
        c = BTreeMap::from([("X86SIM_MIN_FREE_MEM".to_string(), None)]);
        save_config(&c).unwrap();
        assert!(!std::fs::read_to_string(&p).unwrap().contains("MIN_FREE"));
        assert!(save_config(&BTreeMap::from([("X86SIM_MAX_LOAD".to_string(), Some("1; id".to_string()))])).is_err());
        assert!(save_config(&BTreeMap::from([("PATH".to_string(), Some("x".to_string()))])).is_err());
        assert!(set_config(&BTreeMap::from([("X86SIM_IO_IOPS".into(), "300".into())])).is_ok(), "the CLI also sets the per-device defaults");
        unsafe { std::env::remove_var("X86SIM_LIMITS_CONFIG") };
        let _ = std::fs::remove_dir_all(&dir);
    }
}
