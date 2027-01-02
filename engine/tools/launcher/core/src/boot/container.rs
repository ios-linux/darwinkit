//! A phone's Darling container: its systemd scope, the start inside it, and its stop.
//!
//! Only this prefix's container is stopped. Its launchers (darling shell, and the `timeout` holding it) are found by
//! their command line (this device's path, this state dir, or tests/arm64/run.sh's a64home in this prefix), so the
//! x86_64 container's and the AOT builders' are never touched. Then darling shutdown, then a sweep of what it misses:
//! darling shutdown SIGKILLs darlingserver and the first entry of /proc/<darlingserver>/task/<main>/children only, and
//! launchd is often not a child of the main thread, so launchd -- pid 1 of the container's pid namespace -- survived,
//! reparented to the session's subreaper, with every daemon and app of the old boot under it. All of these run as the
//! user: plain kill works where sudo is not available.
use super::proc::{self, Proc};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

/// The darlingserver of `prefix` (its argv: darlingserver <prefix> ...)
pub fn darlingserver(prefix: &Path) -> Option<u32> {
    Proc::all().find(|p| p.comm() == "darlingserver" && p.argv().get(1).is_some_and(|a| Path::new(a) == prefix)).map(|p| p.0)
}

/// The launchers of a phone's container (darling shell, and the `timeout` holding one): processes whose argv has the
/// darling binary and names this device's or state dir's files, or tests/arm64/run.sh's a64home. The a64home match only
/// for launchers of this prefix (their DPREFIX): the AOT builders run tests/arm64/run.sh in the shared test prefix
/// (a64testprefix) and every phone boot or stop killed them, mid-build, and once while one was starting that
/// container, which left its darlingserver without .init.pid: every AOT build after it refused to start (2026-11-29).
/// A launcher whose environment cannot be read (a setuid one) is matched as before.
pub fn launchers(darling: &Path, dev: &Path, st: &Path, prefix: &Path) -> Vec<u32> {
    let (dev, st, darling) = (format!("{}/", dev.display()), format!("{}/", st.display()), darling.to_string_lossy());
    Proc::all()
        .filter(|p| {
            let argv = p.argv();
            if !argv.iter().any(|a| *a == darling) {
                return false;
            }
            if argv.iter().any(|a| a.contains(&dev) || a.contains(&st)) {
                return true;
            }
            argv.iter().any(|a| a.contains("/a64home")) && p.var("DPREFIX").is_none_or(|d| d.is_empty() || Path::new(&d) == prefix)
        })
        .map(|p| p.0)
        .collect()
}

/// This prefix's darlingserver and the pid-1 launchd of its namespace (Darling processes run under mldr; this
/// prefix's when its mount table has the prefix overlay mounted at exactly the prefix; mountinfo escapes spaces as `\040`)
fn leftovers(prefix: &Path) -> Vec<u32> {
    let pre = prefix.to_string_lossy();
    let pre_mi = pre.replace('\\', "\\134").replace(' ', "\\040").replace('\t', "\\011");
    Proc::all()
        .filter(|p| match p.comm().as_str() {
            "darlingserver" => p.argv().get(1).is_some_and(|a| *a == pre),
            "mldr" => p.status("NSpid").is_some_and(|v| v.split_whitespace().last() == Some("1")) && p.mountinfo().lines().any(|l| l.split(' ').nth(4) == Some(pre_mi.as_str())),
            _ => false,
        })
        .map(|p| p.0)
        .collect()
}

