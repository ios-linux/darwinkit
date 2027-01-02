//! Boots and stops a phone (`x86sim ctl boot`; the launcher, hub, MCP and pool start it through crate::instance).
//!
//! A boot runs every process of the phone under libarm64jit in a Darling prefix of its own (A64_DPREFIX, default
//! $X86SIM_SCRATCH/a64prefix<sfx>: only that container is shut down and restarted), with its device dir (A64_DEVICE),
//! state dir (A64_STATE, default var/run-a64<sfx>) and frame ring. It is one process, named `x86sim-boot`, that
//!   1. gates on the host limits (crate::limits; a slot claimed for this device, owned by this process),
//!   2. starts the GPU helper (mtlvk.rs) and writes the device (jobs.rs -> crate::mksimdevice) and prefix (prep.rs),
//!   3. stops the device's last container (container.rs) and starts its host services (`x86sim ctl simaudio`,
//!      `jetsam`, `mdnsresponder`, `fmrelay`: crate::services),
//!   4. starts the container in a systemd scope with IO / CPU / memory caps (`x86sim ctl boot inner`),
//!   5. keeps watching the phone: its GPU helper, the AOT image check, the page-cache records, the boot watchdog
//!      (crate::bootwatch). SECS (default 90) seconds in, it prints a summary; without A64_KEEP=1 it then stops the
//!      phone, else it lives on until its watches end (the GPU helper's: with the container).
//!
//! The boot outlives whoever started it (the launcher spawns it with setsid); a stop or a new boot of the device ends
//! it. The container's processes never are its children (proc::spawn_detached).
//!
//! Its knobs are environment variables (as the launcher and the scripts pass them): A64_KEEP, SECS, A64_JOBS
//! (min|slim|std|full), X86SIM_METAL (0|1|backboardd|all, default all), MTLVK_DEVICE_ID / MTLVK_DEVICE, A64_MTLVK_SOCKET
//! (share a running helper), A64_MTLVK_WAIT (a paired partner's state dir: wait for its helper), A64_ENV (extra K=V for
//! launchd_sim), A64_RUNTIME, A64_DROP, A64_PARK, A64_SLIM, A64_KEEP_WIDGETS, A64_CLONE_FROM, A64_GATE_ONLY,
//! X86SIM_LIMITS(_WAIT), A64_PREFETCH, A64_BOOTWATCH, A64_MTLVK_WATCH, A64_PREFIX_HEAL, A64_HOST_DAEMONS, X86SIM_MDNS,
//! X86SIM_JETSAM, X86SIM_AUDIO, X86SIM_OS_LOG, X86SIM_FM_RELAY, X86SIM_HID, X86SIM_AOT_AUTOUPDATE. Everything else comes
//! from cli/lib/config.sh (environment > x86sim.env > limits.env > defaults) and goes to the container's environment.
pub mod container;
pub mod jobs;
pub mod mtlvk;
pub mod overlay;
pub mod prep;
pub mod proc;

use crate::exit::fail;
use anyhow::{Context, Result};
use proc::{same_path, spawn_detached, Proc};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, info, warn};

/// The process name of a boot (comm), as the launcher, erase / clone and the GPU helpers' stops find it
pub const COMM: &str = "x86sim-boot";
const DV: &str = "/Volumes/SystemRoot";

/// A boot running on this host and its device (A64_DEVICE: a boot re-execs itself with it, resolved)
pub struct BootProc {
    pub pid: u32,
    pub device: PathBuf,
}

pub fn boots() -> Vec<BootProc> {
    Proc::all().filter(|p| p.comm() == COMM).filter_map(|p| Some(BootProc { device: PathBuf::from(p.var("A64_DEVICE")?), pid: p.0 })).collect()
}

/// A boot of `dev` runs (starting, or watching its phone)
pub fn booting(dev: &Path) -> bool {
    boots().iter().any(|b| same_path(&b.device, dev))
}

/// cli/lib/config.sh's settings: `all` as the shell sees them (x86sim.env's plain assignments too), `env` what it
/// exports (the environment of the boot's programs and of the container)
struct Cfg {
    all: HashMap<String, String>,
    env: BTreeMap<String, String>,
}

impl Cfg {
    fn load(pre: &[(String, String)]) -> Result<Cfg> {
        let c = crate::config::source(None, pre)?;
        Ok(Cfg { all: c.all, env: c.env.into_iter().collect() })
    }

    /// A setting ("" when unset)
    fn var(&self, k: &str) -> String {
        self.all.get(k).cloned().unwrap_or_default()
    }

    fn is_set(&self, k: &str) -> bool {
        self.all.contains_key(k)
    }

    /// A setting, or `default` when unset or empty (sh's ${K:-default})
    fn or(&self, k: &str, default: &str) -> String {
        Some(self.var(k)).filter(|v| !v.is_empty()).unwrap_or_else(|| default.into())
    }

    /// Exports `k` to every program the boot starts from here on
    fn set(&mut self, k: &str, v: impl Into<String>) {
        let v = v.into();
        self.all.insert(k.into(), v.clone());
        self.env.insert(k.into(), v);
    }

    fn cmd(&self, prog: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut c = Command::new(prog);
        c.env_clear().envs(&self.env).stdin(Stdio::null());
        c
    }

    fn pairs(&self) -> Vec<(String, String)> {
        self.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }
}

/// The phone's dirs: device, state dir, Darling prefix, as the launcher names them (instance.rs: device-a64<sfx> ->
/// var/run-a64<sfx>, a64prefix<sfx>; another dir name <n>: -<n>). These defaulted to device-a64's, so a script booting
/// another device by A64_DEVICE alone wrote into the user's phone (2026-11-19). The state dir is resolved: a worktree
/// reaches var/ through a link, and the GPU helper's socket in it got longer than a Darwin socket path (104 bytes with
/// /Volumes/SystemRoot in front): metalhostd's connect was cut short and no process had a Metal device.
struct Dirs {
    root: PathBuf,
    dev: PathBuf,
    st: PathBuf,
    prefix: PathBuf,
}

fn sfx(dev: &Path) -> String {
    let name = dev.file_name().unwrap_or_default().to_string_lossy().into_owned();
    name.strip_prefix("device-a64").map(str::to_string).unwrap_or_else(|| format!("-{name}"))
}

fn state_of(root: &Path, dev: &Path) -> PathBuf {
    proc::realpath(&std::env::var_os("A64_STATE").map(PathBuf::from).unwrap_or_else(|| root.join(format!("var/run-a64{}", sfx(dev)))))
}

fn dirs(root: &Path, dev: &Path, cfg: &Cfg) -> Dirs {
    let prefix = std::env::var_os("A64_DPREFIX").map(PathBuf::from).unwrap_or_else(|| Path::new(&cfg.var("X86SIM_SCRATCH")).join(format!("a64prefix{}", sfx(dev))));
    Dirs { root: root.into(), dev: dev.into(), st: state_of(root, dev), prefix }
}

fn device_of_env(root: &Path) -> PathBuf {
    proc::realpath(&std::env::var_os("A64_DEVICE").map(PathBuf::from).unwrap_or_else(|| root.join("var/device-a64")))
}

/// Soft open-files limit to the hard one (at most 65536): Darling keeps each thread's darlingserver socket at the top
/// of the soft limit and other descriptors at 1000 and up, so with 1024 a process with a few dozen threads ran out
/// (launchd_sim aborted). darlingserver passes it on to every phone process. A hard limit of 1024 can't be helped here:
/// launchd_sim aborts ~1 s into the boot.
fn raise_nofile() {
    let mut r = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: plain libc calls on a local struct
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut r) != 0 {
            return;
        }
        let want = r.rlim_max.min(65536);
        if r.rlim_cur < want {
            r.rlim_cur = want;
            libc::setrlimit(libc::RLIMIT_NOFILE, &r);
        }
    }
    if r.rlim_max <= 1024 {
        warn!("the open files limit is {} (hard): phones abort at 1024 (raise it: ulimit -Hn / LimitNOFILE)", r.rlim_max);
    }
}

fn sim_env(dev: &Path) -> Vec<String> {
    std::fs::read_to_string(dev.join("sim.env")).unwrap_or_default().lines().map(str::to_string).collect()
}

fn sim_var(lines: &[String], k: &str) -> String {
    lines.iter().find_map(|l| l.strip_prefix(k)?.strip_prefix('=')).unwrap_or("").to_string()
}

/// A host service of the boot (`x86sim ctl <args>`), in a session of its own, its pid in <state>/<name>.pid
fn service(cfg: &Cfg, st: &Path, name: &str, args: &[&std::ffi::OsStr], extra: &[(&str, &str)]) {
    let Some((out, err)) = std::fs::File::create(st.join(format!("{name}.log"))).ok().and_then(|l| Some((l.try_clone().ok()?, l))) else { return };
    let mut c = cfg.cmd(crate::aot::bin());
    c.arg("ctl").args(args).envs(extra.iter().copied()).stdout(out).stderr(err);
    if let Ok(pid) = spawn_detached(&mut c, true, false) {
        debug!(pid, "started {name}");
        let pidname = if name == "mdnsresponder" { "mdns" } else { name };
        let _ = std::fs::write(st.join(format!("{pidname}.pid")), format!("{pid}\n"));
    }
}

