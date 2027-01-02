//! The GPU helper (mtlvk) of a boot: one per GPU choice in a state dir (`<state>/mtlvk<key>.{sock,pid,log,gpu}`), shared
//! by every phone that wants that GPU.
//!
//! Its lifetime is its clients'. Killing an mtlvk another phone renders through crashed that phone's metalhostd ->
//! backboardd -> SpringBoard and every app (a black screen with a spinner for ~30-60 s, open apps lost; software
//! rendering if no mtlvk came back): a CLI boot, a launcher phone with sharing off, and every non-KEEP boot's exit did
//! it. Users are the darlingservers whose environment names the socket (X86SIM_MTLVK_SOCKET) and the boots still
//! starting that were given it (A64_MTLVK_SOCKET: a phone still booting has no darlingserver yet, and stopping the
//! mtlvk's owner in that window took the booting phone's Metal away). Paths compare resolved (RAM 14): a phone booted
//! through another root naming the same state dir (a worktree's mirror of symlinks) has a textually different path.
use super::proc::{self, Proc};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// The GPU a boot asks for: `MTLVK_DEVICE_ID` when explicitly given, else the phone's own setting
/// (`BootSettings::gpu`); `None` for auto (#669).
pub fn device_id(given: &str, setting: &str) -> Option<String> {
    Some(given)
        .filter(|v| !v.is_empty())
        .or(Some(setting).filter(|v| !matches!(*v, "" | "auto")))
        .map(str::to_string)
}

/// The helper's key for a GPU choice: MTLVK_DEVICE_ID (the launcher's per-device GPU setting, BootSettings::gpu: auto,
/// cpu, or a GPU's "<deviceUUID>,<vendor>:<device>"; linux/mtlvk/src/gpus.rs), else MTLVK_DEVICE=<n> (the n-th, in the
/// Vulkan loader's order). auto: plain mtlvk.sock. A phone switched to another GPU never reuses (or stops) the helper
/// other phones still render through on the old one; phones share a helper only when they want the same GPU.
pub fn key(device_id: Option<&str>, device_index: Option<&str>) -> String {
    match device_id.unwrap_or("auto") {
        "auto" => device_index.filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).map(|n| format!("-i{n}")).unwrap_or_default(),
        "cpu" => "-cpu".into(),
        w => {
            let id: String = w.split(',').next().unwrap_or("").chars().filter(|c| c.is_ascii_hexdigit() || *c == ':').map(|c| if c == ':' { '-' } else { c.to_ascii_lowercase() }).collect();
            format!("-{}", &id[..id.len().min(8)])
        }
    }
}

fn with(base: &Path, ext: &str) -> PathBuf {
    PathBuf::from(format!("{}.{ext}", base.display()))
}

/// The helper of `base` (<state>/mtlvk<key>) runs and has its socket
pub fn live(base: &Path) -> Option<u32> {
    proc::pidfile(&with(base, "pid")).filter(|p| proc::is(*p, "mtlvk") && with(base, "sock").exists())
}

/// How many phones render through `sock`, besides the one in `own_prefix` (deduplicated by resolved prefix).
pub fn users(sock: &Path, own_prefix: Option<&Path>) -> usize {
    let mine = |pre: &str| own_prefix.is_some_and(|o| Path::new(pre) == o);
    let me = std::process::id();
    let prefixes: std::collections::HashSet<PathBuf> = Proc::all()
        .filter_map(|p| match p.comm().as_str() {
            "darlingserver" => {
                let pre = p.argv().get(1)?.clone();
                p.var("X86SIM_MTLVK_SOCKET")
                    .is_some_and(|v| proc::same_path(Path::new(&v), sock))
                    .then_some(pre)
            }
            super::COMM if p.0 != me => p
                .var("A64_MTLVK_SOCKET")
                .is_some_and(|v| proc::same_path(Path::new(&v), sock))
                .then(|| p.var("A64_DPREFIX").unwrap_or_else(|| format!("boot {}", p.0))),
            _ => None,
        })
        .filter(|pre| !mine(pre))
        .map(|pre| proc::realpath(Path::new(&pre)))
        .collect();
    prefixes.len()
}