/// Stops the phone's container (its launchers, earlier boots of this device, darling shutdown, the leftovers)
pub fn stop(darling: &Path, dev: &Path, st: &Path, prefix: &Path) {
    // Mark intentional stop before signalling launchers or darling shutdown so bootwatch does not
    // misclassify an explicit `x86sim stop` as a mid-boot container crash (darwinkit#105).
    if dev.is_dir() {
        let _ = crate::devlife::atomic_write(&crate::bootwatch::stopping_marker(dev), b"stopping\n");
    }
    let pids = launchers(darling, dev, st, prefix);
    if !pids.is_empty() {
        let mut need_sudo = Vec::new();
        for &p in &pids {
            // SAFETY: kill(2) with SIGKILL has no memory preconditions.
            let rc = unsafe { libc::kill(p as libc::pid_t, libc::SIGKILL) };
            if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) {
                need_sudo.push(p);
            }
        }
        // Only invoke cached sudo when a setuid darling launcher refused our unprivileged signal (EPERM).
        if !need_sudo.is_empty() {
            let _ = Command::new("sudo").args(["-n", "kill", "-9"]).args(need_sudo.iter().map(u32::to_string)).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
    }
    // an earlier boot of this device (its 90 s AOT check, its watcher) outlived the stop and the launcher showed the
    // phone "starting" while one ran: those of this device end (not this process), with their children but an mtlvk
    let me = std::process::id();
    let mut earlier_boots: Vec<u32> = Vec::new();
    for b in super::boots().into_iter().filter(|b| b.pid != me && proc::same_path(&b.device, dev)) {
        earlier_boots.push(b.pid);
        for c in Proc::all().filter(|c| c.ppid() == b.pid && c.comm() != "mtlvk") {
            proc::kill(c.0, libc::SIGTERM);
        }
        proc::kill(b.pid, libc::SIGTERM);
    }
    let stopped_earlier_boot = !earlier_boots.is_empty();
    if stopped_earlier_boot {
        let deadline = std::time::Instant::now() + Duration::from_millis(1500);
        while std::time::Instant::now() < deadline {
            earlier_boots.retain(|&p| Proc(p).alive());
            if earlier_boots.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        for p in earlier_boots {
            if Proc(p).alive() {
                proc::kill(p, libc::SIGKILL);
            }
        }
    }
    // Fast path for an ALREADY-INITIALIZED, stopped prefix: skip spawning `darling shutdown` and polling.
    // Never skip on a virgin/uninitialized prefix: `darling shutdown` initializes the prefix before
    // `Boot::write_prefix` writes LaunchDaemons/Preferences into it; skipping it left a non-empty
    // uninitialized prefix that Darling refused to overwrite (`refusing to overwrite it`).
    let initialized = prefix.join("Volumes").is_dir() && prefix.join("private/etc").is_dir();
    if initialized
        && pids.is_empty()
        && !stopped_earlier_boot
        && !prefix.join(".init.pid").exists()
        && !prefix.join(".darlingserver.sock").exists()
        && leftovers(prefix).is_empty()
    {
        return;
    }
    let _ = crate::devlife::run_within(Command::new(darling).arg("shutdown").env("DPREFIX", prefix).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()), Duration::from_secs(30));
    for i in 0..50 {
        let left = leftovers(prefix);
        if left.is_empty() {
            break;
        }
        if i == 0 || i == 19 {
            tracing::info!("ending leftover container processes of {}: {left:?}", prefix.display());
        }
        left.iter().for_each(|p| proc::kill(*p, libc::SIGKILL));
        std::thread::sleep(Duration::from_millis(100));
    }
    // its scope's join loop polls on for up to 3 s: erase / clone right after a stop found the phone still starting
    for p in Proc::all().filter(|p| p.comm() == "x86sim-ctl" && p.argv().get(1..4).is_some_and(|a| a == ["ctl", "boot", "join"]) && p.var("DPREFIX").is_some_and(|d| Path::new(&d) == prefix)) {
        proc::kill(p.0, libc::SIGTERM);
    }
    let init = prefix.join(".init.pid");
    if proc::pidfile(&init).is_none_or(|p| !Proc(p).alive()) {
        let _ = std::fs::remove_file(init);
        let _ = std::fs::remove_file(prefix.join(".darlingserver.sock"));
    }
}

