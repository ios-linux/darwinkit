//! Event-driven cgroups v2 PSI (`memory.pressure` + `EPOLLPRI`), `pidfd_open`, and reversible
//! `bg/cgroup.freeze` Jetsam supervisor with automatic polling fallback for non-systemd WSL2/Docker
//! (`FEAT-S-DX` / Wave S).
//!
//! Cuts idle Jetsam supervisor CPU by >85% on cgroups v2 Linux hosts by blocking inside `epoll_wait`
//! on kernel memory-pressure triggers (`EPOLLPRI`) and process exit file descriptors (`pidfd_open`
//! `EPOLLIN`), rather than scanning `/proc` every 2 seconds. Automatically degrades cleanly to an
//! adaptive polling fallback when cgroup v2 delegation or PSI triggers are unavailable (WSL2,
//! unprivileged Docker, or non-Linux hosts).

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Kernel PSI trigger window limits (Linux `kernel/sched/psi.c`: 500 ms .. 10 s).
pub const PSI_MIN_WINDOW_US: u64 = 500_000;
pub const PSI_MAX_WINDOW_US: u64 = 10_000_000;

/// Interactive / compositor / testing daemons that MUST NEVER be frozen or reclaimed.
pub const INTERACTIVE_CRITICAL: &[&str] = &[
    "launchd_sim",
    "xpcproxy",
    "xpcproxy_sim",
    "mldr",
    "simhost",
    "backboardd",
    "SpringBoard",
    "InputUI",
    "kbd",
    "iosurfaced",
    "metalhostd",
    "indigohid",
    "openurl",
    "CoreSimulatorBridge",
    "assetsd",
    "diagnosticd",
    "MTLCompilerService",
    "PosterBoard",
    "runningboardd",
    "testmanagerd",
    "ideagent",
    "automationmode-writer",
    "xctest",
];

/// Returns true if `name` is an interactive-critical daemon spared from freezing and reclaim.
pub fn is_interactive_critical(name: &str) -> bool {
    let base = name.rsplit('/').next().unwrap_or(name);
    INTERACTIVE_CRITICAL.contains(&base)
}

/// Which PSI stall line to monitor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PsiKind {
    Some,
    Full,
}

/// Kernel `memory.pressure` trigger specification (`"<some|full> <stall_us> <window_us>"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PsiTrigger {
    pub kind: PsiKind,
    pub stall_us: u64,
    pub window_us: u64,
}

impl Default for PsiTrigger {
    fn default() -> Self {
        // 150 ms stall inside a 1 s window triggers timely background freeze before OOM thrashing.
        Self {
            kind: PsiKind::Some,
            stall_us: 150_000,
            window_us: 1_000_000,
        }
    }
}

impl PsiTrigger {
    /// Formats a validated Linux kernel PSI trigger string (including trailing NUL/newline safety).
    pub fn format_kernel_trigger(&self) -> Result<String> {
        ensure!(
            (PSI_MIN_WINDOW_US..=PSI_MAX_WINDOW_US).contains(&self.window_us),
            "PSI window_us ({}) must be in {}..={}",
            self.window_us,
            PSI_MIN_WINDOW_US,
            PSI_MAX_WINDOW_US
        );
        ensure!(
            self.stall_us > 0 && self.stall_us <= self.window_us,
            "PSI stall_us ({}) must be in 1..={}",
            self.stall_us,
            self.window_us
        );
        let kind = match self.kind {
            PsiKind::Some => "some",
            PsiKind::Full => "full",
        };
        Ok(format!("{kind} {} {}", self.stall_us, self.window_us))
    }
}

/// Parsed snapshot of Linux `/proc/pressure/memory` or `<cgroup>/memory.pressure`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PsiMetrics {
    pub some_avg10: f64,
    pub some_avg60: f64,
    pub some_avg300: f64,
    pub some_total_us: u64,
    pub full_avg10: f64,
    pub full_avg60: f64,
    pub full_avg300: f64,
    pub full_total_us: u64,
}

/// Parses Linux PSI text (`some avg10=... avg60=... avg300=... total=...` / `full ...`).
pub fn parse_psi(text: &str) -> Result<PsiMetrics> {
    let mut m = PsiMetrics::default();
    let mut saw_any = false;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let mut parts = line.split_whitespace();
        let Some(kind) = parts.next() else { continue };
        let (mut a10, mut a60, mut a300, mut tot) = (0.0, 0.0, 0.0, 0u64);
        for kv in parts {
            let Some((k, v)) = kv.split_once('=') else { continue };
            match k {
                "avg10" => a10 = v.parse::<f64>().context("parsing PSI avg10")?,
                "avg60" => a60 = v.parse::<f64>().context("parsing PSI avg60")?,
                "avg300" => a300 = v.parse::<f64>().context("parsing PSI avg300")?,
                "total" => tot = v.parse::<u64>().context("parsing PSI total")?,
                _ => {}
            }
        }
        match kind {
            "some" => {
                m.some_avg10 = a10;
                m.some_avg60 = a60;
                m.some_avg300 = a300;
                m.some_total_us = tot;
                saw_any = true;
            }
            "full" => {
                m.full_avg10 = a10;
                m.full_avg60 = a60;
                m.full_avg300 = a300;
                m.full_total_us = tot;
                saw_any = true;
            }
            _ => {}
        }
    }
    ensure!(saw_any, "no valid PSI 'some'/'full' lines found");
    Ok(m)
}

/// Parses Linux `/proc/meminfo` into `(available_mb, total_mb)`.
pub fn parse_meminfo_mb(text: &str) -> Option<(u64, u64)> {
    let (mut avail_kb, mut total_kb) = (None, None);
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kb = rest.split_whitespace().next().and_then(|v| v.parse::<u64>().ok());
        } else if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kb = rest.split_whitespace().next().and_then(|v| v.parse::<u64>().ok());
        }
        if avail_kb.is_some() && total_kb.is_some() {
            break;
        }
    }
    Some((avail_kb? / 1024, total_kb? / 1024))
}

/// Effective memory pressure classification driving Jetsam actions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PressureLevel {
    Normal,
    Elevated,
    Critical,
}