/// POSIX single-quote escaping so paths with spaces, quotes, or `$` are safe inside `sh -c`.
fn sh_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Ends the boot's host services (jetsam, mDNS, simaudio, the FoundationModels relay), also any orphaned
/// service whose pidfile a later boot overwrote, and removes stale service sockets so the next boot does not race.
fn stop_services(st: &Path) {
    let mut signaled: Vec<u32> = Vec::new();
    for (pid, socks) in [
        ("jetsam", &[][..]),
        ("mdns", &["mDNSResponder"][..]),
        ("simaudio", &["simaudio.sock", "simaudio-tap.sock"][..]),
        ("fmrelay", &["fmrelay.sock"][..]),
    ] {
        let pf = st.join(format!("{pid}.pid"));
        if let Some(p) = proc::pidfile(&pf).filter(|p| proc::is(*p, "x86sim-ctl")) {
            signaled.push(p);
            // `service()` spawns with `setsid = true`: signal the entire process group so
            // child helpers (`pw-cat`, `parec`, `ssh`) are never orphaned (P2-11 #12).
            proc::kill_group(p, libc::SIGTERM);
        }
        proc::end_pidfile(&pf, "x86sim-ctl");
        for s in socks {
            let _ = std::fs::remove_file(st.join(s));
        }
    }
    let st_mdns = st.join("mDNSResponder");
    let st_audio = st.join("simaudio.sock");
    let st_fm = st.join("fmrelay.sock");
    for p in Proc::all().filter(|p| p.comm() == "x86sim-ctl") {
        let a = p.argv();
        let matches = match a.as_slice() {
            [_, _, tool, sock] if tool == "mdnsresponder" => same_path(Path::new(sock), &st_mdns),
            [_, _, tool, sock] if tool == "simaudio" => same_path(Path::new(sock), &st_audio),
            [_, _, tool, sock, ..] if tool == "fmrelay" => same_path(Path::new(sock), &st_fm),
            [_, _, tool] if tool == "jetsam" => p.var("X86SIM_STATE").is_some_and(|s| same_path(Path::new(&s), st)),
            _ => false,
        };
        if matches {
            proc::kill_group(p.0, libc::SIGTERM);
            proc::kill(p.0, libc::SIGTERM);
            if !signaled.contains(&p.0) {
                signaled.push(p.0);
            }
        }
    }
    // Wait briefly for signalled services to exit (escalating to SIGKILL) so an old fmrelay/simaudio
    // teardown cannot unlink a subsequent boot's freshly bound socket.
    if !signaled.is_empty() {
        let deadline = std::time::Instant::now() + Duration::from_millis(1500);
        while std::time::Instant::now() < deadline {
            signaled.retain(|&p| proc::is(p, "x86sim-ctl"));
            if signaled.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        for p in signaled {
            if proc::is(p, "x86sim-ctl") {
                proc::kill_group(p, libc::SIGKILL);
                proc::kill(p, libc::SIGKILL);
            }
        }
    }
}

/// Removes a device's tmpfs frame ring files (`*.ring` and `*-0..9.ring`) AND their corresponding
/// `/dev/shm` symlinks (preventing dangling `/dev/shm` symlink leaks across boot/stop cycles; P2-11 #25).
pub(crate) fn cleanup_ring_files(ring_host_path: &Path, shm_dir: &Path) {
    let r = ring_host_path.to_string_lossy();
    let _ = std::fs::remove_file(ring_host_path);
    let base = r.strip_suffix(".ring").unwrap_or(&r);
    for i in 0..10 {
        let _ = std::fs::remove_file(format!("{base}-{i}.ring"));
    }
    if let Some(name) = ring_host_path.file_name().and_then(|n| n.to_str()) {
        let _ = std::fs::remove_file(shm_dir.join(name));
        let name_base = name.strip_suffix(".ring").unwrap_or(name);
        for i in 0..10 {
            let _ = std::fs::remove_file(shm_dir.join(format!("{name_base}-{i}.ring")));
        }
    }
}

/// Maps a secondary display ring filename (`x86sim-a64-foo-simfb-0.ring`) back to its primary
/// ring name (`x86sim-a64-foo-simfb.ring`) for active-set matching.
fn canonical_ring_name(file_name: &str) -> Option<String> {
    let stem = file_name.strip_suffix(".ring")?;
    if !stem.starts_with("x86sim-") {
        return None;
    }
    if stem.ends_with("-simfb") {
        return Some(file_name.to_string());
    }
    let (prefix, idx) = stem.rsplit_once('-')?;
    if prefix.ends_with("-simfb") && idx.len() == 1 && idx.bytes().all(|b| b.is_ascii_digit()) {
        return Some(format!("{prefix}.ring"));
    }
    None
}

/// Reclaims orphaned 36–103 MB tmpfs frame rings left in `run_dir` by `SIGKILL`/OOM-crashed
/// simulators and removes dangling `x86sim-*-simfb*.ring` symlinks in `shm_dir` (P2-11 #25).
/// Any ring whose canonical name is in `active_rings` is strictly preserved.
pub(crate) fn sweep_orphaned_rings(run_dir: &Path, shm_dir: &Path, active_rings: &HashSet<String>) -> usize {
    let mut removed = 0usize;
    if let Ok(entries) = std::fs::read_dir(run_dir) {
        for entry in entries.flatten() {
            let fname = entry.file_name().to_string_lossy().into_owned();
            let Some(canon) = canonical_ring_name(&fname) else { continue };
            if active_rings.contains(&canon) {
                continue;
            }
            let p = entry.path();
            if std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_file()) && std::fs::remove_file(&p).is_ok() {
                removed += 1;
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(shm_dir) {
        for entry in entries.flatten() {
            let fname = entry.file_name().to_string_lossy().into_owned();
            let Some(canon) = canonical_ring_name(&fname) else { continue };
            if active_rings.contains(&canon) {
                continue;
            }
            let p = entry.path();
            let is_dangling_link = std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) && !p.exists();
            if is_dangling_link && std::fs::remove_file(&p).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// Collects canonical ring filenames for every currently booting or running simulator on this host,
/// plus `own_ring` (if any), so `sweep_orphaned_rings` never touches a live phone's ring.
fn active_ring_names(own_ring: Option<&Path>) -> HashSet<String> {
    let mut active = HashSet::new();
    let add_dev = |dev: &Path, set: &mut HashSet<String>| {
        if let Some(name) = dev.file_name().and_then(|n| n.to_str()) {
            set.insert(crate::rundir::ring_name(name));
        }
        let ring = sim_var(&sim_env(dev), "SIMFB_RING");
        if let Some(fname) = ring.strip_prefix(DV).and_then(|r| Path::new(r).file_name()).and_then(|n| n.to_str()) {
            if let Some(canon) = canonical_ring_name(fname) {
                set.insert(canon);
            }
        }
    };
    if let Some(r) = own_ring.and_then(Path::file_name).and_then(|n| n.to_str()) {
        if let Some(canon) = canonical_ring_name(r) {
            active.insert(canon);
        }
    }
    for b in boots() {
        add_dev(&b.device, &mut active);
    }
    for dev_path in crate::limits::running_devices().keys() {
        add_dev(Path::new(dev_path), &mut active);
    }
    active
}

/// Stops a phone: its container, its host services, and (unless `keep_mtlvk`, the launcher's restart) every GPU
/// helper its state dir started that no other phone uses. Its frame rings and `/dev/shm` symlinks go (RAM 15:
/// /run/user is RAM; a stopped phone's stayed resident until its next boot), and a long-path simhid socket's target.
pub fn stop(dev: &Path, st: &Path, prefix: &Path, keep_mtlvk: bool) -> Result<()> {
    let root = crate::aot::repo_root();
    let cfg = Cfg::load(&[])?;
    let darling = PathBuf::from(cfg.or("X86SIM_PREFIX", &root.join("darling-prefix").to_string_lossy())).join("bin/darling");
    let (dev, st) = (proc::realpath(dev), proc::realpath(st));
    // If this device was parked in the ZygotePool / frozen cgroup, remove & thaw it first so SIGTERM/SIGKILL are delivered.
    let scratch = PathBuf::from(cfg.var("X86SIM_SCRATCH"));
    if !scratch.as_os_str().is_empty() {
        let dev_id = dev.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let _ = overlay::ZygotePool::open(&scratch.join("zygotes")).remove_zygote(&dev_id);
    }
    if let Some(cg) = overlay::device_cgroup_dir(prefix) {
        if overlay::read_cgroup_events(&cg).is_ok_and(|e| e.frozen) {
            let _ = overlay::thaw_cgroup(&cg, Duration::from_secs(2));
        }
    }
    container::stop(&darling, &dev, &st, prefix);
    let _ = overlay::unmount_overlay(&dev);
    stop_services(&st);
    let _ = std::fs::remove_file(crate::simctld::socket_path_for(&dev));
    if !keep_mtlvk {
        mtlvk::stop_all(&st, Some(prefix));
    }
    let ring = sim_var(&sim_env(&dev), "SIMFB_RING");
    if let Some(r) = ring.strip_prefix(DV).filter(|r| !r.is_empty()) {
        cleanup_ring_files(Path::new(r), Path::new("/dev/shm"));
    }
    let hid = dev.join("data/simhid.sock");
    if let Ok(t) = std::fs::read_link(&hid) {
        let _ = std::fs::remove_file(t);
        let _ = std::fs::remove_file(hid);
    }
    Ok(())
}

/// `x86sim ctl boot --stop`: stops A64_DEVICE (A64_STATE, A64_DPREFIX as for a boot)
pub fn stop_cli() -> Result<i32> {
    let root = crate::aot::repo_root();
    let dev = device_of_env(&root);
    let d = dirs(&root, &dev, &Cfg::load(&[])?);
    stop(&d.dev, &d.st, &d.prefix, std::env::var("A64_KEEP_MTLVK").as_deref() == Ok("1"))?;
    Ok(0)
}

/// `x86sim ctl boot [JOB...]`: boots A64_DEVICE (extra JOBs: mksimdevice's job specs). Exit 3 at a host limit, 1 when
/// the device can't boot.
pub fn start(extra: &[String]) -> Result<i32> {
    let root = crate::aot::repo_root();
    let dev = device_of_env(&root);
    // the device resolved in the environment and the boot's name, for every check that looks for a boot of a device
    if std::env::var_os("A64_DEVICE").as_deref() != Some(dev.as_os_str()) {
        return Err(crate::aot::tool("ctl").arg("boot").args(extra).env("A64_DEVICE", &dev).exec().into());
    }
    // SAFETY: plain libc call with a NUL-terminated name
    unsafe { libc::prctl(libc::PR_SET_NAME, c"x86sim-boot".as_ptr()) };
    raise_nofile();
    if !crate::sim::is_device(&dev) {
        return Err(crate::sim::no_device(&dev));
    }
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    // erase / clone (crate::devlife::Lifecycle) hold <phone>/.lifecycle.lock while they work: no boot of a phone being
    // erased. Keep the lock File alive across boot setup instead of dropping it immediately (darwinkit#35).
    let _lifecycle_lock = if dev.is_dir() {
        let f = std::fs::File::options().create(true).append(true).open(dev.join(".lifecycle.lock"))?;
        // SAFETY: plain flock on an open file
        if unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&f), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(fail(1, format!("x86sim boot: {} is being erased or cloned", dev.display())));
        }
        Some(f)
    } else {
        None
    };
    // Speed 24: a device's iOS version is its <device>/runtime (a runtimes/ dir name); A64_RUNTIME overrides. A device
    // whose runtime refuses its model is "unavailable" in CoreSimulator, which won't boot it.
    let runtime = match std::env::var_os("A64_RUNTIME") {
        Some(r) => PathBuf::from(r),
        None => {
            if let Some(why) = crate::sim::device_unavailable(&dev) {
                return Err(fail(1, format!("{} is unavailable: {why}", dev.file_name().unwrap_or_default().to_string_lossy())));
            }
            let rt = std::fs::read_to_string(dev.join("runtime")).map(|s| s.trim().to_string()).ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "ios-27.2-24B8117-arm64".into());
            root.join("runtimes").join(rt).join("RuntimeRoot")
        }
    };
    // the host limits for every boot, whoever starts it: a slot claimed for this device under a host-wide lock (two
    // boots racing for the last slot: one gets it), held by this process. One the launcher / MCP / pool let through
    // already is found and taken over. X86SIM_LIMITS_WAIT=S waits up to S s for room; A64_GATE_ONLY=1: only this check.
    let devs = dev.display().to_string();
    if env("X86SIM_LIMITS") != "0" {
        let wait = env("X86SIM_LIMITS_WAIT").parse().unwrap_or(0.0);
        let why = crate::limits::gate_wait(std::slice::from_ref(&devs), std::process::id() as i64, 0.0, wait, &crate::queue::Who::me("boot"), Some(&|m: &str| info!("{m}")))?;
        if !why.is_empty() {
            return Err(fail(crate::limits::EXIT_LIMIT, format!("x86sim: not booting {}: {}", dev.file_name().unwrap_or_default().to_string_lossy(), why.join("; "))));
        }
    }
    if env("A64_GATE_ONLY") == "1" {
        return Ok(0);
    }
    // Wave P (E8): detect optional EROFS RuntimeRoot image and mount read-only when present,
    // falling back cleanly to directory-backed RuntimeRoot if EROFS mount is unavailable.
    if let Some(erofs) = overlay::detect_erofs_runtime(&runtime) {
        match overlay::mount_erofs(&erofs) {
            Ok(backend) => info!(image = %erofs.image_path.display(), ?backend, "mounted EROFS RuntimeRoot"),
            Err(e) => warn!(image = %erofs.image_path.display(), "EROFS mount unavailable ({e:#}); using directory RuntimeRoot"),
        }
    }
    let rtname = runtime.parent().and_then(Path::file_name).unwrap_or_default().to_string_lossy().into_owned();
    let (platform, build) = match crate::sim::parse_runtime_dir(&rtname) {
        Some((p, _, b)) => (p, b),
        None => {
            let v = crate::mksimdevice::read_dict(&runtime.join("System/Library/CoreServices/SystemVersion.plist"));
            let name = v.as_ref().and_then(|d| d.get("ProductName")?.as_string().map(str::to_string)).unwrap_or_default();
            (
                match name.as_str() {
                    "Apple TVOS" => "tvos",
                    "Watch OS" => "watchos",
                    "xrOS" | "visionOS" => "xros",
                    _ => "ios",
                },
                String::new(),
            )
        }
    };
    let hostdir = if platform == "ios" { "arm64".to_string() } else { format!("arm64-{platform}") };
    let mut pre = crate::limits::device_vars(&dev);
    for (k, v) in [
        ("X86SIM_ARCH", "arm64"),
        ("A64_DEVICE", &*devs),
        ("X86SIM_DEVICE", &devs),
        ("X86SIM_RUNTIME", &runtime.to_string_lossy()),
        ("A64_PLATFORM", platform),
        ("X86SIM_STATE", &state_of(&root, &dev).to_string_lossy()),
    ] {
        pre.push((k.into(), v.into()));
    }
    let cfg = Cfg::load(&pre)?;
    let d = dirs(&root, &dev, &cfg);
    // Drop .lifecycle.lock before entering Boot::run() so Lifecycle::take() reports "Booted"
    // rather than "being erased or cloned already" once the simulator is live (darwinkit#35).
    drop(_lifecycle_lock);
    debug!(runtime = %runtime.display(), state = %d.st.display(), prefix = %d.prefix.display(), "booting {}", dev.display());
    Boot { cfg, d, runtime, platform, build, hostdir, secs: env("SECS").parse().unwrap_or(90), keep: env("A64_KEEP") == "1" }.run(extra)
}

struct Boot {
    cfg: Cfg,
    d: Dirs,
    runtime: PathBuf,
    platform: &'static str,
    build: String,
    hostdir: String,
    secs: u64,
    keep: bool,
}

/// Releases this boot process's `limits::Claim` at most once (keeping `limits.rs` untouched).
fn release_boot_claim_once(dev: &Path, boot_pid: i64, released: &AtomicBool) -> bool {
    if released.swap(true, Ordering::AcqRel) {
        return false;
    }
    let _ = crate::limits::release(&dev.to_string_lossy(), Some(boot_pid));
    true
}

/// RAII safety guard ensuring an early error in `Boot::run` releases the host-limits boot slot
/// immediately instead of stranding a claim until TTL expiry.
struct BootClaimGuard {
    dev: PathBuf,
    boot_pid: i64,
    released: Arc<AtomicBool>,
}

impl Drop for BootClaimGuard {
    fn drop(&mut self) {
        release_boot_claim_once(&self.dev, self.boot_pid, &self.released);
    }
}

impl Boot {
    fn metal(&self) -> bool {
        !matches!(self.cfg.var("X86SIM_METAL").as_str(), "" | "0")
    }

    fn run(mut self, extra: &[String]) -> Result<i32> {
        let Dirs { root, dev, st, .. } = &self.d;
        let (root, dev, st) = (root.clone(), dev.clone(), st.clone());
        let boot_pid = std::process::id() as i64;
        let claim_released = Arc::new(AtomicBool::new(false));
        let _claim_guard = BootClaimGuard { dev: dev.clone(), boot_pid, released: claim_released.clone() };
        let scratch = PathBuf::from(self.cfg.var("X86SIM_SCRATCH"));
        // Wave P (E8 / HIGH-2): opt-in `cgroup.freeze` ZygotePool acquisition (<300ms thaw to ready-to-test).
        let zygote_pool_enabled = self.cfg.var("X86SIM_ZYGOTE_POOL") == "1";
        let zygote_golden = Some(self.cfg.var("A64_GOLDEN_DATA"))
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        if zygote_pool_enabled && self.cfg.var("X86SIM_ZYGOTE_ACQUIRE") == "1" {
            let pool = overlay::ZygotePool::open(&scratch.join("zygotes"));
            match pool.acquire_zygote(zygote_golden.as_deref(), Duration::from_secs(2)) {
                Ok(Some(entry)) => {
                    info!(device_id = %entry.device_id, cgroup = %entry.cgroup_dir.display(), "acquired and thawed frozen zygote (<300ms)");
                    release_boot_claim_once(&dev, boot_pid, &claim_released);
                    return Ok(0);
                }
                Ok(None) => debug!("zygote pool empty; proceeding with standard boot"),
                Err(e) => warn!("zygote pool acquire failed ({e:#}); falling back to standard boot"),
            }
        }
        let jc = match self.cfg.var("X86SIM_A64_JITCACHE_DIR") {
            j if !j.is_empty() => PathBuf::from(j),
            _ if !self.build.is_empty() && self.build != "24A434" => scratch.join(format!("jc-{}", self.build)),
            _ => scratch.join("jitcache"),
        };
        if !self.build.is_empty() && self.build != "24A434" && self.cfg.var("X86SIM_A64_JITCACHE_DIR").is_empty() {
            self.cfg.set("X86SIM_A64_JITCACHE_DIR", jc.to_string_lossy());
        }
        let prefix = self.d.prefix.clone();
        self.cfg.set("DPREFIX", prefix.to_string_lossy());
        self.cfg.set("X86SIM_DPREFIX", prefix.to_string_lossy());
        // Metal for every process by default, as Apple's simulator always has a device; software rendering below when
        // mtlvk does not start. With no MTLDevice iconservicesagent crashed in CoreUI (Settings' gray row icons) and
        // WebGL had no context. visionOS needs it (wakeboardd's Metal compositor).
        if !self.cfg.is_set("X86SIM_METAL") {
            self.cfg.set("X86SIM_METAL", "all");
        }
        // Real shared boot sum VmRSS at home is ~8.4-9.4 GB (PSS/cgroup ~4.6 GB): 12G does not OOM on the sum-RSS guests
        if !self.cfg.is_set("X86SIM_MEM_MAX") {
            self.cfg.set("X86SIM_MEM_MAX", "12G");
        }
        std::env::set_current_dir(&root)?;
        std::fs::create_dir_all(&st)?;
        std::fs::create_dir_all(&dev)?;
        // Reclaim any 36-103 MB orphaned tmpfs rings and dangling /dev/shm symlinks left by crashed/killed devices.
        let own_ring_name = crate::rundir::ring_name(&dev.file_name().unwrap_or_default().to_string_lossy());
        let active_rings = active_ring_names(Some(Path::new(&own_ring_name)));
        let swept = sweep_orphaned_rings(crate::rundir::run_dir(), Path::new("/dev/shm"), &active_rings);
        if swept > 0 {
            debug!(swept, "reclaimed orphaned tmpfs frame rings / /dev/shm symlinks");
        }
        // Speed 22: the booted device, for the CLI (input socket, logs) and the launcher
        std::fs::write(st.join("device"), format!("{}\n", dev.display()))?;
        for e in std::fs::read_dir(dev.join("data/var/log")).into_iter().flatten().flatten() {
            if e.path().extension().is_some_and(|x| x == "log") && !e.path().is_dir() {
                let _ = std::fs::remove_file(e.path());
            }
        }
        crate::log::to_file("prefetch", &st.join("prefetch.log"), false);
        // Stop any earlier boot of this device (and its mtlvk-watch thread) BEFORE starting/reusing
        // the GPU helper so an old boot's teardown cannot race and unlink the new mtlvk socket.
        let darling = PathBuf::from(self.cfg.var("X86SIM_DARLING"));
        container::stop(&darling, &dev, &st, &prefix);
        stop_services(&st);
        // Overlap Darling prefix preparation (heal + host daemons + host bundles + network extension)
        // concurrently with GPU helper / XPC-framework startup (disjoint state, cuts cold-boot wall time).
        let lower_dir = PathBuf::from(self.cfg.or("X86SIM_DARLING_ROOT", &root.join("darling-prefix/libexec/darling").to_string_lossy()));
        let heal_mode = self.cfg.var("A64_PREFIX_HEAL");
        let host_daemons_mode = self.cfg.var("A64_HOST_DAEMONS");
        let runtime_ref = self.runtime.clone();
        let mtlvk_bin = std::thread::scope(|s| {
            let prefix_job = s.spawn(|| {
                prepare_prefix_dir(&root, &prefix, &runtime_ref, &lower_dir, &heal_mode, &host_daemons_mode);
            });
            let bin = self.gpu_helper(&st, &prefix, &scratch);
            let _ = prefix_job.join();
            bin
        });
        if self.platform == "xros" && !self.metal() {
            return Err(fail(1, "x86sim boot: visionOS needs Metal (X86SIM_METAL=all and a working mtlvk); not booting without it"));
        }
        let fm_mac = match self.cfg.var("X86SIM_FM_RELAY").as_str() {
            "" | "0" => String::new(),
            "1" | "on" | "mac" => self.cfg.var("X86SIM_MAC"),
            m => m.to_string(),
        };
        let f = self.write_device(&dev, &fm_mac, extra)?;
        // Speed 8: the container gets a private /dev/shm (darlingserver): its remount no longer stacks a tmpfs over the
        // host's /dev/shm, and two devices' shm objects stay apart
        self.cfg.set("X86SIM_PRIVATE_SHM", "1");
        // Speed 28: the AOT image's huge-page copy: a boot retries a copy the last one dropped for lack of 2 MB pages
        for e in std::fs::read_dir("/tmp/x86sim-a64-img").into_iter().flatten().flatten() {
            if e.path().extension().is_some_and(|x| x == "small") {
                let _ = std::fs::remove_file(e.path());
            }
        }
        let senv = sim_env(&dev);
        self.ring_links(&senv);
        let keep_widgets = if f.keep_widgets && self.cfg.var("A64_KEEP_WIDGETS").is_empty() { "1".into() } else { self.cfg.var("A64_KEEP_WIDGETS") };
        if keep_widgets != "1" && self.platform == "ios" {
            prep::icon_state(&dev.join("data/Library/SpringBoard"), &sim_var(&senv, "SIMULATOR_LEGACY_ASSET_SUFFIX"), &self.runtime.join("System/Library/CoreServices/SpringBoard.app"))?;
        }
        prep::accessibility_off(&dev.join("data/Library/Preferences/com.apple.Accessibility.plist"))?;
        let is_first_boot = !crate::instance::home_marker(&dev).exists();
        let preserve_existing = crate::bootwatch::restarted_recently(&dev);
        crate::devctl::prepare_preboot_ax_intent(&dev, is_first_boot, preserve_existing);
        let udid = sim_var(&senv, "SIMULATOR_UDID");
        let lsim_log = prefix.join(format!("private/var/tmp/com.apple.CoreSimulator.SimDevice.{udid}/launchd.log"));
        for s in ["", ".1", ".2"] {
            let _ = std::fs::remove_file(format!("{}{s}", lsim_log.display()));
        }
        // SpeakSelection's PreferencesLastLoadedOn lives in dev/data (which write_device may just have cloned).
        if let Err(e) = prep::drop_prefs(&dev.join("data/Library/Preferences/com.apple.SpeakSelection.plist"), &["PreferencesLastLoadedOn"], None) {
            warn!("prefix: SpeakSelection prefs: {e:#}");
        }
        self.slim_park(&dev, &prefix, &f)?;
        let senv = sim_env(&dev);
        self.start_services(&st, &prefix, &fm_mac, &dev);
        // BLOCKER-1 / LOW-1: stage all pre-boot host writes (`mksimdevice::make` + IconState / Accessibility /
        // SpeakSelection / eligibility.plist + `start_services`'s `.GlobalPreferences.plist`) into `upperdir`
        // AFTER `start_services` and BEFORE `start_container()` mounts OverlayFS (preserving newer guest plists
        // already in `upperdir` across warm boots).
        if let Ok(Some(layout)) = overlay::load_overlay_meta(&dev) {
            let synced = overlay::sync_preboot_writes_to_upper(&dev, &layout)?;
            debug!(synced, upper = %layout.upperdir.display(), "staged pre-boot host writes into OverlayFS upperdir");
        }
        // Optional persistent AF_UNIX control daemon (`simctld`) running inside x86sim-boot when opted in
        // (eliminates per-command cold-spawn overhead for ui/screenshot/status/openurl; Wave P / E8).
        let _simctld_handle = if self.cfg.var("X86SIM_SIMCTLD") == "1" {
            let sock = crate::simctld::socket_path_for(&dev);
            match crate::simctld::SimctldServer::bind(&sock, crate::simctld::device_handler(dev.clone())) {
                Ok(srv) => {
                    info!(socket = %sock.display(), "simctld listening");
                    Some(srv.spawn())
                }
                Err(e) => {
                    warn!("simctld bind failed ({e:#}); falling back to direct ctl");
                    None
                }
            }
        } else {
            None
        };
        let cmdfile = self.write_cmdfile(&root, &dev, &st, &senv, &fm_mac)?;
        // Speed 14: fixed placement of non-cache Mach-Os (core placement.rs): the jitcache dir gets the committed table
        // when it has none (it is part of the JIT cache key: the AOT image must be built with the same one)
        std::fs::create_dir_all(&jc)?;
        if !jc.join("placement.txt").exists() {
            let b = if self.build.is_empty() { "24A434" } else { &self.build };
            let _ = std::fs::copy(root.join(format!("cli/libexec/arm64/placement-{b}.txt")), jc.join("placement.txt"));
        }
        // Speed 14: the early set (pages in first-touch order up to ~home) is read in that order here, outside the
        // IO-capped scope: ~1-2 s of sequential reads instead of ~10-20 s at 40 MB/s. The rest (prefetch.hot) stays a
        // capped readahead inside the scope. A64_PREFETCH_EARLY_CAPPED=1: the early set capped too.
        // On ephemeral GitHub Actions runners (cold VM per job), skip recording prefetch profiles by default
        // unless explicitly requested via A64_PREFETCH=1.
        let prefetch = if self.cfg.is_set("A64_PREFETCH") {
            self.cfg.var("A64_PREFETCH") != "0"
        } else {
            std::env::var("GITHUB_ACTIONS").as_deref() != Ok("true")
        };
        let mut hot = vec![st.join("prefetch.early"), st.join("prefetch.hot")];
        if prefetch && self.cfg.var("A64_PREFETCH_EARLY_CAPPED") != "1" && hot[0].exists() {
            let early = hot.remove(0);
            std::thread::spawn(move || {
                if let Some(n) = crate::services::prefetch::warm_early(&early.to_string_lossy()) {
                    info!(component = "prefetch", "read {} MB", n >> 20);
                }
            });
        }
        let hot = if prefetch { hot.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join(" ") } else { String::new() };
        // Clear any intentional stop marker from an earlier stop before spawning the new container + bootwatch (#105).
        let _ = std::fs::remove_file(crate::bootwatch::stopping_marker(&dev));
        self.start_container(&st, &prefix, &cmdfile, &hot)?;
        let mut watches = vec![];
        if let (true, Some(bin)) = (self.metal() && self.cfg.var("A64_MTLVK_WATCH") != "0", mtlvk_bin.filter(|b| is_exec(b))) {
            if let Some(sock) = self.cfg.env.get("X86SIM_MTLVK_SOCKET").cloned() {
                let (env, p, log) = (self.cfg.pairs(), prefix.clone(), st.join("mtlvk-watch.log"));
                watches.push(std::thread::spawn(move || mtlvk::watch(&bin, Path::new(sock.strip_suffix(".sock").unwrap_or(&sock)), &p, &env, &log)));
            }
        }
        if let Some(t) = self.aot_upkeep(&dev, &st, &prefix, &jc) {
            watches.push(t);
        }
        if prefetch {
            watches.push(self.prefetch_record(&root, &dev, &st, &jc));
        }
        // a boot that stalls before home (no frame in 3 min, or no CPU for 30 s): diagnostics + one restart
        if let Some(why) = crate::bootwatch::last_restart(&dev).filter(|(t, _)| crate::services::now() - t < 120.0).map(|(_, w)| w) {
            info!(component = "bootwatch", "this boot restarts one that stalled: {why}");
        }
        if self.cfg.or("A64_BOOTWATCH", "1") == "1" {
            let (dev, st, p) = (dev.clone(), st.clone(), prefix.clone());
            // At Home:
            //   1. Drop the scope's disk cap from X86SIM_IO_BOOT_MAX/IOPS back to steady X86SIM_IO_MAX/IOPS.
            //   2. Reconcile any offline-enabled Accessibility prefs reset by first-boot migration (#96/#102).
            //   3. Immediately release `limits::Claim` so waiting boots/pools don't stall for the full SECS=90s
            //      (the running container already holds its own running_devices slot; Wave P / E8).
            let settle = container::settle_props(&|k| self.cfg.var(k)).zip(container::scope_unit(&st));
            let released_cb = claim_released.clone();
            let park_zygote = zygote_pool_enabled && self.cfg.var("X86SIM_ZYGOTE_PARK") == "1";
            let zygote_root = scratch.join("zygotes");
            let zygote_gold = zygote_golden.clone();
            watches.push(std::thread::spawn(move || {
                crate::bootwatch::guard(&dev, &st, &p, || {
                    if let Some((props, unit)) = settle {
                        container::settle_io(&unit, &props);
                    }
                    let fixed = crate::devctl::reconcile_preboot_ax(&dev);
                    if !fixed.is_empty() {
                        info!(component = "boot", "reconciled pre-boot accessibility settings after first-boot migration: {}", fixed.join(", "));
                    }
                    if release_boot_claim_once(&dev, boot_pid, &released_cb) {
                        debug!(component = "boot", "released boot limits::Claim immediately at Home");
                    }
                    if park_zygote {
                        if let Some(cg) = overlay::device_cgroup_dir(&p) {
                            let dev_id = dev.file_name().unwrap_or_default().to_string_lossy().into_owned();
                            let pool = overlay::ZygotePool::open(&zygote_root);
                            match pool.park_as_zygote(&dev_id, &dev, &cg, zygote_gold.as_deref(), Some(128 << 20), Duration::from_secs(2)) {
                                Ok(_) => info!(component = "boot", device_id = %dev_id, "parked Home simulator into cgroup.freeze ZygotePool"),
                                Err(e) => warn!(component = "boot", "zygote park skipped ({e:#})"),
                            }
                        }
                    }
                });
            }));
        }
        std::thread::sleep(Duration::from_secs(self.secs));
        copy_launchd_log(&lsim_log, &st.join("launchd.log"));
        summary(&st, &prefix);
        if !self.keep {
            let _ = stop(&dev, &st, &prefix, false);
            return Ok(0);
        }
        // Hold the host-limits boot slot until launchd_sim is actually visible in /proc (bounded so a failed
        // boot exits promptly if darlingserver dies rather than hanging x86sim-boot).
        let wait_end = std::time::Instant::now() + Duration::from_secs(40);
        while !claim_released.load(Ordering::Acquire) && !crate::devlife::running(&dev) && std::time::Instant::now() < wait_end {
            if container::darlingserver(&prefix).is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        // the container runs: it holds its slot itself (no-op if already released at Home)
        release_boot_claim_once(&dev, boot_pid, &claim_released);
        watches.into_iter().for_each(|t| drop(t.join()));
        // Keep in-process `simctld` alive for the full lifetime of the running container even when
        // `X86SIM_METAL=0` or `A64_MTLVK_WATCH=0` caused `watches` to finish at Home (HIGH-2).
        if _simctld_handle.is_some() {
            while container::darlingserver(&prefix).is_some() {
                std::thread::sleep(Duration::from_millis(500));
            }
        }
        Ok(0)
    }

    /// The GPU helper this boot renders through (sets X86SIM_MTLVK_SOCKET, or X86SIM_METAL=0); returns mtlvk's path
    fn gpu_helper(&mut self, st: &Path, prefix: &Path, scratch: &Path) -> Option<PathBuf> {
        // Use the device's own GPU setting when MTLVK_DEVICE_ID was not explicitly passed (#669).
        let given = self.cfg.env.get("MTLVK_DEVICE_ID").cloned().unwrap_or_default();
        let setting = crate::instance::load_settings(&self.d.dev).gpu;
        if let Some(id) = mtlvk::device_id(&given, &setting) {
            self.cfg.set("MTLVK_DEVICE_ID", id);
        }
        let key = mtlvk::key(Some(self.cfg.var("MTLVK_DEVICE_ID")).filter(|v| !v.is_empty()).as_deref(), Some(&self.cfg.var("MTLVK_DEVICE")));
        let m = st.join(format!("mtlvk{key}"));
        let sock = |b: &Path| PathBuf::from(format!("{}.sock", b.display()));
        // past sockaddr_un's 104 bytes no process in the phone gets a Metal device: said loudly, it degrades silently
        let inside = format!("{DV}{}", sock(&m).display());
        if inside.len() > 103 {
            warn!("Metal will be off in this phone: its GPU helper's socket path is {} bytes in the phone (more than 103): {inside}", inside.len());
        }
        // On-disk binaries for cache-only frameworks hosting XPCServices/*.xpc (Metal, MediaConversionService,
        // PhotoLibraryServicesCore, ImageIO, FileProviderResolver, DocumentManagerCore, FileBrowsingServices)
        // so CFBundle / xpc_bundle can resolve their embedded XPC services on both Metal and non-Metal boots.
        if let Err(e) = prep::extract_xpc_frameworks(&self.runtime, scratch) {
            warn!("XPC frameworks: {e:#}; pipelines or embedded XPC services may not resolve");
        }
        if !self.metal() {
            return None;
        }
        // a paired device booted with its partner (crate::pairs, "boot together"): A64_MTLVK_WAIT=<the partner's state
        // dir> waits up to 30 s for the partner's boot to bring up its helper for this GPU and shares it (~370 MB less)
        let wait = self.cfg.var("A64_MTLVK_WAIT");
        if !wait.is_empty() && self.cfg.var("A64_MTLVK_SOCKET").is_empty() {
            let w = Path::new(&wait).join(format!("mtlvk{key}"));
            match (0..60).find_map(|i| {
                if i > 0 {
                    std::thread::sleep(Duration::from_millis(500));
                }
                mtlvk::live(&w)
            }) {
                Some(_) => self.cfg.set("A64_MTLVK_SOCKET", sock(&w).to_string_lossy()),
                None => info!("no mtlvk at {} after 30 s: starting this boot's own", w.display()),
            }
        }
        let bin = PathBuf::from(self.cfg.or("MTLVK", &self.cfg.var("X86SIM_MTLVK")));
        let shared = self.cfg.var("A64_MTLVK_SOCKET");
        if !shared.is_empty() {
            if std::fs::metadata(&shared).is_ok_and(|m| std::os::unix::fs::FileTypeExt::is_socket(&m.file_type())) {
                self.cfg.set("X86SIM_MTLVK_SOCKET", &*shared);
                // Mirror the shared helper's .gpu descriptor into this device's state dir so status/bench tools see the active GPU.
                let shared_gpu = Path::new(&shared).with_extension("gpu");
                if shared_gpu.is_file() {
                    let _ = std::fs::copy(&shared_gpu, PathBuf::from(format!("{}.gpu", m.display())));
                }
                if crate::gpu::helper_of_socket(Path::new(&shared)).is_some_and(|g| g.dozen()) && !self.cfg.is_set("SIMFB_MAX_INFLIGHT") {
                    self.cfg.set("SIMFB_MAX_INFLIGHT", "2");
                }
                info!("sharing mtlvk at {shared}, Metal for: {}", self.cfg.var("X86SIM_METAL"));
                return Some(bin);
            }
            warn!("A64_MTLVK_SOCKET {shared} vanished before attach: starting this boot's own mtlvk");
        }
        self.cfg.set("X86SIM_MTLVK_SOCKET", sock(&m).to_string_lossy());
        {
            let _lock = mtlvk::lock(&m);
            match mtlvk::live(&m) {
                // another phone renders through this state dir's helper for this GPU: use it too (a new one would take
                // theirs down)
                Some(pid) if mtlvk::users(&sock(&m), Some(prefix)) > 0 => info!("reusing mtlvk (pid {pid}), other phones use it"),
                _ => {
                    mtlvk::stop_locked(&m, Some(prefix));
                    if is_exec(&bin) {
                        // Persist Mesa's compiled Vulkan/LLVM shader cache across warm boots and paired legs
                        // so llvmpipe avoids multi-second cold shader compile stalls on every restart.
                        if self.cfg.var("MESA_SHADER_CACHE_DIR").is_empty() && self.cfg.var("MESA_SHADER_CACHE_DISABLE") != "true" {
                            let cache_dir = scratch.join("mesa-shader-cache");
                            if std::fs::create_dir_all(&cache_dir).is_ok() {
                                self.cfg.set("MESA_SHADER_CACHE_DIR", cache_dir.to_string_lossy());
                            }
                        }
                        mtlvk::start(&bin, &m, &self.cfg.pairs(), false);
                    }
                }
            }
        }
        match mtlvk::live(&m) {
            Some(pid) => {
                // Dozen (WSL2 D3D12 Vulkan) benefits from 2 presents in flight (~33 -> ~43 FPS, #666).
                if crate::gpu::helper_of_socket(&sock(&m)).is_some_and(|g| g.dozen()) && !self.cfg.is_set("SIMFB_MAX_INFLIGHT") {
                    self.cfg.set("SIMFB_MAX_INFLIGHT", "2");
                }
                info!("mtlvk up (pid {pid}, GPU {}), Metal for: {}", self.cfg.or("MTLVK_DEVICE_ID", "auto"), self.cfg.var("X86SIM_METAL"));
            }
            None => {
                // without Metal Core Image has no images either, and UI tests' accessibility audits crash testmanagerd
                if is_exec(&bin) {
                    warn!("Metal off in this phone: mtlvk did not start ({}, see {}.log): software rendering", bin.display(), m.display());
                } else {
                    warn!("Metal off in this phone: no mtlvk at {} (build it: cd linux/mtlvk && cargo build --release; or set X86SIM_MTLVK): software rendering", bin.display());
                }
                self.cfg.set("X86SIM_METAL", "0");
                mtlvk::stop(&m, Some(prefix));
            }
        }
        Some(bin)
    }

    /// The device's job list (jobs.rs), its pairing, then mksimdevice
    fn write_device(&mut self, dev: &Path, fm_mac: &str, extra: &[String]) -> Result<jobs::Features> {
        let hid_problem = crate::applesim::problem(Some(self.platform));
        if let Some(p) = &hid_problem {
            warn!("NO INPUT on this phone (no touches, keys or buttons): {p}");
        }
        let hid = hid_problem.is_none() && self.cfg.var("X86SIM_HID") != "0";
        // HIGH-2: keep `X86SIM_BOOT_PROFILE` and `A64_JOBS` in lockstep when either selects `ci-fast`/`xctest`.
        let boot_profile = self.cfg.var("X86SIM_BOOT_PROFILE");
        let a64_jobs_raw = self.cfg.var("A64_JOBS");
        let jobs_profile = if !a64_jobs_raw.is_empty() {
            if matches!(a64_jobs_raw.as_str(), "ci-fast" | "xctest") && boot_profile.is_empty() {
                self.cfg.set("X86SIM_BOOT_PROFILE", &a64_jobs_raw);
            }
            a64_jobs_raw
        } else if matches!(boot_profile.as_str(), "ci-fast" | "xctest") {
            self.cfg.set("A64_JOBS", &boot_profile);
            boot_profile
        } else {
            "std".to_string()
        };
        let mut jobs = jobs::list(self.platform, &self.hostdir, &jobs_profile, !fm_mac.is_empty(), hid);
        let f = jobs::features(dev);
        if !f.changed.is_empty() {
            info!("features changed from the defaults: {}", f.changed.join(" "));
        }
        if f.wallpaper_once {
            info!("no wallpaper snapshot for this screen: PosterBoard runs this boot to make one");
        }
        jobs.extend(f.add.iter().cloned());
        for j in self.cfg.var("A64_DROP").split_whitespace().map(str::to_string).chain(f.drop.iter().cloned()) {
            jobs::drop(&mut jobs, &j);
        }
        if self.platform != "ios" {
            let gone = jobs::keep_shipped(&mut jobs, &self.runtime);
            if !gone.is_empty() {
                info!("not in this {} runtime: {}", self.platform, gone.join(" "));
            }
        }
        // Wave P (E8): Single-userns OverlayFS golden clone (<50ms, zero repath.rs, zero lsd rebuilds)
        // with graceful fallback to `cp -a --reflink=auto` when unprivileged OverlayFS is unavailable.
        let golden_src = self.cfg.var("A64_GOLDEN_DATA");
        let clone_from = self.cfg.var("A64_CLONE_FROM");
        let overlay_mode = self.cfg.var("X86SIM_OVERLAY_CLONE");
        let golden_data_dir = if !golden_src.is_empty() {
            Some(PathBuf::from(&golden_src))
        } else if !clone_from.is_empty() && matches!(overlay_mode.as_str(), "1" | "auto") {
            Some(Path::new(&clone_from).join("data"))
        } else {
            None
        };
        let mut cloned_via_overlay = false;
        if let Some(gdata) = golden_data_dir.filter(|g| !dev.join("data").is_dir() && g.join("var/db/lsd").is_dir()) {
            let canonical = self.cfg.var("X86SIM_CANONICAL_DATA_MOUNT") != "0";
            let opts = overlay::OverlayOptions {
                canonical_mount: canonical,
                userxattr: true,
                allow_fallback: overlay_mode != "require",
            };
            match overlay::prepare_golden_clone(dev, &gdata, &opts)? {
                overlay::CloneMode::OverlayFs(layout) => {
                    self.cfg.set("X86SIM_OVERLAY_LOWER", layout.lowerdir.to_string_lossy());
                    self.cfg.set("X86SIM_OVERLAY_UPPER", layout.upperdir.to_string_lossy());
                    self.cfg.set("X86SIM_OVERLAY_WORK", layout.workdir.to_string_lossy());
                    self.cfg.set("X86SIM_OVERLAY_MERGED", layout.merged.to_string_lossy());
                    if let Some(hd) = &layout.host_data {
                        self.cfg.set("X86SIM_OVERLAY_HOST_DATA", hd.to_string_lossy());
                    }
                    self.cfg.set("X86SIM_OVERLAY_USERXATTR", if layout.userxattr { "1" } else { "0" });
                    if let Some(canon) = &layout.canonical_mount {
                        self.cfg.set("X86SIM_CANONICAL_DATA_MOUNT", "1");
                        self.cfg.set("X86SIM_CANONICAL_DATA_DIR", canon.to_string_lossy());
                    }
                    cloned_via_overlay = true;
                    info!(lower = %layout.lowerdir.display(), "prepared single-userns OverlayFS golden clone (<50ms)");
                }
                overlay::CloneMode::ReflinkFallback { reason } => {
                    info!("OverlayFS golden clone unavailable ({reason}); falling back to cp --reflink=auto");
                }
            }
        }
        // Also re-hydrate overlay env vars on subsequent warm boots of an already-cloned overlay device.
        if !cloned_via_overlay {
            if let Ok(Some(layout)) = overlay::load_overlay_meta(dev) {
                self.cfg.set("X86SIM_OVERLAY_LOWER", layout.lowerdir.to_string_lossy());
                self.cfg.set("X86SIM_OVERLAY_UPPER", layout.upperdir.to_string_lossy());
                self.cfg.set("X86SIM_OVERLAY_WORK", layout.workdir.to_string_lossy());
                self.cfg.set("X86SIM_OVERLAY_MERGED", layout.merged.to_string_lossy());
                if let Some(hd) = &layout.host_data {
                    self.cfg.set("X86SIM_OVERLAY_HOST_DATA", hd.to_string_lossy());
                }
                self.cfg.set("X86SIM_OVERLAY_USERXATTR", if layout.userxattr { "1" } else { "0" });
                if let Some(canon) = &layout.canonical_mount {
                    self.cfg.set("X86SIM_CANONICAL_DATA_MOUNT", "1");
                    self.cfg.set("X86SIM_CANONICAL_DATA_DIR", canon.to_string_lossy());
                }
            }
        }
        // Speed 10: A64_CLONE_FROM=<device dir> starts a new device (no data/ yet) from a copy of that device's data/,
        // like simctl clone (a fresh device's first boot otherwise builds the LaunchServices database for ~80 s)
        let from = clone_from;
        if !cloned_via_overlay && !from.is_empty() && !dev.join("data").is_dir() && Path::new(&from).join("data/var/db/lsd").is_dir() {
            let ok = Command::new("cp").args(["-a", "--reflink=auto"]).arg(Path::new(&from).join("data")).arg(dev.join("data")).status().is_ok_and(|s| s.success());
            if !ok {
                return Err(fail(1, format!("x86sim boot: copying {from}/data failed")));
            }
            for g in ["var/log", "var/run", "tmp", "simhid.sock", "framebuffer.bgra"] {
                let p = dev.join("data").join(g);
                let _ = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
            }
            ["var/log", "var/run", "tmp"].iter().for_each(|g| drop(std::fs::create_dir_all(dev.join("data").join(g))));
            info!("cloned data/ from {from}");
        }
        if matches!(self.platform, "ios" | "watchos") {
            self.pair_jobs(dev, &mut jobs)?;
        }
        jobs.extend(extra.iter().cloned());
        // Speed 21: os_log DT mode (formatted text of every log call on the job's stderr log) is off by default: it was
        // ~25% of SpringBoard's CPU per tap. X86SIM_NODT= (empty) brings it back, X86SIM_NODT=all,-<label> for one job.
        let mut env = self.cfg.env.clone();
        env.insert("X86SIM_NODT".into(), self.cfg.all.get("X86SIM_NODT").cloned().unwrap_or_else(|| "all".into()));
        env.insert("X86SIM_JOBLOG".into(), "1".into());
        crate::mksimdevice::make(dev, &jobs, &crate::mksimdevice::Env::of(&env)).map_err(|e| fail(1, format!("x86sim boot: mksimdevice: {e:#}")))?;
        Ok(f)
    }

    /// A watch paired with an iPhone (x86sim pair, crate::pairs; var/device_pairs.json as Apple's device_set.plist
    /// DevicePairs). On a Mac CoreSimulatorService hands each device the other's ids_simd port and has its
    /// CoreSimulatorBridge connect IDS to it and make it NanoRegistry's active pair, every boot of the pair. Here
    /// pairsimhost (host/pairsimhost, RunAtLoad) does both: it holds com.apple.IDSSimRPC.remote.<peer> and carries the
    /// messages over a Unix socket (<sockdir>/<UDID>.sock) to the peer's pairsimhost, which hands them to its ids_simd.
    /// A device unpaired since its last boot (pair-cleanup, written by unpair) runs it once to remove the stale
    /// NanoRegistry pairing. <device>/pair-boot: the pairing this boot runs with (a change since is pending).
    fn pair_jobs(&mut self, dev: &Path, jobs: &mut Vec<String>) -> Result<()> {
        let udid = sim_var(&sim_env(dev), "SIMULATOR_UDID");
        let pairs = crate::pairs::list();
        let pair = Some(&udid).filter(|u| !u.is_empty()).and_then(|u| crate::pairs::boot_pair(&pairs, u));
        let (peer, active, role) = match pair {
            Some(p) => (p.peer_of(&udid).unwrap_or("").to_string(), p.active, if p.phone == udid { "phone" } else { "watch" }),
            None => (String::new(), false, ""),
        };
        std::fs::write(dev.join("pair-boot"), format!("{peer} {}\n", active as u8))?;
        if peer.is_empty() && !dev.join("pair-cleanup").exists() {
            return Ok(());
        }
        let sd = crate::pairs::sock_dir();
        std::fs::create_dir_all(&sd)?;
        let mut pj = format!("com.x86sim.pairsimhost=host/pairsimhost/{}/pairsimhost|load|env:PAIRSIM_CLEANUP={DV}{}/pair-cleanup", self.hostdir, dev.display());
        if !peer.is_empty() {
            let s = |u: &str| format!("{DV}{}/{u}.sock", sd.display());
            pj += &format!("|mach:com.apple.IDSSimRPC.remote.{peer}|env:PAIRSIM_PEER={peer}|env:PAIRSIM_ACTIVE={}|env:PAIRSIM_SOCK={}|env:PAIRSIM_PEER_SOCK={}", active as u8, s(&udid), s(&peer));
        }
        // nanoprefsyncd (both, as on Apple's paired sims; on demand here): the paired devices' preference sync, which the
        // watch faces' backups and settings use. pairedsyncd (iPhone only, as on Apple's): PairedSync's state.
        let pj_jobs: &[&str] = if self.platform == "watchos" {
            &["com.apple.ids_simd", "com.apple.identityservicesd", "com.apple.apsd", "com.apple.appconduitd", "com.apple.gizmoappd", "com.apple.nanoprefsyncd"]
        } else {
            &["com.apple.ids_simd", "com.apple.identityservicesd", "com.apple.apsd", "com.apple.appconduitd", "com.apple.companionappd", "com.apple.nanoprefsyncd", "com.apple.pairedsyncd"]
        };
        jobs.extend(pj_jobs.iter().map(|j| j.to_string()));
        jobs.push(pj);
        // appconduitd at boot (RunAtLoad + KeepAlive as Apple ships it): it tells the watch its apps' iPhone apps are
        // installed and the iPhone which watch apps are; on demand nothing started it and the watch refused companion apps
        let eager = self.cfg.var("X86SIM_EAGER_JOBS");
        self.cfg.set("X86SIM_EAGER_JOBS", if eager.is_empty() { "com.apple.appconduitd".into() } else { format!("{eager},com.apple.appconduitd") });
        if !peer.is_empty() {
            info!("paired ({role}) with {peer}{}", if active { "" } else { ", inactive pair" });
        }
        Ok(())
    }

    /// One /dev/shm link per phone, named after its ring (the launcher's SIMFB_RING_LINUX); the frame ring itself is in
    /// /run/user. A SIMFB_RING_LINUX naming another phone's link (the generic default from the environment) is left
    /// alone: re-pointing it made the main phone's viewers and the gate read a second phone's screen.
    fn ring_links(&self, senv: &[String]) {
        let ring = sim_var(senv, "SIMFB_RING");
        let Some(ring) = ring.strip_prefix(DV).filter(|r| !r.is_empty()) else { return };
        let name = Path::new(ring).file_name().unwrap_or_default();
        let lnk = |at: &Path| {
            let _ = std::fs::remove_file(at);
            let _ = std::os::unix::fs::symlink(ring, at);
        };
        lnk(&Path::new("/dev/shm").join(name));
        let linux = self.cfg.var("SIMFB_RING_LINUX");
        if !linux.is_empty() && linux != ring && Path::new(&linux).file_name() == Some(name) {
            lnk(Path::new(&linux));
        }
    }

    /// The slim park list: path substrings arm64host parks before dyld (A64_PARK, default WidgetRenderer, + the
    /// features'). Not MachServices daemons (cloudd, diagnosticd): a lookup succeeds, then clients block forever on the
    /// unreplied port. Speed 15: Spotlight is no longer parked (the home screen's Search pill showed nothing).
    fn slim_park(&self, dev: &Path, prefix: &Path, f: &jobs::Features) -> Result<()> {
        // Park WidgetRenderer_Default instead of WidgetRenderer so WidgetRenderer_Activities (AlarmKit / Live Activities) still renders (#555).
        let base = if self.cfg.is_set("A64_PARK") { self.cfg.var("A64_PARK") } else { "WidgetRenderer_Default".into() };
        let extra: Vec<String> = self.cfg.var("A64_PARK_EXTRA").split(',').filter(|s| !s.is_empty()).map(str::to_string).chain(f.park.iter().cloned()).collect();
        let list = if extra.is_empty() { base } else { format!("{base},{}", extra.join(",")) };
        let list = list.split(',').filter(|p| !f.unpark.iter().any(|u| u == p)).collect::<Vec<_>>().join(",");
        // Store per-container under <prefix>/private/var/run/a64-slim-park so concurrent simulator
        // devices never clobber each other's park lists (darwinkit#35). Writing an empty file when
        // disabled ensures arm64host does not fall back to any legacy shared scratch file.
        let run_dir = prefix.join("private/var/run");
        let _ = std::fs::create_dir_all(&run_dir);
        let file = run_dir.join("a64-slim-park");
        if self.cfg.or("A64_SLIM", "1") == "1" && self.cfg.or("A64_JOBS", "std") != "full" {
            let mut lines: Vec<String> = sim_env(dev).into_iter().filter(|l| !l.starts_with("X86SIM_A64_SLIM_PARK=")).collect();
            lines.push(format!("X86SIM_A64_SLIM_PARK={list}"));
            std::fs::write(dev.join("sim.env"), lines.join("\n") + "\n")?;
            // launchd does not pass sim.env into job environ; arm64host reads this path
            std::fs::write(file, format!("{list}\n"))?;
        } else {
            let _ = std::fs::write(file, "");
        }
        Ok(())
    }

    // Note: Darling prefix setup (`prepare_prefix_dir`) runs concurrently with `gpu_helper` in `Boot::run`.

    /// The boot's host services: simaudio (Speed 27: the audio devices a Mac's CoreSimulator/coreaudiod provide; its
    /// tap lets x86sim serve play the phone in a browser; X86SIM_AUDIO=1 also plays it on PipeWire and records the host's
    /// microphone), jetsam (Speed 23: reclaims extensions and older background apps RunningBoard keeps suspended, as a
    /// device's memorystatus does; X86SIM_JETSAM=0 off), mDNSResponder (Speed 26: the host's DNS the simulator's
    /// libsystem_dnssd talks to; X86SIM_MDNS=0 none), and the FoundationModels relay (X86SIM_FM_RELAY: a Mac with Apple
    /// Intelligence runs the model, as Apple's simulators run it on theirs)
    fn start_services(&self, st: &Path, prefix: &Path, fm_mac: &str, dev: &Path) {
        let os = |s: &Path| s.as_os_str().to_owned();
        let play = if matches!(self.cfg.or("X86SIM_AUDIO", "0").as_str(), "0") { "0" } else { "1" };
        service(&self.cfg, st, "simaudio", &[&*os(Path::new("simaudio")), &os(&st.join("simaudio.sock"))], &[("X86SIM_AUDIO_PLAYBACK", play)]);
        if self.cfg.var("X86SIM_JETSAM") != "0" {
            let passkit = self.cfg.var("X86SIM_ENABLE_PASSKIT");
            let keep_daemons = self.cfg.var("X86SIM_KEEP_DAEMONS");
            let mut extra: Vec<(&str, &str)> = Vec::new();
            if !passkit.is_empty() {
                extra.push(("X86SIM_ENABLE_PASSKIT", &passkit));
            }
            if !keep_daemons.is_empty() {
                extra.push(("X86SIM_KEEP_DAEMONS", &keep_daemons));
            }
            service(&self.cfg, st, "jetsam", &["jetsam".as_ref()], &extra);
        }
        if self.cfg.var("X86SIM_MDNS") != "0" {
            service(&self.cfg, st, "mdnsresponder", &["mdnsresponder".as_ref(), &os(&st.join("mDNSResponder"))], &[]);
        }
        // generativeexperiencesd keeps the host model's availability in /var/mobile/Library/AppleIntelligencePlatform by
        // absolute path (on a Mac the host's, which it may not write): here it outlived the boot, and apps saw the model
        // available without the relay (ModelManagerError 1008 instead of modelNotReady)
        let _ = std::fs::remove_dir_all(prefix.join("var/mobile/Library/AppleIntelligencePlatform"));
        if !fm_mac.is_empty() {
            service(&self.cfg, st, "fmrelay", &["fmrelay".as_ref(), &os(&st.join("fmrelay.sock")), fm_mac.as_ref()], &[]);
        } else {
            // nor its availability cache from a boot with the relay (com.apple.gms.* in its domain and the global one)
            let prefs = dev.join("data/Library/Preferences");
            let _ = std::fs::remove_file(prefs.join("com.apple.gms.availability.plist"));
            let _ = prep::drop_prefs(&prefs.join(".GlobalPreferences.plist"), &[], Some("com.apple.gms."));
        }
        // Wait for host service sockets with 2ms polling (instead of 10ms) to minimize boot startup slack.
        for _ in 0..500 {
            if st.join("simaudio.sock").exists() && (self.cfg.var("X86SIM_MDNS") == "0" || st.join("mDNSResponder").exists()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// The command the container's shell runs (`darling shell sh -c`): the guest-side links (the photo library, DNS,
    /// the relay), the time zone, the os_log marker, then simhost with launchd_sim
    fn write_cmdfile(&self, root: &Path, dev: &Path, st: &Path, senv: &[String], fm_mac: &str) -> Result<PathBuf> {
        let mut pre = String::new();
        // mksimdevice seeds Apple's SampleContent into <device>/data/Media, while assetsd and Photos read
        // /var/mobile/Media inside Darling: linked when missing, empty, or a link (an older prefix's library is kept)
        std::fs::create_dir_all(dev.join("data/Media"))?;
        let media_src = sh_quote(&format!("{DV}{}/data/Media", dev.display()));
        pre += &format!(
            r#"mkdir -p /var/mobile; if [ -L /var/mobile/Media ]; then rm -f /var/mobile/Media; elif [ -d /var/mobile/Media ] && [ -z "$(ls -A /var/mobile/Media 2>/dev/null)" ]; then rmdir /var/mobile/Media; fi; [ -e /var/mobile/Media ] || ln -s {media_src} /var/mobile/Media; "#
        );
        if self.cfg.var("X86SIM_MDNS") != "0" {
            let mdns_src = sh_quote(&format!("{DV}{}/mDNSResponder", st.display()));
            pre += &format!("ln -sf {mdns_src} /var/run/mDNSResponder; ");
        }
        if !fm_mac.is_empty() {
            let fm_src = sh_quote(&format!("{DV}{}/fmrelay.sock", st.display()));
            pre += &format!("ln -sf {fm_src} /var/run/x86sim-fmrelay.sock; ");
        }
        // the phone's own time zone (x86sim timezone ZONE: <device>/timezone), else the host's (as a Mac's simulator)
        let host_tz = std::fs::canonicalize("/etc/localtime").ok().and_then(|p| p.to_string_lossy().split_once("/zoneinfo/").map(|(_, z)| z.to_string()));
        let own = std::fs::read_to_string(dev.join("timezone")).ok().map(|s| s.trim().to_string()).filter(|z| !z.is_empty() && Path::new("/usr/share/zoneinfo").join(z).exists());
        if let Some(tz) = own.or(host_tz).filter(|z| Path::new("/usr/share/zoneinfo").join(z).is_file()) {
            let tz_src = sh_quote(&format!("/usr/share/zoneinfo/{tz}"));
            pre += &format!("ln -sf {tz_src} /private/etc/localtime; ");
        }
        // Inv 148: default X86SIM_OS_LOG=off silences system daemons (avoiding diagnosticd/logd firehose storms during
        // interactive typing/focus) while keeping installed apps' OSLogStore working; X86SIM_OS_LOG=on restores full
        // daemon logging; X86SIM_OS_LOG=none silences installed apps as well (libsimshim reads these markers in the
        // container). Made from inside, once Darling has the prefix: a host-side file in a new device's prefix stops its
        // initialization.
        pre += match self.cfg.var("X86SIM_OS_LOG").as_str() {
            "none" => ": > /private/var/tmp/x86sim-os-log-off; : > /private/var/tmp/x86sim-os-log-none; ",
            "on" | "1" | "all" => "rm -f /private/var/tmp/x86sim-os-log-off /private/var/tmp/x86sim-os-log-none; ",
            _ => ": > /private/var/tmp/x86sim-os-log-off; rm -f /private/var/tmp/x86sim-os-log-none; ",
        };
        // Platforms 1: tvOS / watchOS launchd_sim has only the system domain, which stays in bootstrap mode until the
        // host's MIG 700: simhost sends it. A64_BOOTSTRAP_DONE=1: on iOS too.
        if self.platform != "ios" || self.cfg.var("A64_BOOTSTRAP_DONE") == "1" {
            pre += "SIMHOST_BOOTSTRAP_DONE=1 ";
        }
        let envs: String = senv.iter().map(|l| format!("{} ", sh_quote(l))).collect();
        let simhost_bin = sh_quote(&format!("{DV}{}/host/simhost/simhost", root.display()));
        let launchd_bin = sh_quote(&format!("{DV}{}/sbin/launchd_sim", self.runtime.display()));
        let boot_plist = sh_quote(&format!("{DV}{}/data/var/run/launchd_bootstrap.plist", dev.display()));
        let cmd = format!(
            "{pre}exec {simhost_bin} /usr/bin/env {envs}{} {launchd_bin} {boot_plist}\n",
            self.cfg.var("A64_ENV"),
        );
        let f = st.join("simhost.cmd");
        std::fs::write(&f, cmd)?;
        Ok(f)
    }

    /// The container, in the scope (container::scope), at the highest OOM score (inherited by darlingserver and every
    /// guest): in a host-wide OOM the kernel takes a guest process (one its launchd restarts), not the shared mtlvk
    /// (2026-11-15: an OOM during parallel boots killed the iphone-duo's mtlvk and every phone rendering through it lost
    /// Metal until rebooted). A64_KEEP=1: it runs up to a day, else SECS + 5 s.
    fn start_container(&self, st: &Path, prefix: &Path, cmdfile: &Path, hot: &str) -> Result<()> {
        let timeout = if self.keep { 86400 } else { self.secs + 5 };
        let me = crate::aot::bin();
        let argv = [me.as_os_str(), "ctl".as_ref(), "boot".as_ref(), "inner".as_ref()];
        let unit = format!("x86sim-{}", std::process::id());
        let booting = self.cfg.or("A64_BOOTWATCH", "1") == "1";
        let mut c = container::scope(&|k| self.cfg.var(k), &unit, &argv, booting);
        container::record_scope(st, &unit);
        let log = std::fs::File::create(st.join("lsim.out"))?;
        c.env_clear().envs(&self.cfg.env).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
        let t = timeout.to_string();
        for (k, v) in
            [("DPREFIX", &*prefix.to_string_lossy()), ("X86SIM_DARLING", &self.cfg.var("X86SIM_DARLING")), ("A64_TIMEOUT", &t), ("A64_CMDFILE", &cmdfile.to_string_lossy()), ("A64_PREFETCH_HOT", hot)]
        {
            c.env(k, v);
        }
        // Inv 160/168: darlingserver's busy-spin loops (both unconditional DSERVER_SPIN_US and
        // burst-only DSERVER_BURST_SPIN_US) add +1.5%..+5.1% core CPU on 4-vCPU runners without
        // reducing KBD Bucket B/C stalls; default both to 0 unless explicitly overridden while
        // keeping Wave B reply batching, inline cmsg, and buffer pooling active.
        if !self.cfg.env.contains_key("DSERVER_SPIN_US") {
            c.env("DSERVER_SPIN_US", "0");
        }
        if !self.cfg.env.contains_key("DSERVER_BURST_SPIN_US") {
            c.env("DSERVER_BURST_SPIN_US", "0");
        }
        // Under WSL2 Hyper-V virtualized futexes, darlingserver's inline cmsg path spins on
        // high-vCPU hosts and induces UI hitches; default DSERVER_INLINE=0 when running inside
        // WSL2 unless explicitly configured by the user (darwinkit#48).
        if !self.cfg.env.contains_key("DSERVER_INLINE") && is_wsl2_kernel() {
            c.env("DSERVER_INLINE", "0");
        }
        spawn_detached(&mut c, false, true).context("starting the container")?;
        Ok(())
    }

    /// Speed 18: once the phone is idle, AOT cache upkeep (x86sim aot maintain: an image for the current placement from
    /// the chunks that are up to date, then the cleanup of what nothing uses), then the image checked against this
    /// runtime / placement / codegen (<state>/aot-status.txt, the launcher offers the rebuild). A missing image, one a
    /// translator update made stale, or one far smaller than planned is rebuilt at once (2 builders, nice 19, idle
    /// IO); X86SIM_AOT_AUTOUPDATE=1 also a partly stale one, =0 never; X86SIM_NO_AUTO_AOT=1 skips upkeep completely.
    /// RAM 14: the programs running then are this runtime's residents, ranked higher for the image (hot.rs
    /// RESIDENT_WEIGHT): the union over boots.
    fn aot_upkeep(&self, dev: &Path, st: &Path, prefix: &Path, jc: &Path) -> Option<std::thread::JoinHandle<()>> {
        let no_auto = self.cfg.var("X86SIM_NO_AUTO_AOT");
        if !aot_upkeep_enabled(&no_auto) {
            return None;
        }
        // On ephemeral CI runners, deferring aot_upkeep out of the cold-boot/benchmark window avoids ~7 CPU s + GBs of IO
        // colliding at t=90s unless explicitly opted in via X86SIM_AOT_AUTOUPDATE=1 or X86SIM_AOT_UPKEEP_DELAY_S (#533).
        if std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true")
            && self.cfg.var("X86SIM_AOT_AUTOUPDATE") != "1"
            && !self.cfg.is_set("X86SIM_AOT_UPKEEP_DELAY_S")
        {
            return None;
        }
        let aot = crate::aot::bin();
        if !is_exec(&aot) {
            return None;
        }
        // the installed translator must key its cache as x86sim aot names the image (core key.rs): said at once
        if let Some(w) = crate::key::translator_mismatch() {
            warn!("NO AOT IMAGE for this phone's processes: {w}");
        }
        let (dev, st, prefix, jc, env) = (dev.to_path_buf(), st.to_path_buf(), prefix.to_path_buf(), jc.to_path_buf(), self.cfg.env.clone());
        let au = self.cfg.or("X86SIM_AOT_AUTOUPDATE", "translator");
        let delay_s: u64 = self.cfg.or("X86SIM_AOT_UPKEEP_DELAY_S", "300").parse().unwrap_or(300);
        Some(std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(delay_s));
            // Launch 1: only once the phone is idle (its scope used under half a core over 5 s; at most 5 min more): the
            // check reads the image, its index and every training profile (~7 CPU s, GBs of IO) and landed in the
            // middle of any app opened ~1.5 min after boot
            let Some(ds_pid) = container::darlingserver(&prefix) else { return };
            let stat = Proc(ds_pid).cgroup().map(|cg| format!("/sys/fs/cgroup{cg}/cpu.stat"));
            let usage = || stat.as_ref().and_then(|s| std::fs::read_to_string(s).ok()?.lines().find_map(|l| l.strip_prefix("usage_usec ")?.trim().parse::<u64>().ok()));
            for _ in 0..60 {
                if !proc::is(ds_pid, "darlingserver") {
                    return;
                }
                let Some(u0) = usage() else { break };
                std::thread::sleep(Duration::from_secs(5));
                if usage().unwrap_or(u0).saturating_sub(u0) < 2_500_000 {
                    break;
                }
            }
            if !proc::is(ds_pid, "darlingserver") {
                return;
            }
            if jc.join("aot").is_dir() {
                let f = jc.join("aot/resident.txt");
                let sock = format!("__mldr_sockpath={}/.darlingserver.sock", prefix.display());
                let mut names: std::collections::BTreeSet<String> = std::fs::read_to_string(&f).unwrap_or_default().lines().map(str::to_string).collect();
                names.extend(Proc::all().filter(|p| p.env().contains(&sock)).filter_map(|p| p.argv().first()?.rsplit('/').next().map(str::to_string)));
                let tmp = f.with_extension(format!("txt.{}", std::process::id()));
                if std::fs::write(&tmp, names.into_iter().filter(|n| !n.is_empty()).map(|n| n + "\n").collect::<String>()).is_ok() {
                    let _ = std::fs::rename(&tmp, &f);
                }
            }
            let run = |args: &[&str], log: &str| {
                let Ok(out) = std::fs::File::create(st.join(log)) else { return };
                let Ok(out2) = out.try_clone() else { return };
                let mut c = Command::new("nice");
                c.args(["-n", "19", "ionice", "-c", "3"]).arg(&aot).arg("aot").arg("--jc").arg(&jc).arg("--device").arg(&dev).args(args);
                // #625/#592: ensure upkeep terminates if the boot process exits (x86sim stop sends SIGTERM)
                let boot_pid = std::process::id();
                // SAFETY: async-signal-safe libc calls between fork and exec
                unsafe {
                    c.pre_exec(move || {
                        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                        if libc::getppid() as u32 != boot_pid {
                            libc::raise(libc::SIGTERM);
                        }
                        Ok(())
                    });
                }
                let _ = c.env_clear().envs(&env).stdin(Stdio::null()).stdout(out2).stderr(out).status();
            };
            run(&["maintain"], "aot-maintain.log");
            run(&["status"], "aot-status.txt");
            let status = std::fs::read_to_string(st.join("aot-status.txt")).unwrap_or_default();
            if aot_should_autoupdate(&no_auto, &au, &status) {
                run(&["update", "--workers", "2"], "aot-update.log");
            }
        }))
    }

    /// Speed 11/14: what this boot's processes mapped, for the next boot's prefetch: prefetch.early = the pages present
    /// up to A64_PREFETCH_EARLY_SECS (default 24, ~home), snapshotted every 3 s and saved by first-touch time (also every
    /// other mapped file of the runtime, the jitcache dir and the darling prefix: what the boot otherwise faults in at
    /// the scope's 40 MB/s); prefetch.hot = everything mapped 60 s in (read after, capped)
    fn prefetch_record(&self, root: &Path, dev: &Path, st: &Path, jc: &Path) -> std::thread::JoinHandle<()> {
        let cache = self.runtime.join("System/Library/Caches/com.apple.dyld");
        let mut files: Vec<String> = std::fs::read_dir(&cache)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("dyld_sim_shared_cache_arm64"))
            .map(|e| e.path().to_string_lossy().into_owned())
            .collect();
        files.extend(
            std::fs::read_dir(jc)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.to_string_lossy().ends_with(".map") || p.to_string_lossy().ends_with(".map.idx"))
                .map(|p| p.to_string_lossy().into_owned()),
        );
        files.sort();
        let mut early = files.clone();
        early.extend([format!("{}/", self.runtime.display()), format!("{}/", jc.display()), format!("{}/", root.join("darling-prefix").display())]);
        let secs: f64 = self.cfg.or("A64_PREFETCH_EARLY_SECS", "24").parse().unwrap_or(24.0);
        let inst = crate::instance::load(dev);
        let st = st.to_path_buf();
        std::thread::spawn(move || {
            let _c = crate::log::component("prefetch");
            // SAFETY: plain libc calls on this thread
            unsafe { libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as u32, 19) };
            let e = crate::services::prefetch::record_seq_for(&st.join("prefetch.early").to_string_lossy(), secs, 3.0, &early, Some(&inst));
            std::thread::sleep(Duration::from_secs_f64((60.0 - secs).max(0.0)));
            let h = crate::services::prefetch::record_for(&st.join("prefetch.hot").to_string_lossy(), &files, Some(&inst));
            if let Some(err) = e.err().or(h.err()) {
                warn!("{err}");
            }
        })
    }
}