/// `argv` in a systemd user scope with a disk read/write cap and low IO/CPU weight (cli/lib/config.sh's limits: the
/// device's own values, then x86sim.env / limits.env). A cold boot re-reads the runtime from disk whenever the page
/// cache was evicted (~185 MB/s uncapped), which stalls the rest of the desktop; every process the stack spawns stays
/// in the scope. X86SIM_IO_MAX bytes/s (default 40M; 0 = no scope), X86SIM_IO_IOPS (4000), X86SIM_IO_DEV (default:
/// the block device holding the repo), X86SIM_CPU_WEIGHT (40; desktop apps are 100), X86SIM_CPU_QUOTA (e.g. 400%),
/// X86SIM_MEM_MAX. Every scope goes under x86sim.slice, whose MemoryMax is X86SIM_TOTAL_MEM_MAX (set again at each boot,
/// so a change applies to the devices already running). X86SIM_DEVICE_SWAP (auto|on|off): may the devices' memory go
/// to swap (core limits::device_swap: zram yes, a disk no). Delegate=yes: the scope owns its controllers so the
/// cgroup.procs joins below work. Without a systemd user manager the command runs as it is, uncapped.
/// `booting`: lifts boot disk caps (`X86SIM_IO_BOOT_MAX`, default `400M`, and `X86SIM_IO_BOOT_IOPS`, default `40000`)
/// on both desktop and headless hosts until Home, when `settle_io` restores steady `X86SIM_IO_MAX` / `X86SIM_IO_IOPS`
/// (`X86SIM_IO_BOOT_MAX=steady|0` opts out; #627/#709/Wave P E8).
pub fn scope(var: &dyn Fn(&str) -> String, unit: &str, argv: &[&std::ffi::OsStr], booting: bool) -> Command {
    let io = io_max(var);
    let plain = || {
        let mut c = Command::new(argv[0]);
        c.args(&argv[1..]);
        c
    };
    if io == "0" {
        return plain();
    }
    if !crate::sim::user_systemd() {
        if ["X86SIM_MEM_MAX", "X86SIM_CPU_QUOTA", "X86SIM_TOTAL_MEM_MAX"].iter().any(|k| !var(k).is_empty()) {
            tracing::warn!("no systemd user manager: X86SIM_MEM_MAX / X86SIM_CPU_QUOTA / X86SIM_TOTAL_MEM_MAX not applied (no disk IO cap either)");
        }
        return plain();
    }
    let swap = if crate::limits::device_swap(&var("X86SIM_DEVICE_SWAP")).0 { "infinity" } else { "0" };
    let ctl = |props: &[String]| {
        let _ = Command::new("systemctl").args(["--user", "set-property", "--runtime", "x86sim.slice"]).args(props).stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success());
    };
    let total = var("X86SIM_TOTAL_MEM_MAX");
    if !total.is_empty() {
        ctl(&[format!("MemoryMax={total}"), format!("MemorySwapMax={swap}")]);
    } else {
        ctl(&["MemoryMax=infinity".into(), "MemorySwapMax=infinity".into()]);
    }
    let dev = io_dev(var);
    let iops = if booting { io_boot_iops(var) } else { io_iops(var) };
    let weight = Some(var("X86SIM_CPU_WEIGHT")).filter(|v| !v.is_empty()).unwrap_or_else(|| "40".into());
    let mut c = Command::new("systemd-run");
    c.args(["--user", "--scope", "--quiet", "--collect", &format!("--unit={unit}"), "--slice=x86sim.slice", "-p", "Delegate=yes"]);
    let mut p = |kv: String| {
        c.args(["-p", &kv]);
    };
    if !var("X86SIM_CPU_QUOTA").is_empty() {
        p(format!("CPUQuota={}", var("X86SIM_CPU_QUOTA")));
    }
    p("IOWeight=10".into());
    p(format!("CPUWeight={weight}"));
    let rate = if booting { io_boot_max(var) } else { io };
    if dev.starts_with("/dev/") {
        for kv in io_cap(&dev, &rate) {
            p(kv);
        }
        p(format!("IOReadIOPSMax={dev} {iops}"));
    }
    if !var("X86SIM_MEM_MAX").is_empty() {
        p(format!("MemoryMax={}", var("X86SIM_MEM_MAX")));
    }
    p(format!("MemorySwapMax={swap}"));
    c.arg("--").args(argv);
    c
}