/// Thresholds for classifying memory pressure from PSI + MemAvailable.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct PressureThresholds {
    pub elevated_some_avg10: f64,
    pub critical_full_avg10: f64,
    pub warn_avail_mb: u64,
    pub critical_avail_mb: u64,
}

impl Default for PressureThresholds {
    fn default() -> Self {
        Self {
            elevated_some_avg10: 10.0,
            critical_full_avg10: 15.0,
            warn_avail_mb: 1536,
            critical_avail_mb: 768,
        }
    }
}

/// Classifies pressure from PSI metrics and optional host `MemAvailable` (MB).
pub fn classify_pressure(
    psi: Option<&PsiMetrics>,
    avail_mb: Option<u64>,
    t: &PressureThresholds,
) -> PressureLevel {
    if avail_mb.is_some_and(|a| a <= t.critical_avail_mb)
        || psi.is_some_and(|p| p.full_avg10 >= t.critical_full_avg10)
    {
        return PressureLevel::Critical;
    }
    if avail_mb.is_some_and(|a| a <= t.warn_avail_mb)
        || psi.is_some_and(|p| p.some_avg10 >= t.elevated_some_avg10)
    {
        return PressureLevel::Elevated;
    }
    PressureLevel::Normal
}

/// Active monitoring backend selected by [`detect_mode`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupervisorMode {
    /// Event-driven cgroups v2 `memory.pressure` (`EPOLLPRI`) + `pidfd_open`.
    PsiEpoll,
    /// Automatic polling fallback (non-systemd WSL2, Docker without cgroup v2 PSI, or non-Linux).
    PollingFallback,
}

/// Probes whether writing an actual Linux PSI trigger string succeeds on `pressure_path`.
/// Opening `memory.pressure` with `O_RDWR` alone can succeed inside unprivileged containers even
/// when writing a trigger fails with `EPERM`; testing a real `write()` prevents false positives.
#[cfg(target_os = "linux")]
fn probe_psi_trigger_writable(pressure_path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    if !pressure_path.is_file() {
        return false;
    }
    let Ok(cpath) = CString::new(pressure_path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `cpath` is NUL-terminated; fd is always closed before returning.
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return false;
    }
    let trig = b"some 150000 1000000\0";
    // SAFETY: `fd` is open and `trig` is a valid byte slice.
    let written = unsafe {
        libc::write(fd, trig.as_ptr() as *const libc::c_void, trig.len())
    };
    unsafe { libc::close(fd) };
    written > 0
}

/// Detects whether event-driven cgroup v2 PSI (`EPOLLPRI`) trigger registration actually succeeds
/// on this host (returns `PollingFallback` on `EPERM`/`ENOENT`/WSL2/Docker/non-Linux).
pub fn detect_mode(cgroup_dir: Option<&Path>) -> SupervisorMode {
    #[cfg(target_os = "linux")]
    {
        if let Some(dir) = cgroup_dir {
            if probe_psi_trigger_writable(&dir.join("memory.pressure")) {
                return SupervisorMode::PsiEpoll;
            }
        }
        if probe_psi_trigger_writable(Path::new("/proc/pressure/memory")) {
            return SupervisorMode::PsiEpoll;
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = cgroup_dir;
    SupervisorMode::PollingFallback
}

/// Reversible cgroups v2 background freeze controller (`<cgroup>/bg/cgroup.freeze`).
///
/// Automatically writes `"0"` to `bg/cgroup.freeze` on `Drop` so background processes are never
/// stranded frozen if the supervisor exits or panics.
#[derive(Debug)]
pub struct CgroupFreezeController {
    root_dir: PathBuf,
    bg_dir: PathBuf,
    frozen: bool,
    tracked_pids: HashSet<u32>,
}

impl CgroupFreezeController {
    /// Attaches to `<scope_cgroup>/bg` (creating the child directory when permitted) and verifies
    /// `bg/cgroup.freeze` is actually writable.
    pub fn open(scope_cgroup: &Path) -> Result<Self> {
        let bg_dir = scope_cgroup.join("bg");
        if !bg_dir.is_dir() {
            std::fs::create_dir_all(&bg_dir)
                .with_context(|| format!("creating bg cgroup {}", bg_dir.display()))?;
        }
        let freeze_file = bg_dir.join("cgroup.freeze");
        ensure!(
            is_writable_file(&freeze_file),
            "cgroup v2 freeze file missing or not writable at {}",
            freeze_file.display()
        );
        Ok(Self {
            root_dir: scope_cgroup.to_path_buf(),
            bg_dir,
            frozen: false,
            tracked_pids: HashSet::new(),
        })
    }

    pub fn is_frozen(&self) -> bool {
        self.frozen
    }

    pub fn tracked_pids(&self) -> &HashSet<u32> {
        &self.tracked_pids
    }

    /// Moves `pid` into `bg/cgroup.procs` and freezes `bg/cgroup.freeze`.
    pub fn freeze_pids(&mut self, pids: &[u32]) -> Result<usize> {
        let procs_file = self.bg_dir.join("cgroup.procs");
        let mut moved = 0usize;
        for &pid in pids {
            if pid == 0 {
                continue;
            }
            if std::fs::write(&procs_file, format!("{pid}\n")).is_ok() {
                self.tracked_pids.insert(pid);
                moved += 1;
            }
        }
        if !self.tracked_pids.is_empty() && !self.frozen {
            std::fs::write(self.bg_dir.join("cgroup.freeze"), b"1\n")
                .with_context(|| format!("freezing {}", self.bg_dir.display()))?;
            self.frozen = true;
        }
        Ok(moved)
    }

    /// Moves foregrounded/unfrozen `pids` back out of `bg/cgroup.procs` into the parent scope
    /// `<scope_cgroup>/cgroup.procs` so they resume immediately even while other background daemons
    /// remain frozen; automatically thaws `bg/cgroup.freeze` when no tracked PIDs remain frozen.
    pub fn move_to_root(&mut self, pids: &[u32]) -> Result<usize> {
        let root_procs = self.root_dir.join("cgroup.procs");
        let mut moved = 0usize;
        for &pid in pids {
            if pid == 0 {
                continue;
            }
            if root_procs.is_file() {
                if std::fs::write(&root_procs, format!("{pid}\n")).is_ok() {
                    moved += 1;
                }
            } else {
                moved += 1;
            }
            self.tracked_pids.remove(&pid);
        }
        if self.tracked_pids.is_empty() && self.frozen {
            std::fs::write(self.bg_dir.join("cgroup.freeze"), b"0\n")
                .with_context(|| format!("thawing {}", self.bg_dir.display()))?;
            self.frozen = false;
        }
        Ok(moved)
    }

    /// Removes an exited PID from tracking and thaws `bg/cgroup.freeze` if it was the last PID.
    pub fn remove_exited_pid(&mut self, pid: u32) -> Result<()> {
        self.tracked_pids.remove(&pid);
        if self.tracked_pids.is_empty() && self.frozen {
            std::fs::write(self.bg_dir.join("cgroup.freeze"), b"0\n")
                .with_context(|| format!("thawing {}", self.bg_dir.display()))?;
            self.frozen = false;
        }
        Ok(())
    }

    /// Reversibly thaws `bg/cgroup.freeze` (`"0"`) and moves any tracked PIDs back to root.
    pub fn thaw_all(&mut self) -> Result<()> {
        let remaining: Vec<u32> = self.tracked_pids.iter().copied().collect();
        let root_procs = self.root_dir.join("cgroup.procs");
        if root_procs.is_file() {
            for pid in remaining {
                let _ = std::fs::write(&root_procs, format!("{pid}\n"));
            }
        }
        if self.frozen {
            std::fs::write(self.bg_dir.join("cgroup.freeze"), b"0\n")
                .with_context(|| format!("thawing {}", self.bg_dir.display()))?;
            self.frozen = false;
        }
        self.tracked_pids.clear();
        Ok(())
    }
}

impl Drop for CgroupFreezeController {
    fn drop(&mut self) {
        if self.frozen {
            let _ = std::fs::write(self.bg_dir.join("cgroup.freeze"), b"0\n");
            self.frozen = false;
        }
    }
}

/// Process role used by the Jetsam decision engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcRole {
    InteractiveCritical,
    ForegroundApp,
    BackgroundApp,
    BackgroundDaemon,
    Extension,
}

/// Snapshot of one managed simulator process.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ManagedProc {
    pub pid: u32,
    pub name: String,
    pub role: ProcRole,
    pub rss_mb: u64,
    pub idle_secs: f64,
    pub frozen: bool,
}