/// Ends the helper of `base` unless another phone uses it; caller must already hold `lock(base)`.
pub(crate) fn stop_locked(base: &Path, own_prefix: Option<&Path>) {
    if let Some(pid) = live(base) {
        let n = users(&with(base, "sock"), own_prefix);
        if n > 0 {
            tracing::info!("keeping mtlvk (pid {pid}): {n} other phone(s) render through it");
            return;
        }
    }
    if let Some(pid) = proc::pidfile(&with(base, "pid")).filter(|p| proc::is(*p, "mtlvk")) {
        proc::kill(pid, libc::SIGTERM);
        for _ in 0..20 {
            if !proc::is(pid, "mtlvk") {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if proc::is(pid, "mtlvk") {
            proc::kill(pid, libc::SIGKILL);
        }
    }
    for ext in ["pid", "sock", "gpu", "sock.state"] {
        let _ = std::fs::remove_file(with(base, ext));
    }
}

/// Ends the helper of `base` unless another phone uses it; serializes against concurrent boots via `lock(base)`.
pub fn stop(base: &Path, own_prefix: Option<&Path>) {
    let _guard = lock(base);
    stop_locked(base, own_prefix);
}

/// Every helper a state dir started (one per GPU it was booted on), each unless another phone uses it
pub fn stop_all(state: &Path, own_prefix: Option<&Path>) {
    for pidfile in crate::gpu::pidfiles_in(state) {
        stop(&pidfile.with_extension(""), own_prefix);
    }
}

/// Phone-specific variables stripped from a shared `mtlvk` helper's environment so stopping or
/// probing the phone that spawned `mtlvk` does not misattribute the shared helper (#316/#293).
const PHONE_VARS: &[&str] = &[
    "A64_DEVICE",
    "X86SIM_DEVICE",
    "X86SIM_STATE",
    "DPREFIX",
    "X86SIM_DPREFIX",
    "A64_DPREFIX",
    "__mldr_sockpath",
    "SIMULATOR_UDID",
];

/// Max wait for `mtlvk` to bind its socket (30s covers cold Mesa Dozen/D3D12 startup on WSL2;
/// exits immediately if the spawned helper dies or fails to start).
const START_WAIT: Duration = Duration::from_secs(30);

fn scope_unit_name(base: &Path) -> String {
    let name = base.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "mtlvk".into());
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() % 1_000_000).unwrap_or(0);
    let name: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    format!("x86sim-{name}-{}-{ms}", std::process::id())
}

/// Starts a helper on `base`.sock in its own `x86sim.slice` systemd scope when available (so shared
/// GPU memory is never billed against a single phone's `MemoryMax`, #316), falling back to direct
/// spawn if systemd refuses the scope. Preserves fast-fail `kill(0)` + `seen_mtlvk` liveness probe.
pub fn start(bin: &Path, base: &Path, env: &[(String, String)], append_log: bool) -> Option<u32> {
    let shared: Vec<_> = env.iter().filter(|(k, _)| !PHONE_VARS.contains(&k.as_str())).cloned().collect();
    let in_scope = crate::sim::user_systemd();
    spawn_once(bin, base, &shared, append_log, in_scope)
        .or_else(|| if in_scope { spawn_once(bin, base, &shared, true, false) } else { None })
}