fn io_max(var: &dyn Fn(&str) -> String) -> String {
    Some(var("X86SIM_IO_MAX")).filter(|v| !v.is_empty()).unwrap_or_else(|| "40M".into())
}

fn io_iops(var: &dyn Fn(&str) -> String) -> String {
    Some(var("X86SIM_IO_IOPS")).filter(|v| !v.is_empty()).unwrap_or_else(|| "4000".into())
}

fn io_cap(dev: &str, rate: &str) -> [String; 2] {
    [format!("IOReadBandwidthMax={dev} {rate}"), format!("IOWriteBandwidthMax={dev} {rate}")]
}

fn lifted(lift: &str, steady: String) -> String {
    match (crate::limits::size_mb(lift), crate::limits::size_mb(&steady)) {
        _ if lift.is_empty() => steady,
        (Some(l), Some(s)) if s > l => steady,
        _ => lift.into(),
    }
}

/// Cap while booting (Wave P / E8): defaults to `400M` on BOTH desktop and headless hosts during
/// the boot window so cold dyld-cache / AOT reads aren't throttled to 40 MB/s, then `settle_io`
/// restores steady `X86SIM_IO_MAX` as soon as Home is reached. Set `X86SIM_IO_BOOT_MAX=0` or
/// `steady` to disable the boot lift explicitly.
pub(crate) fn io_boot_max(var: &dyn Fn(&str) -> String) -> String {
    let raw = var("X86SIM_IO_BOOT_MAX");
    let effective = match raw.trim() {
        "" => "400M".to_string(),
        "0" | "steady" | "off" => String::new(),
        other => other.to_string(),
    };
    lifted(&effective, io_max(var))
}

/// Read IOPS cap while booting: lifts to `40000` (or `X86SIM_IO_BOOT_IOPS`) alongside `io_boot_max`
/// unless boot lift is disabled, then `settle_io` restores steady `X86SIM_IO_IOPS` (`4000`) at Home.
pub(crate) fn io_boot_iops(var: &dyn Fn(&str) -> String) -> String {
    let steady = io_iops(var);
    if matches!(var("X86SIM_IO_BOOT_MAX").trim(), "0" | "steady" | "off") {
        return steady;
    }
    let raw = var("X86SIM_IO_BOOT_IOPS");
    let effective = match raw.trim() {
        "" => "40000".to_string(),
        "0" | "steady" | "off" => String::new(),
        other => other.to_string(),
    };
    lifted(&effective, steady)
}

fn io_dev(var: &dyn Fn(&str) -> String) -> String {
    Some(var("X86SIM_IO_DEV")).filter(|v| !v.is_empty()).unwrap_or_else(|| {
        let out = Command::new("df").arg("--output=source").arg(crate::aot::repo_root()).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        out.lines().last().unwrap_or("").trim().to_string()
    })
}

/// Records the phone's systemd scope unit in `<st>/scope.unit` so `settle_io` and `lift_io` can tune it.
pub fn record_scope(st: &Path, unit: &str) {
    let _ = std::fs::write(st.join("scope.unit"), format!("{unit}.scope\n"));
}