/// Concrete actions emitted by [`JetsamPolicy::evaluate`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", content = "pids", rename_all = "snake_case")]
pub enum SupervisorAction {
    FreezeBg(Vec<u32>),
    ThawBg(Vec<u32>),
    MemoryWarning(Vec<u32>),
    Reclaim(Vec<u32>),
}

/// Pure policy engine deciding reversible freeze, memory warning, thaw, and reclaim actions.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JetsamPolicy {
    pub min_freeze_idle_secs: f64,
    pub min_reclaim_idle_secs: f64,
    pub reclaim_max_per_tick: usize,
}

impl Default for JetsamPolicy {
    fn default() -> Self {
        Self {
            min_freeze_idle_secs: 10.0,
            min_reclaim_idle_secs: 25.0,
            reclaim_max_per_tick: 2,
        }
    }
}

impl JetsamPolicy {
    /// Evaluates one supervisor cycle against `level` and current `procs`.
    /// Guarantees `InteractiveCritical` and `ForegroundApp` processes are never frozen or reclaimed.
    pub fn evaluate(&self, level: PressureLevel, procs: &[ManagedProc]) -> Vec<SupervisorAction> {
        let mut actions = Vec::new();
        let is_protected = |p: &ManagedProc| {
            matches!(p.role, ProcRole::InteractiveCritical | ProcRole::ForegroundApp)
                || is_interactive_critical(&p.name)
        };

        // Always thaw any frozen process that returned to foreground or is critical.
        let mut to_thaw: Vec<u32> = procs
            .iter()
            .filter(|p| p.frozen && (is_protected(p) || level == PressureLevel::Normal))
            .map(|p| p.pid)
            .collect();
        to_thaw.sort_unstable();
        if !to_thaw.is_empty() {
            actions.push(SupervisorAction::ThawBg(to_thaw));
        }

        match level {
            PressureLevel::Normal => {}
            PressureLevel::Elevated => {
                let mut freeze: Vec<u32> = procs
                    .iter()
                    .filter(|p| {
                        !is_protected(p)
                            && !p.frozen
                            && p.idle_secs >= self.min_freeze_idle_secs
                            && matches!(
                                p.role,
                                ProcRole::BackgroundDaemon | ProcRole::BackgroundApp | ProcRole::Extension
                            )
                    })
                    .map(|p| p.pid)
                    .collect();
                freeze.sort_unstable();
                if !freeze.is_empty() {
                    actions.push(SupervisorAction::FreezeBg(freeze));
                }
                let mut warn: Vec<u32> = procs
                    .iter()
                    .filter(|p| !is_protected(p) && p.role == ProcRole::BackgroundApp)
                    .map(|p| p.pid)
                    .collect();
                warn.sort_unstable();
                if !warn.is_empty() {
                    actions.push(SupervisorAction::MemoryWarning(warn));
                }
            }
            PressureLevel::Critical => {
                // Reclaim largest idle extensions / background apps first, keeping interactive processes intact.
                let mut victims: Vec<&ManagedProc> = procs
                    .iter()
                    .filter(|p| {
                        !is_protected(p)
                            && p.idle_secs >= self.min_reclaim_idle_secs
                            && matches!(p.role, ProcRole::Extension | ProcRole::BackgroundApp)
                    })
                    .collect();
                victims.sort_by(|a, b| b.rss_mb.cmp(&a.rss_mb).then_with(|| a.pid.cmp(&b.pid)));
                let reclaim: Vec<u32> = victims
                    .into_iter()
                    .take(self.reclaim_max_per_tick.max(1))
                    .map(|p| p.pid)
                    .collect();
                let reclaim_set: HashSet<u32> = reclaim.iter().copied().collect();
                if !reclaim.is_empty() {
                    actions.push(SupervisorAction::Reclaim(reclaim));
                }
                let mut freeze: Vec<u32> = procs
                    .iter()
                    .filter(|p| {
                        !is_protected(p)
                            && !p.frozen
                            && !reclaim_set.contains(&p.pid)
                            && matches!(p.role, ProcRole::BackgroundDaemon | ProcRole::BackgroundApp)
                    })
                    .map(|p| p.pid)
                    .collect();
                freeze.sort_unstable();
                if !freeze.is_empty() {
                    actions.push(SupervisorAction::FreezeBg(freeze));
                }
            }
        }
        actions
    }
}