/// Prefix-only setup run in parallel with `gpu_helper`: clears stale marks, rotates translator logs,
/// heals Darling pieces, configures host daemons/bundles, and seeds network extension preferences.
fn prepare_prefix_dir(root: &Path, prefix: &Path, runtime: &Path, lower: &Path, heal: &str, host_daemons_mode: &str) {
    let run = prefix.join("private/var/run");
    for m in ["x86sim-suspended", "x86sim-jetsam", "x86sim-iopol"] {
        let _ = std::fs::remove_dir_all(run.join(m)).or_else(|_| std::fs::remove_file(run.join(m)));
    }
    let _ = std::fs::remove_file(run.join("x86sim-unsupported.log"));
    let tl = prefix.join("private/var/tmp/x86sim-a64");
    if tl.is_dir() {
        let prev = prefix.join("private/var/tmp/x86sim-a64.prev");
        let _ = std::fs::remove_dir_all(&prev);
        let _ = std::fs::rename(&tl, &prev);
        let _ = std::fs::create_dir_all(&tl);
    }
    if heal != "0" {
        prep::heal(root, lower, prefix, heal == "force");
    }
    let r = if host_daemons_mode == "all" {
        std::fs::read_dir(prefix.join("System/Library/LaunchDaemons"))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "plist"))
            .for_each(|e| drop(std::fs::remove_file(e.path())));
        Ok(())
    } else {
        prep::host_daemons(lower, prefix)
    };
    let r = r.and_then(|_| prep::host_bundles(runtime, prefix, lower, root));
    let r = r.and_then(|_| prep::network_extension(&prefix.join("Library/Preferences/com.apple.networkextension.plist")));
    if let Err(e) = r {
        warn!("prefix: {e:#}");
    }
}