pub fn scope_unit(st: &Path) -> Option<String> {
    std::fs::read_to_string(st.join("scope.unit")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Steady-state IO properties to apply once Home is reached (returns `None` when boot caps == steady caps or no scope).
pub fn settle_props(var: &dyn Fn(&str) -> String) -> Option<Vec<String>> {
    if !crate::sim::user_systemd() {
        return None;
    }
    settle_props_for(var, &io_dev(var))
}

fn settle_props_for(var: &dyn Fn(&str) -> String, dev: &str) -> Option<Vec<String>> {
    let io = io_max(var);
    let iops = io_iops(var);
    if io == "0" || !dev.starts_with("/dev/") {
        return None;
    }
    let mut props = Vec::new();
    if io_boot_max(var) != io {
        props.extend(io_cap(dev, &io));
    }
    if io_boot_iops(var) != iops {
        props.push(format!("IOReadIOPSMax={dev} {iops}"));
    }
    (!props.is_empty()).then_some(props)
}

fn set_props(unit: &str, props: &[String]) -> Command {
    let mut c = Command::new("systemctl");
    c.args(["--user", "set-property", "--runtime", unit]).args(props).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    c
}

/// Restores a phone scope's steady IO bandwidth cap once it reaches Home (#627/#709).
pub fn settle_io(unit: &str, props: &[String]) {
    if set_props(unit, props).status().is_ok_and(|s| s.success()) {
        tracing::debug!("{unit}: settled boot IO cap ({})", props.join(", "));
    }
}

/// Lifts a phone scope's disk cap to `X86SIM_IO_TEST_MAX` / `X86SIM_IO_TEST_IOPS` while a UI test holds `lock`,
/// spawning a detached `flock -x` restore so caps always return when the last test runner exits (#707).
#[allow(dead_code)]
pub fn lift_io(dev: &Path, st: &Path, lock: &Path) -> Option<(String, String)> {
    let unit = scope_unit(st)?;
    if !crate::sim::user_systemd() {
        return None;
    }
    let cfg = crate::config::source(None, &crate::limits::device_vars(dev)).ok()?;
    let var = |k: &str| cfg.all.get(k).cloned().unwrap_or_default();
    let (io, iops) = (io_max(&var), io_iops(&var));
    if io == "0" {
        return None;
    }
    let test_io = {
        let v = var("X86SIM_IO_TEST_MAX");
        if v.is_empty() { "400M".into() } else { v }
    };
    let test_iops = {
        let v = var("X86SIM_IO_TEST_IOPS");
        if v.is_empty() { "40000".into() } else { v }
    };
    let up = (lifted(&test_io, io.clone()), lifted(&test_iops, iops.clone()));
    if up == (io.clone(), iops.clone()) {
        return None;
    }
    let dev_blk = io_dev(&var);
    if !dev_blk.starts_with("/dev/") {
        return None;
    }
    let mk_props = |r: &str, ip: &str| {
        let mut p = io_cap(&dev_blk, r).to_vec();
        p.push(format!("IOReadIOPSMax={dev_blk} {ip}"));
        p
    };
    let set_back = set_props(&unit, &mk_props(&io, &iops));
    let mut back = Command::new("flock");
    back.arg("-x").arg(lock).arg(set_back.get_program()).args(set_back.get_args()).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if let Err(e) = proc::spawn_detached(&mut back, true, false) {
        tracing::warn!("{unit}: no disk cap lift for UI test (flock: {e})");
        return None;
    }
    if !set_props(&unit, &mk_props(&up.0, &up.1)).status().is_ok_and(|s| s.success()) {
        tracing::warn!("{unit}: could not lift disk cap for UI test");
        return None;
    }
    tracing::debug!("{unit}: disk cap {} / {} IOPS during UI test (restores to {} / {})", up.0, up.1, io, iops);
    Some(up)
}

/// Moves this phone's processes that run outside its scope into it (the one this process runs in), so MemoryMax
/// counts real guest RSS: its darlingserver (a first darling touch from elsewhere), its guests (SIMULATOR_UDID),
/// Darling's loaders (__mldr_sockpath, A64_DPREFIX) and host helpers (DPREFIX). Every phone's processes have
/// X86SIM_A64_*, and taking those pulled the other running phones into this scope (stopping this phone then killed
/// them too). A process that ends during the scan is skipped (issue #122).
pub fn join_scope(prefix: &Path, udid: &str) {
    use std::collections::HashSet;
    use std::os::unix::fs::MetadataExt;
    let Some(cg) = Proc(std::process::id()).cgroup() else { return };
    let procs = format!("/sys/fs/cgroup{cg}/cgroup.procs");
    let in_scope: HashSet<u32> = std::fs::read_to_string(&procs)
        .map(|s| s.lines().filter_map(|l| l.trim().parse::<u32>().ok()).collect())
        .unwrap_or_default();
    let my_uid = unsafe { libc::geteuid() };
    let pre = prefix.to_string_lossy();
    let want = [format!("DPREFIX={pre}"), format!("A64_DPREFIX={pre}"), format!("__mldr_sockpath={pre}/.darlingserver.sock"), format!("SIMULATOR_UDID={udid}")];
    let want = if udid.is_empty() { &want[..3] } else { &want[..] };
    for p in Proc::all() {
        if in_scope.contains(&p.0) {
            continue;
        }
        if std::fs::metadata(format!("/proc/{}", p.0)).ok().is_some_and(|m| m.uid() != my_uid) {
            continue;
        }
        let mine = (p.comm() == "darlingserver" && p.argv().get(1).is_some_and(|a| *a == pre)) || p.env().iter().any(|kv| want.contains(kv));
        if mine && std::fs::write(&procs, p.0.to_string()).is_err() && std::fs::metadata(&procs).is_err() {
            return;
        }
    }
}

/// `x86sim ctl boot inner` (in the scope): warm the page cache with the last boot's hot ranges (A64_PREFETCH_HOT,
/// read from inside the scope so they count against its IO cap), join the phone's escapees for 90 s (a child, ending
/// with the darlingserver), then become `timeout A64_TIMEOUT darling shell sh -c <A64_CMDFILE>`.
pub fn inner() -> anyhow::Result<i32> {
    use std::os::unix::process::CommandExt;
    let var = |k: &str| std::env::var(k).unwrap_or_default();
    let me = crate::aot::bin();
    let hot = var("A64_PREFETCH_HOT");
    if !hot.is_empty() {
        let _ = proc::spawn_detached(Command::new(&me).args(["ctl", "prefetch", "apply"]).args(hot.split_whitespace()).stdout(Stdio::null()).stderr(Stdio::null()), false, false);
    }
    let cmd = std::fs::read_to_string(var("A64_CMDFILE"))?;
    let udid = cmd.split("SIMULATOR_UDID=").nth(1).map(|r| r.chars().take_while(|c| c.is_ascii_hexdigit() || *c == '-').collect::<String>()).unwrap_or_default();
    join_scope(Path::new(&var("DPREFIX")), &udid);
    let _ = proc::spawn_detached(Command::new(&me).args(["ctl", "boot", "join"]).env("A64_UDID", &udid).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()), false, false);
    let err = Command::new("timeout").arg(var("A64_TIMEOUT")).arg(var("X86SIM_DARLING")).args(["shell", "sh", "-c", &cmd]).stdin(Stdio::null()).exec();
    Err(err.into())
}

/// `x86sim ctl boot join`: join_scope every 3 s for 90 s, or until the phone's darlingserver is gone
pub fn join_loop() -> anyhow::Result<i32> {
    let prefix = std::path::PathBuf::from(std::env::var("DPREFIX").unwrap_or_default());
    let udid = std::env::var("A64_UDID").unwrap_or_default();
    for _ in 0..30 {
        std::thread::sleep(Duration::from_secs(3));
        // a stopped phone's loop ended only after its 90 s: it kept moving the next boot's processes into this
        // (stopped) scope
        if darlingserver(&prefix).is_none() {
            break;
        }
        join_scope(&prefix, &udid);
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A phone's stop ends only its own container's launchers: never the AOT builders running tests/arm64/run.sh in
    /// the shared test prefix (their command line has a64home too), nor another phone's. Stand-ins: sh processes whose
    /// argv are the darling path and a launcher's arguments.
    #[test]
    fn launchers_of_one_prefix() {
        let t = std::env::temp_dir().join(format!("x86sim-launchers-{}", std::process::id()));
        let (darling, dev, st, phone, test) = (t.join("bin/darling"), t.join("devices/phone"), t.join("run-a64-phone"), t.join("a64prefix-phone"), t.join("a64testprefix"));
        let mut kids = vec![];
        let mut launcher = |dp: Option<&Path>, args: &[String]| -> u32 {
            let mut c = Command::new("sh");
            c.args(["-c", "while :; do sleep 0.2; done"]).arg(&darling).args(args).stdout(Stdio::null());
            match dp {
                Some(d) => c.env("DPREFIX", d),
                None => c.env_remove("DPREFIX"),
            };
            let ch = c.spawn().unwrap();
            let pid = ch.id();
            kids.push(ch);
            pid
        };
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let a64home = s(&["shell", "env", "HOME=/Volumes/SystemRoot/x/a64home", "/bin/true"]);
        let p1 = launcher(Some(&phone), &s(&["shell", "sh", "-c", &format!("cat {}/sim.env", dev.display())]));
        let p2 = launcher(Some(&phone), &s(&["shell", "sh", "-c", &format!("ls {}/simhost.cmd", st.display())]));
        let p3 = launcher(Some(&phone), &a64home);
        let builder = launcher(Some(&test), &s(&["shell", "env", "HOME=/Volumes/SystemRoot/x/a64home", "/x/aotbuilder"]));
        let noenv = launcher(None, &a64home);
        launcher(Some(&t.join("a64prefix-other")), &s(&["shell", "sh", "-c", &format!("cat {}/devices/other/sim.env", t.display())]));
        std::thread::sleep(Duration::from_millis(300));
        let sorted = |mut v: Vec<u32>| {
            v.sort();
            v
        };
        let got = (sorted(launchers(&darling, &dev, &st, &phone)), sorted(launchers(&darling, &t.join("devices/none"), &t.join("run-none"), &test)));
        for mut k in kids {
            let _ = k.kill();
            let _ = k.wait();
        }
        assert_eq!(got.0, sorted(vec![p1, p2, p3, noenv]), "a phone's stop");
        assert_eq!(got.1, sorted(vec![builder, noenv]), "the test prefix");
    }

    /// Issue #122: the scan survives processes that end between listing /proc and reading them
    #[test]
    fn join_survives_churn() {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let s = stop.clone();
        let churn = std::thread::spawn(move || {
            while !s.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = Command::new("sh").args(["-c", "sleep 0.003", "darlingserver-churn"]).status();
            }
        });
        for _ in 0..100 {
            join_scope(Path::new("/nonexistent-x86sim-test"), "");
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        churn.join().unwrap();
    }

    #[test]
    fn io_boot_caps_lift_regardless_of_display_and_settle_at_home() {
        let empty = |_: &str| String::new();
        // Default lifts bandwidth and IOPS during boot on both desktop and headless hosts.
        assert_eq!(io_boot_max(&empty), "400M");
        assert_eq!(io_boot_iops(&empty), "40000");
        let props = settle_props_for(&empty, "/dev/nvme0n1").unwrap();
        assert_eq!(
            props,
            vec![
                "IOReadBandwidthMax=/dev/nvme0n1 40M",
                "IOWriteBandwidthMax=/dev/nvme0n1 40M",
                "IOReadIOPSMax=/dev/nvme0n1 4000",
            ]
        );

        // Explicit opt-out (`X86SIM_IO_BOOT_MAX=steady` or `0`) keeps steady caps and produces no settle props.
        let steady = |k: &str| if k == "X86SIM_IO_BOOT_MAX" { "steady".into() } else { String::new() };
        assert_eq!(io_boot_max(&steady), "40M");
        assert_eq!(io_boot_iops(&steady), "4000");
        assert_eq!(settle_props_for(&steady, "/dev/nvme0n1"), None);

        // Steady cap higher than default boot lift is preserved without downgrading.
        let fast = |k: &str| if k == "X86SIM_IO_MAX" { "800M".into() } else { String::new() };
        assert_eq!(io_boot_max(&fast), "800M");
        let fast_props = settle_props_for(&fast, "/dev/nvme0n1").unwrap();
        assert_eq!(fast_props, vec!["IOReadIOPSMax=/dev/nvme0n1 4000"]);
    }
}