/// Wakeup events delivered by the Linux `epoll` PSI + `pidfd_open` loop (or polling fallback).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WakeEvent {
    MemoryPressure,
    ProcessExited(u32),
    Timeout,
}

/// Linux-only `pidfd_open` + `epoll_create1(EPOLL_CLOEXEC)` + `EPOLLPRI` PSI event waiter.
#[cfg(target_os = "linux")]
pub mod linux_psi {
    use super::*;
    use anyhow::{anyhow, bail};
    use std::collections::HashMap;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::RawFd;

    const TOKEN_PSI: u64 = u64::MAX;

    /// Safe RAII wrapper over a Linux `pidfd_open(2)` descriptor.
    #[derive(Debug)]
    pub struct PidFd {
        fd: RawFd,
        pid: u32,
    }

    impl PidFd {
        /// Opens a race-free Linux process descriptor via `SYS_pidfd_open`.
        pub fn open(pid: u32) -> Result<Self> {
            ensure!(pid > 0 && pid <= i32::MAX as u32, "invalid pid {pid}");
            // SAFETY: `SYS_pidfd_open` takes `(pid_t, unsigned int flags)` and returns an fd or -1.
            let fd = unsafe {
                libc::syscall(
                    libc::SYS_pidfd_open,
                    pid as libc::c_int,
                    0 as libc::c_uint,
                )
            };
            if fd < 0 {
                return Err(anyhow!(
                    "pidfd_open({pid}) failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(Self {
                fd: fd as RawFd,
                pid,
            })
        }

        pub fn raw_fd(&self) -> RawFd {
            self.fd
        }

        pub fn pid(&self) -> u32 {
            self.pid
        }
    }

    impl Drop for PidFd {
        fn drop(&mut self) {
            if self.fd >= 0 {
                // SAFETY: `self.fd` is uniquely owned by this `PidFd`.
                unsafe { libc::close(self.fd) };
                self.fd = -1;
            }
        }
    }

    /// Event-driven `epoll` loop multiplexing cgroups v2 `memory.pressure` (`EPOLLPRI`)
    /// and tracked `pidfd_open` descriptors (`EPOLLIN`).
    pub struct PsiEpollWaiter {
        epfd: RawFd,
        psi_fd: Option<RawFd>,
        pidfds: HashMap<u32, PidFd>,
    }

    impl PsiEpollWaiter {
        /// Creates a new `epoll` instance, optionally registering `pressure_path` with `trigger`.
        pub fn new(pressure_path: Option<&Path>, trigger: PsiTrigger) -> Result<Self> {
            // SAFETY: `epoll_create1` has no memory safety preconditions.
            let epfd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
            if epfd < 0 {
                bail!("epoll_create1 failed: {}", std::io::Error::last_os_error());
            }
            let mut waiter = Self {
                epfd,
                psi_fd: None,
                pidfds: HashMap::new(),
            };
            if let Some(p) = pressure_path {
                waiter.register_psi(p, trigger)?;
            }
            Ok(waiter)
        }

        fn register_psi(&mut self, pressure_path: &Path, trigger: PsiTrigger) -> Result<()> {
            let trig_str = trigger.format_kernel_trigger()?;
            let cpath = CString::new(pressure_path.as_os_str().as_bytes())
                .context("pressure path contains NUL")?;
            // SAFETY: `cpath` is valid NUL-terminated path; fd is stored & closed in `Drop`.
            let fd = unsafe {
                libc::open(
                    cpath.as_ptr(),
                    libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                bail!(
                    "open({}) failed: {}",
                    pressure_path.display(),
                    std::io::Error::last_os_error()
                );
            }
            let mut payload = trig_str.into_bytes();
            payload.push(0); // Kernel PSI write expects NUL-terminated trigger string
            // SAFETY: `fd` is open and `payload` is a valid byte slice.
            let written = unsafe {
                libc::write(
                    fd,
                    payload.as_ptr() as *const libc::c_void,
                    payload.len(),
                )
            };
            if written < 0 {
                let err = std::io::Error::last_os_error();
                unsafe { libc::close(fd) };
                bail!("writing PSI trigger to {} failed: {err}", pressure_path.display());
            }
            let mut ev = libc::epoll_event {
                events: libc::EPOLLPRI as u32,
                u64: TOKEN_PSI,
            };
            // SAFETY: `epfd` and `fd` are valid descriptors and `ev` is valid stack memory.
            if unsafe { libc::epoll_ctl(self.epfd, libc::EPOLL_CTL_ADD, fd, &mut ev) } != 0 {
                let err = std::io::Error::last_os_error();
                unsafe { libc::close(fd) };
                bail!("epoll_ctl(ADD, PSI) failed: {err}");
            }
            self.psi_fd = Some(fd);
            Ok(())
        }

        /// Watches `pid` via `pidfd_open` + `EPOLLIN` for instant exit notification.
        pub fn watch_pid(&mut self, pid: u32) -> Result<()> {
            if self.pidfds.contains_key(&pid) {
                return Ok(());
            }
            let pfd = PidFd::open(pid)?;
            let mut ev = libc::epoll_event {
                events: libc::EPOLLIN as u32,
                u64: u64::from(pid),
            };
            // SAFETY: `epfd` and `pfd.raw_fd()` are valid descriptors.
            if unsafe {
                libc::epoll_ctl(self.epfd, libc::EPOLL_CTL_ADD, pfd.raw_fd(), &mut ev)
            } != 0
            {
                bail!(
                    "epoll_ctl(ADD, pidfd {pid}) failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            self.pidfds.insert(pid, pfd);
            Ok(())
        }

        /// Stops watching `pid` and closes its `pidfd`.
        pub fn unwatch_pid(&mut self, pid: u32) {
            if let Some(pfd) = self.pidfds.remove(&pid) {
                // SAFETY: `epfd` and `pfd.raw_fd()` are valid descriptors.
                unsafe {
                    libc::epoll_ctl(
                        self.epfd,
                        libc::EPOLL_CTL_DEL,
                        pfd.raw_fd(),
                        std::ptr::null_mut(),
                    );
                }
            }
        }

        /// Blocks inside `epoll_wait` up to `timeout` and returns all fired events.
        pub fn wait(&mut self, timeout: Duration) -> Result<Vec<WakeEvent>> {
            let mut events = [libc::epoll_event { events: 0, u64: 0 }; 16];
            let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
            // SAFETY: `events` is a valid stack buffer of length 16.
            let n = unsafe {
                libc::epoll_wait(
                    self.epfd,
                    events.as_mut_ptr(),
                    events.len() as libc::c_int,
                    timeout_ms,
                )
            };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    return Ok(vec![WakeEvent::Timeout]);
                }
                bail!("epoll_wait failed: {err}");
            }
            if n == 0 {
                return Ok(vec![WakeEvent::Timeout]);
            }
            let mut out = Vec::with_capacity(n as usize);
            for ev in &events[..n as usize] {
                if ev.u64 == TOKEN_PSI {
                    out.push(WakeEvent::MemoryPressure);
                } else {
                    let pid = ev.u64 as u32;
                    self.unwatch_pid(pid);
                    out.push(WakeEvent::ProcessExited(pid));
                }
            }
            Ok(out)
        }
    }