fn spawn_once(bin: &Path, base: &Path, env: &[(String, String)], append_log: bool, in_scope: bool) -> Option<u32> {
    let sock = with(base, "sock");
    let _ = std::fs::remove_file(&sock);
    let log = std::fs::OpenOptions::new().create(true).write(true).append(append_log).truncate(!append_log).open(with(base, "log")).ok()?;
    let mut cmd = if in_scope {
        let mut c = Command::new("systemd-run");
        c.args(["--user", "--scope", "--quiet", "--collect", &format!("--unit={}", scope_unit_name(base)), "--slice=x86sim.slice", "--"]).arg(bin);
        c
    } else {
        Command::new(bin)
    };
    cmd.arg(&sock).env_clear().envs(env.iter().map(|(k, v)| (k, v))).stdin(Stdio::null()).stdout(log.try_clone().ok()?).stderr(log);
    if in_scope {
        for k in ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"] {
            if !env.iter().any(|(e, _)| e == k) {
                if let Some(v) = std::env::var_os(k) {
                    cmd.env(k, v);
                }
            }
        }
    }
    let pid = proc::spawn_detached(&mut cmd, true, false).ok()?;
    let _ = std::fs::write(with(base, "pid"), format!("{pid}\n"));
    let p = proc::Proc(pid);
    let mut seen_mtlvk = false;
    let t0 = std::time::Instant::now();
    while t0.elapsed() < START_WAIT {
        if sock.exists() {
            return Some(pid);
        }
        // Check actual process liveness before execve completes; once comm transitions to "mtlvk",
        // any later comm change or exit means the spawned helper died.
        // SAFETY: kill(pid, 0) only probes process existence.
        let exists = unsafe {
            libc::kill(pid as libc::pid_t, 0) == 0
                || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        };
        if !exists || p.zombie() {
            return None;
        }
        if p.comm() == "mtlvk" {
            seen_mtlvk = true;
        } else if seen_mtlvk {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if sock.exists() {
        return Some(pid);
    }
    // Timed out before mtlvk bound its socket: terminate the stuck helper so a fallback spawn
    // never orphans a second mtlvk without a pidfile (P2-11 #14).
    proc::kill(pid, libc::SIGTERM);
    for _ in 0..10 {
        if !proc::is(pid, "mtlvk") && !p.alive() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if p.alive() {
        proc::kill(pid, libc::SIGKILL);
    }
    let _ = std::fs::remove_file(with(base, "pid"));
    None
}

/// Blocking exclusive flock on `base.lock` so concurrent boots serialize helper start checks (#316).
/// Uses `devlife::flock_exclusive` for EINTR retry and inode-stability verification (P2-11 #20).
pub fn lock(base: &Path) -> Option<std::fs::File> {
    crate::devlife::flock_exclusive(&with(base, "lock")).ok()
}

fn try_lock_base(base: &Path) -> Option<std::fs::File> {
    use std::os::unix::io::AsRawFd;
    let f = std::fs::OpenOptions::new().create(true).write(true).open(with(base, "lock")).ok()?;
    // SAFETY: f is a valid open file descriptor; LOCK_EX | LOCK_NB is non-blocking advisory flock.
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    (rc == 0).then_some(f)
}

/// Load 1: the helper comes back if it goes while the phone runs. An mtlvk that ended under a running phone (a stop
/// from another root that did not see the phone using it, a crash, a host OOM) left metalhostd refusing every client
/// for good: backboardd and SpringBoard restarted onto software rendering until the phone was rebooted. While this
/// boot's darlingserver runs and names `base`.sock, a new mtlvk is started on the same socket when none serves it,
/// inside the 5 s metalhostd retries its connect for after a restart. Every stop path ends mtlvk only when no
/// darlingserver uses it, so this never races them; it ends with the darlingserver. The helper watched is the one
/// this phone renders through: its own, or the one it shares (another phone's state dir: a new helper there gets that
/// dir's pidfile, so its owner's stops treat it as before). Log: <state>/mtlvk-watch.log.
pub fn watch(bin: &Path, base: &Path, prefix: &Path, env: &[(String, String)], log: &Path) {
    let ds = (0..180).find_map(|i| {
        if i > 0 {
            std::thread::sleep(Duration::from_secs(1));
        }
        super::container::darlingserver(prefix)
    });
    let Some(ds) = ds else { return };
    let sock = with(base, "sock");
    crate::log::to_file("mtlvk", log, true);
    let _c = crate::log::component("mtlvk");
    while proc::is(ds, "darlingserver") {
        std::thread::sleep(Duration::from_secs(1));
        if live(base).is_some() {
            continue;
        }
        if !Proc(ds).var("X86SIM_MTLVK_SOCKET").is_some_and(|v| proc::same_path(Path::new(&v), &sock)) {
            return;
        }
        // a boot of this state dir may be starting one right now
        std::thread::sleep(Duration::from_millis(300));
        if live(base).is_some() {
            continue;
        }
        let Some(_guard) = try_lock_base(base) else {
            continue;
        };
        if live(base).is_some() {
            continue;
        }
        tracing::warn!("mtlvk gone under a running phone (pid {:?}, {}): starting a new one", proc::pidfile(&with(base, "pid")), sock.display());
        let _ = std::fs::remove_file(&sock);
        start(bin, base, env, true);
        match live(base) {
            Some(p) => tracing::info!("mtlvk up (pid {p})"),
            None => tracing::warn!("mtlvk did not start"),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn keys() {
        use super::key;
        assert_eq!(key(None, None), "");
        assert_eq!(key(Some("auto"), Some("1")), "-i1");
        assert_eq!(key(Some("auto"), Some("x")), "");
        assert_eq!(key(Some("cpu"), None), "-cpu");
        assert_eq!(key(Some("AB12:CD34-ef,1002:15bf"), None), "-ab12-cd3");
    }
}