fn is_exec(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// launchd_sim's log as of SECS into the boot (its "failed lookup" / repeat lines left out), in the state dir
fn copy_launchd_log(src: &Path, dst: &Path) {
    let t = std::fs::read_to_string(src).unwrap_or_default();
    let _ = std::fs::write(dst, t.lines().filter(|l| !l.contains("failed lookup") && !l.contains("Last log repeated")).map(|l| format!("{l}\n")).collect::<String>());
}

/// SECS into the boot: what launchd spawned and saw exit, launchd_sim's last lines, the container's scope
fn summary(st: &Path, prefix: &Path) {
    let log = std::fs::read_to_string(st.join("launchd.log")).unwrap_or_default();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for l in log.lines().filter(|l| ["Successfully spawned", "exited due", "exited with"].iter().any(|k| l.contains(k))) {
        // "<date> <time> ... [pid] ... because ..., ran for ..." -> the job and what happened
        let l = l.splitn(3, ' ').nth(2).unwrap_or(l).replace("<Notice>: ", "");
        let s = l.split(" because").next().unwrap_or(&l).split(", ran for").next().unwrap_or("");
        // without the pids ("[123]")
        let mut parts = s.split('[');
        let mut s = parts.next().unwrap_or("").to_string();
        for p in parts {
            match p.split_once(']') {
                Some((n, rest)) if n.bytes().all(|c| c.is_ascii_digit()) => s += rest,
                _ => s += &format!("[{p}"),
            }
        }
        *counts.entry(s.chars().take(132).collect()).or_default() += 1;
    }
    println!("== spawns/exits");
    counts.iter().for_each(|(l, n)| println!("{n:7} {l}"));
    println!("== lsim.out (tail)");
    let lsim = std::fs::read_to_string(st.join("lsim.out")).unwrap_or_default();
    lsim.lines().rev().take(5).collect::<Vec<_>>().iter().rev().for_each(|l| println!("{l}"));
    if let Some(cg) = container::darlingserver(prefix).and_then(|d| Proc(d).cgroup()) {
        let r = |f: &str| std::fs::read_to_string(format!("/sys/fs/cgroup{cg}/{f}")).unwrap_or_default().trim().to_string();
        println!("== scope {}: memory.current={} memory.max={}", cg.rsplit('/').next().unwrap_or(""), r("memory.current"), r("memory.max"));
    }
}

/// `x86sim ctl boot scope [--device DIR] CMD...`: CMD in the systemd scope a boot of DIR would get (its own caps, then
/// the configuration's), as this process (the scope's unit: x86sim-<pid>)
pub fn scope_cli(dev: Option<&Path>, cmd: &[String]) -> Result<i32> {
    anyhow::ensure!(!cmd.is_empty(), "x86sim ctl boot scope [--device DIR] CMD...");
    let cfg = Cfg::load(&dev.map(crate::limits::device_vars).unwrap_or_default())?;
    let argv: Vec<&std::ffi::OsStr> = cmd.iter().map(|s| s.as_ref()).collect();
    Err(container::scope(&|k| cfg.var(k), &format!("x86sim-{}", std::process::id()), &argv, false).env_clear().envs(&cfg.env).exec().into())
}

fn is_wsl2_version(proc_version: &str) -> bool {
    let lower = proc_version.to_ascii_lowercase();
    lower.contains("microsoft") || lower.contains("wsl")
}

fn is_wsl2_kernel() -> bool {
    if Path::new("/proc/sys/fs/binfmt_misc/WSLInterop").exists() {
        return true;
    }
    std::fs::read_to_string("/proc/version").is_ok_and(|v| is_wsl2_version(&v))
}

fn aot_upkeep_enabled(no_auto_aot: &str) -> bool {
    no_auto_aot != "1"
}

fn aot_should_autoupdate(no_auto_aot: &str, autoupdate: &str, status: &str) -> bool {
    if !aot_upkeep_enabled(no_auto_aot) {
        return false;
    }
    let stale = status.lines().any(|l| (l.starts_with("image ") && l.ends_with("(missing)")) || l.contains("[translator update") || l.starts_with("warning: the image holds"));
    (autoupdate == "1" && status.contains("need rebuilding")) || (autoupdate == "translator" && stale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wsl2_version_detection() {
        assert!(is_wsl2_version("Linux version 6.6.87.2-microsoft-standard-WSL2 (root@build)"));
        assert!(is_wsl2_version("Linux version 6.12.5-WSL2-custom"));
        assert!(!is_wsl2_version("Linux version 6.8.0-1017-azure (buildd@lcy02-amd64-001)"));
        assert!(!is_wsl2_version("Linux version 6.12.10-arch1-1"));
    }

    #[test]
    fn aot_upkeep_honors_no_auto_aot() {
        assert!(!aot_upkeep_enabled("1"));
        assert!(aot_upkeep_enabled(""));
        assert!(aot_upkeep_enabled("0"));
        assert!(!aot_should_autoupdate("1", "translator", "image foo (missing)\n"));
        assert!(!aot_should_autoupdate("1", "1", "need rebuilding\n"));
        assert!(!aot_should_autoupdate("", "0", "image foo (missing)\n"));
        assert!(aot_should_autoupdate("", "translator", "image foo (missing)\n"));
        assert!(aot_should_autoupdate("", "translator", "chunk bar [translator update]\n"));
        assert!(!aot_should_autoupdate("", "translator", "image foo ok\n"));
        assert!(aot_should_autoupdate("", "1", "need rebuilding\n"));
    }

    #[test]
    fn cleanup_and_sweep_reclaim_dev_shm_symlinks_and_orphaned_rings() {
        let root = std::env::temp_dir().join(format!("x86sim-ring-clean-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let rdir = root.join("run");
        let shm = root.join("shm");
        std::fs::create_dir_all(&rdir).unwrap();
        std::fs::create_dir_all(&shm).unwrap();

        // Stopped device's primary + secondary rings + /dev/shm symlinks are removed completely.
        let r_stopped = rdir.join("x86sim-a64-dead-simfb.ring");
        let r_stopped_1 = rdir.join("x86sim-a64-dead-simfb-1.ring");
        std::fs::write(&r_stopped, b"ring").unwrap();
        std::fs::write(&r_stopped_1, b"ring1").unwrap();
        std::os::unix::fs::symlink(&r_stopped, shm.join("x86sim-a64-dead-simfb.ring")).unwrap();
        std::os::unix::fs::symlink(&r_stopped_1, shm.join("x86sim-a64-dead-simfb-1.ring")).unwrap();
        cleanup_ring_files(&r_stopped, &shm);
        assert!(!r_stopped.exists() && !r_stopped_1.exists());
        assert!(std::fs::symlink_metadata(shm.join("x86sim-a64-dead-simfb.ring")).is_err());
        assert!(std::fs::symlink_metadata(shm.join("x86sim-a64-dead-simfb-1.ring")).is_err());

        // Orphan sweeper reclaims crashed rings & dangling /dev/shm symlinks while sparing live devices.
        let r_live = rdir.join("x86sim-a64-live-simfb.ring");
        let r_zombie = rdir.join("x86sim-a64-zombie-simfb.ring");
        let r_zombie_0 = rdir.join("x86sim-a64-zombie-simfb-0.ring");
        let unrelated = rdir.join("other-file.ring");
        std::fs::write(&r_live, b"live").unwrap();
        std::fs::write(&r_zombie, b"zombie").unwrap();
        std::fs::write(&r_zombie_0, b"zombie0").unwrap();
        std::fs::write(&unrelated, b"keep").unwrap();
        std::os::unix::fs::symlink(&r_live, shm.join("x86sim-a64-live-simfb.ring")).unwrap();
        std::os::unix::fs::symlink(rdir.join("missing.ring"), shm.join("x86sim-a64-dangling-simfb.ring")).unwrap();

        let active = HashSet::from(["x86sim-a64-live-simfb.ring".to_string()]);
        let swept = sweep_orphaned_rings(&rdir, &shm, &active);
        assert_eq!(swept, 3);
        assert!(r_live.exists());
        assert!(shm.join("x86sim-a64-live-simfb.ring").exists());
        assert!(unrelated.exists());
        assert!(!r_zombie.exists() && !r_zombie_0.exists());
        assert!(std::fs::symlink_metadata(shm.join("x86sim-a64-dangling-simfb.ring")).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn release_boot_claim_once_is_idempotent() {
        let flag = AtomicBool::new(false);
        let dummy = Path::new("/tmp/nonexistent-x86sim-claim-test");
        assert!(release_boot_claim_once(dummy, -1, &flag));
        assert!(!release_boot_claim_once(dummy, -1, &flag));
    }
}