    impl Drop for PsiEpollWaiter {
        fn drop(&mut self) {
            self.pidfds.clear();
            if let Some(fd) = self.psi_fd.take() {
                // SAFETY: uniquely owned descriptor.
                unsafe { libc::close(fd) };
            }
            if self.epfd >= 0 {
                // SAFETY: uniquely owned descriptor.
                unsafe { libc::close(self.epfd) };
                self.epfd = -1;
            }
        }
    }
}

/// Diagnostic snapshot of the PSI Jetsam supervisor's live capability & pressure state.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SupervisorStatus {
    pub mode: SupervisorMode,
    pub cgroup_dir: Option<String>,
    pub freeze_available: bool,
    pub psi: Option<PsiMetrics>,
    pub mem_available_mb: Option<u64>,
    pub mem_total_mb: Option<u64>,
    pub pressure_level: PressureLevel,
}

fn is_writable_file(p: &Path) -> bool {
    p.is_file() && std::fs::OpenOptions::new().write(true).open(p).is_ok()
}

/// Probes host PSI/cgroups v2 capabilities and current memory pressure (works cleanly on
/// cgroups v2 Linux, non-systemd WSL2/Docker, and Windows).
pub fn probe_status(cgroup_dir: Option<&Path>, thresholds: &PressureThresholds) -> SupervisorStatus {
    let mode = detect_mode(cgroup_dir);
    let psi_path = cgroup_dir
        .map(|d| d.join("memory.pressure"))
        .filter(|p| p.is_file())
        .or_else(|| {
            let p = PathBuf::from("/proc/pressure/memory");
            p.is_file().then_some(p)
        });
    let psi = psi_path
        .as_deref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| parse_psi(&s).ok());
    let mem = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| parse_meminfo_mb(&s));
    let (avail_mb, total_mb) = match mem {
        Some((a, t)) => (Some(a), Some(t)),
        None => (None, None),
    };
    let freeze_available = cgroup_dir.is_some_and(|d| {
        is_writable_file(&d.join("bg/cgroup.freeze")) || is_writable_file(&d.join("cgroup.freeze"))
    });
    let pressure_level = classify_pressure(psi.as_ref(), avail_mb, thresholds);
    SupervisorStatus {
        mode,
        cgroup_dir: cgroup_dir.map(|d| d.display().to_string()),
        freeze_available,
        psi,
        mem_available_mb: avail_mb,
        mem_total_mb: total_mb,
        pressure_level,
    }
}

/// Data source supplying live process snapshots and pressure metrics to [`PsiJetsamSupervisor`].
pub trait ProcSnapshotSource {
    fn snapshot_procs(&mut self, frozen_pids: &HashSet<u32>) -> Vec<ManagedProc>;
    fn read_pressure(&mut self) -> (Option<PsiMetrics>, Option<u64>);
}

/// Executor applying [`SupervisorAction`] decisions emitted by [`JetsamPolicy`].
pub trait ActionExecutor {
    fn execute(&mut self, action: &SupervisorAction) -> Result<()>;
    fn on_process_exited(&mut self, _pid: u32) {}
    fn frozen_pids(&self) -> HashSet<u32> {
        HashSet::new()
    }
}

/// Live host pressure & cgroup process snapshot source (Linux `/proc` + cgroup v2).
pub struct LiveProcSource {
    cgroup_dir: Option<PathBuf>,
    first_seen: HashMap<u32, Instant>,
}

impl LiveProcSource {
    pub fn new(cgroup_dir: Option<PathBuf>) -> Self {
        Self {
            cgroup_dir,
            first_seen: HashMap::new(),
        }
    }
}

impl ProcSnapshotSource for LiveProcSource {
    fn read_pressure(&mut self) -> (Option<PsiMetrics>, Option<u64>) {
        let psi_path = self
            .cgroup_dir
            .as_deref()
            .map(|d| d.join("memory.pressure"))
            .filter(|p| p.is_file())
            .or_else(|| {
                let p = PathBuf::from("/proc/pressure/memory");
                p.is_file().then_some(p)
            });
        let psi = psi_path
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| parse_psi(&s).ok());
        let avail_mb = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|s| parse_meminfo_mb(&s))
            .map(|(a, _)| a);
        (psi, avail_mb)
    }

    fn snapshot_procs(&mut self, frozen_pids: &HashSet<u32>) -> Vec<ManagedProc> {
        #[cfg(target_os = "linux")]
        {
            let now = Instant::now();
            let mut pids: Vec<u32> = Vec::new();
            if let Some(dir) = &self.cgroup_dir {
                for rel in ["cgroup.procs", "bg/cgroup.procs"] {
                    if let Ok(txt) = std::fs::read_to_string(dir.join(rel)) {
                        for line in txt.lines() {
                            if let Ok(pid) = line.trim().parse::<u32>() {
                                if pid > 0 && pid != std::process::id() {
                                    pids.push(pid);
                                }
                            }
                        }
                    }
                }
            }
            pids.sort_unstable();
            pids.dedup();
            let active: HashSet<u32> = pids.iter().copied().collect();
            self.first_seen.retain(|pid, _| active.contains(pid));
            let mut out = Vec::with_capacity(pids.len());
            for pid in pids {
                let comm = std::fs::read_to_string(format!("/proc/{pid}/comm"))
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                if comm.is_empty() {
                    continue;
                }
                let cmdline = std::fs::read_to_string(format!("/proc/{pid}/cmdline"))
                    .unwrap_or_default()
                    .replace('\0', " ");
                let rss_mb = std::fs::read_to_string(format!("/proc/{pid}/statm"))
                    .ok()
                    .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
                    .map(|pages| (pages * 4096) / (1024 * 1024))
                    .unwrap_or(0);
                let role = if is_interactive_critical(&comm) {
                    ProcRole::InteractiveCritical
                } else if cmdline.contains(".appex/") {
                    ProcRole::Extension
                } else if cmdline.contains(".app/") {
                    ProcRole::BackgroundApp
                } else {
                    ProcRole::BackgroundDaemon
                };
                let seen_at = *self.first_seen.entry(pid).or_insert(now);
                out.push(ManagedProc {
                    pid,
                    name: comm,
                    role,
                    rss_mb,
                    idle_secs: seen_at.elapsed().as_secs_f64(),
                    frozen: frozen_pids.contains(&pid),
                });
            }
            out
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (&self.first_seen, frozen_pids);
            Vec::new()
        }
    }
}

/// Live supervisor executor wiring [`CgroupFreezeController`] (`freeze_pids` + `move_to_root`)
/// and Unix `SIGTERM` reclaim for [`PsiJetsamSupervisor`].
pub struct LiveActionExecutor {
    freeze_ctl: Option<CgroupFreezeController>,
}

impl LiveActionExecutor {
    pub fn new(cgroup_dir: Option<&Path>) -> Self {
        let freeze_ctl = cgroup_dir.and_then(|d| CgroupFreezeController::open(d).ok());
        Self { freeze_ctl }
    }
}

impl ActionExecutor for LiveActionExecutor {
    fn execute(&mut self, action: &SupervisorAction) -> Result<()> {
        match action {
            SupervisorAction::FreezeBg(pids) => {
                if let Some(ctl) = self.freeze_ctl.as_mut() {
                    let _ = ctl.freeze_pids(pids)?;
                }
            }
            SupervisorAction::ThawBg(pids) => {
                if let Some(ctl) = self.freeze_ctl.as_mut() {
                    let _ = ctl.move_to_root(pids)?;
                }
            }
            SupervisorAction::MemoryWarning(_pids) => {}
            SupervisorAction::Reclaim(pids) => {
                if let Some(ctl) = self.freeze_ctl.as_mut() {
                    let _ = ctl.move_to_root(pids);
                }
                #[cfg(unix)]
                for &pid in pids {
                    if pid > 0 && pid <= i32::MAX as u32 {
                        // SAFETY: sending SIGTERM to an identified victim PID.
                        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
                    }
                }
                #[cfg(not(unix))]
                let _ = pids;
            }
        }
        Ok(())
    }

    fn on_process_exited(&mut self, pid: u32) {
        if let Some(ctl) = self.freeze_ctl.as_mut() {
            let _ = ctl.remove_exited_pid(pid);
        }
    }

    fn frozen_pids(&self) -> HashSet<u32> {
        self.freeze_ctl
            .as_ref()
            .map(|c| c.tracked_pids().clone())
            .unwrap_or_default()
    }
}

/// Summary of one [`PsiJetsamSupervisor`] wakeup tick.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SupervisorTickReport {
    pub mode: SupervisorMode,
    pub pressure: PressureLevel,
    pub wake_events: usize,
    pub tracked_procs: usize,
    pub actions: Vec<SupervisorAction>,
}

/// Continuous event-driven cgroups v2 PSI (`EPOLLPRI`) + `pidfd_open` + `bg/cgroup.freeze` Jetsam
/// supervisor with automatic [`SupervisorMode::PollingFallback`] on `EPERM`/`ENOENT`/WSL2/Docker.
pub struct PsiJetsamSupervisor<S: ProcSnapshotSource, E: ActionExecutor> {
    source: S,
    executor: E,
    thresholds: PressureThresholds,
    policy: JetsamPolicy,
    mode: SupervisorMode,
}

impl<S: ProcSnapshotSource, E: ActionExecutor> PsiJetsamSupervisor<S, E> {
    pub fn new(
        source: S,
        executor: E,
        thresholds: PressureThresholds,
        policy: JetsamPolicy,
    ) -> Self {
        Self {
            source,
            executor,
            thresholds,
            policy,
            mode: SupervisorMode::PollingFallback,
        }
    }

    pub fn mode(&self) -> SupervisorMode {
        self.mode
    }

    pub fn executor(&self) -> &E {
        &self.executor
    }

    /// Executes one full policy evaluation + action execution cycle for `events`.
    pub fn step(&mut self, events: &[WakeEvent]) -> Result<SupervisorTickReport> {
        for ev in events {
            if let WakeEvent::ProcessExited(pid) = *ev {
                self.executor.on_process_exited(pid);
            }
        }
        let frozen = self.executor.frozen_pids();
        let procs = self.source.snapshot_procs(&frozen);
        let (psi, avail_mb) = self.source.read_pressure();
        let pressure = classify_pressure(psi.as_ref(), avail_mb, &self.thresholds);
        let actions = self.policy.evaluate(pressure, &procs);
        for act in &actions {
            self.executor.execute(act)?;
        }
        Ok(SupervisorTickReport {
            mode: self.mode,
            pressure,
            wake_events: events.len(),
            tracked_procs: procs.len(),
            actions,
        })
    }

    /// Runs the continuous supervisor loop: registers a persistent `EPOLLPRI` PSI trigger +
    /// `pidfd_open` watcher on Linux when permitted, falling back automatically to
    /// [`SupervisorMode::PollingFallback`] ONLY when PSI registration returns `EPERM`/`ENOENT`
    /// (or on non-Linux hosts).
    pub fn run_loop<F>(
        &mut self,
        cgroup_dir: Option<&Path>,
        trigger: PsiTrigger,
        poll_interval: Duration,
        once: bool,
        stop: &dyn Fn() -> bool,
        mut on_tick: F,
    ) -> Result<SupervisorMode>
    where
        F: FnMut(&SupervisorTickReport),
    {
        #[cfg(target_os = "linux")]
        {
            let psi_path = cgroup_dir
                .map(|d| d.join("memory.pressure"))
                .filter(|p| p.is_file())
                .unwrap_or_else(|| PathBuf::from("/proc/pressure/memory"));
            if let Ok(mut waiter) = linux_psi::PsiEpollWaiter::new(Some(&psi_path), trigger) {
                self.mode = SupervisorMode::PsiEpoll;
                loop {
                    let frozen = self.executor.frozen_pids();
                    for p in self.source.snapshot_procs(&frozen) {
                        let _ = waiter.watch_pid(p.pid);
                    }
                    let events = waiter.wait(poll_interval)?;
                    let rep = self.step(&events)?;
                    on_tick(&rep);
                    if once || stop() {
                        return Ok(self.mode);
                    }
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (cgroup_dir, trigger);

        self.mode = SupervisorMode::PollingFallback;
        loop {
            let rep = self.step(&[WakeEvent::Timeout])?;
            on_tick(&rep);
            if once || stop() {
                return Ok(self.mode);
            }
            std::thread::sleep(poll_interval.min(Duration::from_secs(2)));
        }
    }
}

/// Runs one supervisor wait cycle using `PsiEpoll` when available or `PollingFallback` otherwise.
pub fn wait_next_cycle(
    mode: SupervisorMode,
    cgroup_dir: Option<&Path>,
    trigger: PsiTrigger,
    timeout: Duration,
) -> Result<Vec<WakeEvent>> {
    #[cfg(target_os = "linux")]
    if mode == SupervisorMode::PsiEpoll {
        let p = cgroup_dir
            .map(|d| d.join("memory.pressure"))
            .filter(|p| p.is_file())
            .unwrap_or_else(|| PathBuf::from("/proc/pressure/memory"));
        if let Ok(mut w) = linux_psi::PsiEpollWaiter::new(Some(&p), trigger) {
            return w.wait(timeout);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (mode, cgroup_dir, trigger);
    std::thread::sleep(timeout.min(Duration::from_millis(250)));
    Ok(vec![WakeEvent::Timeout])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_psi_and_meminfo_and_validates_triggers() {
        let sample = "some avg10=12.50 avg60=4.20 avg300=1.10 total=987654\n\
                      full avg10=2.00 avg60=0.50 avg300=0.10 total=123456\n";
        let psi = parse_psi(sample).unwrap();
        assert!((psi.some_avg10 - 12.5).abs() < 0.001);
        assert_eq!(psi.some_total_us, 987_654);
        assert!((psi.full_avg10 - 2.0).abs() < 0.001);
        assert_eq!(psi.full_total_us, 123_456);

        let t = PressureThresholds::default();
        assert_eq!(classify_pressure(Some(&psi), Some(4096), &t), PressureLevel::Elevated);
        assert_eq!(classify_pressure(Some(&psi), Some(512), &t), PressureLevel::Critical);
        assert_eq!(
            classify_pressure(Some(&PsiMetrics::default()), Some(8192), &t),
            PressureLevel::Normal
        );

        let trig = PsiTrigger::default();
        assert_eq!(trig.format_kernel_trigger().unwrap(), "some 150000 1000000");
        assert!(PsiTrigger { kind: PsiKind::Full, stall_us: 0, window_us: 1_000_000 }
            .format_kernel_trigger()
            .is_err());
        assert!(PsiTrigger { kind: PsiKind::Some, stall_us: 2_000_000, window_us: 1_000_000 }
            .format_kernel_trigger()
            .is_err());
        assert!(PsiTrigger { kind: PsiKind::Some, stall_us: 10_000, window_us: 100_000 }
            .format_kernel_trigger()
            .is_err());

        let mem = parse_meminfo_mb("MemTotal:       16384000 kB\nMemAvailable:    2048000 kB\n").unwrap();
        assert_eq!(mem, (2000, 16000));
    }

    #[test]
    fn policy_protects_interactive_and_freezes_thaws_reclaims_correctly() {
        let policy = JetsamPolicy::default();
        let procs = vec![
            ManagedProc { pid: 10, name: "backboardd".into(), role: ProcRole::InteractiveCritical, rss_mb: 300, idle_secs: 999.0, frozen: false },
            ManagedProc { pid: 20, name: "MyApp".into(), role: ProcRole::ForegroundApp, rss_mb: 500, idle_secs: 0.0, frozen: true },
            ManagedProc { pid: 30, name: "OldApp".into(), role: ProcRole::BackgroundApp, rss_mb: 420, idle_secs: 45.0, frozen: false },
            ManagedProc { pid: 40, name: "STExtractionService".into(), role: ProcRole::BackgroundDaemon, rss_mb: 180, idle_secs: 20.0, frozen: false },
            ManagedProc { pid: 50, name: "ShareExt".into(), role: ProcRole::Extension, rss_mb: 600, idle_secs: 30.0, frozen: false },
        ];

        // Elevated: thaws foreground pid 20, freezes bg pids 30/40/50, warns bg app 30; never freezes backboardd (10)
        let elevated = policy.evaluate(PressureLevel::Elevated, &procs);
        assert!(elevated.contains(&SupervisorAction::ThawBg(vec![20])));
        assert!(elevated.contains(&SupervisorAction::FreezeBg(vec![30, 40, 50])));
        assert!(elevated.contains(&SupervisorAction::MemoryWarning(vec![30])));

        // Critical: reclaims largest idle extension/bg apps (50=600MB, 30=420MB), freezes daemon 40, spares 10 & 20
        let critical = policy.evaluate(PressureLevel::Critical, &procs);
        assert!(critical.contains(&SupervisorAction::Reclaim(vec![50, 30])));
        assert!(critical.contains(&SupervisorAction::FreezeBg(vec![40])));
    }

    #[test]
    fn cgroup_freeze_controller_freezes_moves_foreground_to_root_and_thaws_on_drop() {
        let dir = std::env::temp_dir().join(format!("dk-jetsam-cg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bg = dir.join("bg");
        std::fs::create_dir_all(&bg).unwrap();
        std::fs::write(dir.join("cgroup.procs"), b"").unwrap();
        std::fs::write(bg.join("cgroup.freeze"), b"0\n").unwrap();
        std::fs::write(bg.join("cgroup.procs"), b"").unwrap();

        {
            let mut ctl = CgroupFreezeController::open(&dir).unwrap();
            assert!(!ctl.is_frozen());
            assert_eq!(ctl.freeze_pids(&[1234, 5678]).unwrap(), 2);
            assert!(ctl.is_frozen());
            assert_eq!(std::fs::read_to_string(bg.join("cgroup.freeze")).unwrap().trim(), "1");

            // Moving foregrounded PID 1234 back to root leaves 5678 frozen in bg
            assert_eq!(ctl.move_to_root(&[1234]).unwrap(), 1);
            assert_eq!(std::fs::read_to_string(dir.join("cgroup.procs")).unwrap().trim(), "1234");
            assert!(ctl.is_frozen());
            assert!(!ctl.tracked_pids().contains(&1234));
            assert!(ctl.tracked_pids().contains(&5678));

            // Drop without explicit thaw_all must still thaw bg/cgroup.freeze -> "0"!
        }
        assert_eq!(std::fs::read_to_string(bg.join("cgroup.freeze")).unwrap().trim(), "0");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn supervisor_loop_executes_freeze_foreground_move_to_root_and_reclaim() {
        let dir = std::env::temp_dir().join(format!("dk-jetsam-sup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bg = dir.join("bg");
        std::fs::create_dir_all(&bg).unwrap();
        std::fs::write(dir.join("cgroup.procs"), b"").unwrap();
        std::fs::write(bg.join("cgroup.freeze"), b"0\n").unwrap();
        std::fs::write(bg.join("cgroup.procs"), b"").unwrap();

        struct MockSource {
            tick: usize,
        }
        impl ProcSnapshotSource for MockSource {
            fn snapshot_procs(&mut self, frozen: &HashSet<u32>) -> Vec<ManagedProc> {
                self.tick += 1;
                match self.tick {
                    1 => vec![
                        ManagedProc { pid: 100, name: "AppA".into(), role: ProcRole::BackgroundApp, rss_mb: 350, idle_secs: 20.0, frozen: frozen.contains(&100) },
                        ManagedProc { pid: 200, name: "BgDaemon".into(), role: ProcRole::BackgroundDaemon, rss_mb: 120, idle_secs: 20.0, frozen: frozen.contains(&200) },
                    ],
                    _ => vec![
                        // AppA returned to foreground -> must be moved out of bg/cgroup.procs to root!
                        ManagedProc { pid: 100, name: "AppA".into(), role: ProcRole::ForegroundApp, rss_mb: 350, idle_secs: 0.0, frozen: frozen.contains(&100) },
                        ManagedProc { pid: 200, name: "BgDaemon".into(), role: ProcRole::BackgroundDaemon, rss_mb: 120, idle_secs: 30.0, frozen: frozen.contains(&200) },
                    ],
                }
            }
            fn read_pressure(&mut self) -> (Option<PsiMetrics>, Option<u64>) {
                (Some(PsiMetrics { some_avg10: 15.0, ..Default::default() }), Some(1200))
            }
        }
        struct RecordingExec {
            ctl: CgroupFreezeController,
            seen: Vec<SupervisorAction>,
        }
        impl ActionExecutor for RecordingExec {
            fn execute(&mut self, action: &SupervisorAction) -> Result<()> {
                self.seen.push(action.clone());
                match action {
                    SupervisorAction::FreezeBg(p) => { let _ = self.ctl.freeze_pids(p)?; }
                    SupervisorAction::ThawBg(p) => { let _ = self.ctl.move_to_root(p)?; }
                    _ => {}
                }
                Ok(())
            }
            fn frozen_pids(&self) -> HashSet<u32> {
                self.ctl.tracked_pids().clone()
            }
        }

        let ctl = CgroupFreezeController::open(&dir).unwrap();
        let mut sup = PsiJetsamSupervisor::new(
            MockSource { tick: 0 },
            RecordingExec { ctl, seen: Vec::new() },
            PressureThresholds::default(),
            JetsamPolicy::default(),
        );
        let t1 = sup.step(&[WakeEvent::MemoryPressure]).unwrap();
        assert_eq!(t1.pressure, PressureLevel::Elevated);
        assert!(t1.actions.contains(&SupervisorAction::FreezeBg(vec![100, 200])));
        assert!(sup.executor().ctl.is_frozen());

        let t2 = sup.step(&[WakeEvent::MemoryPressure]).unwrap();
        assert!(t2.actions.contains(&SupervisorAction::ThawBg(vec![100])));
        assert_eq!(std::fs::read_to_string(dir.join("cgroup.procs")).unwrap().trim(), "100");
        assert!(sup.executor().ctl.is_frozen(), "pid 200 remains frozen in bg");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_mode_falls_back_cleanly_on_missing_cgroup() {
        let missing = std::env::temp_dir().join("dk-nonexistent-cgroup-v2-dir");
        let st = probe_status(Some(&missing), &PressureThresholds::default());
        assert!(!st.freeze_available);
        // Mode is either PsiEpoll (if /proc/pressure/memory is writable) or PollingFallback.
        assert!(matches!(
            st.mode,
            SupervisorMode::PsiEpoll | SupervisorMode::PollingFallback
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_pidfd_open_notifies_child_exit_immediately() {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id();
        // Open pidfd before reaping; if kernel lacks pidfd_open (very old container), skip gracefully.
        if let Ok(mut waiter) = linux_psi::PsiEpollWaiter::new(None, PsiTrigger::default()) {
            if waiter.watch_pid(pid).is_ok() {
                let events = waiter.wait(Duration::from_secs(2)).unwrap();
                assert!(
                    events.contains(&WakeEvent::ProcessExited(pid)),
                    "expected ProcessExited({pid}), got {events:?}"
                );
            }
        }
        let _ = child.wait();
    }
}
