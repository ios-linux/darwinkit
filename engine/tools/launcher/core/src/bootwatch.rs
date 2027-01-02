//! A boot that stalls or exits unexpectedly before its home screen (`guard`, run by every boot: crate::boot;
//! A64_BOOTWATCH=0: off): the phone is restarted once. A boot counts as stalled when, no home screen yet,
//!   - `launchd_sim` / `darlingserver` exits unexpectedly mid-boot (without an intentional `.stopping` marker), or
//!     `launchd_sim` never appears within `A64_STALL_START` s (default 90; darwinkit#105),
//!   - no frame with anything on it came within `A64_STALL_NOFRAME` s (default 180: a boot takes 8-20 s, a fresh
//!     device's first one up to a few minutes, with frames all along), or
//!   - the phone's processes used no CPU (under `A64_STALL_IDLE_CPU` %, default 5) for `A64_STALL_IDLE` s in a row
//!     (default 30) after the first GRACE s: a slow boot is a busy one; a hung one sits in its run loops (a lost Mach
//!     message or wakeup, a fresh device's LaunchServices database).
//!
//! At home, its input must come up too (health.rs: host/indigohid's socket answers and Apple's SimulatorHID has
//! registered) within `A64_INPUT_WAIT` s (default 60); a phone that reached home with input that never came up (about
//! one in eight cold pool starts on a loaded 8-core host, reported) is restarted like a stalled one.
//! A phone whose shell (SpringBoard ...) answers its simax reader is up, whatever the frames say (liveness.rs). The
//! restart is recorded in `<device>/.stall-restart` (its time and why): within `A64_STALL_COOLDOWN` s (default 600) of
//! one, a phone that stalls again is left as it is, for a look. The launcher's and the pool's first-boot check
//! (instance::first_boot_stalled) read and write the same record, so a stall is restarted once whoever sees it.
use crate::instance::{self, Instance, Phase};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// the phone's CPU % (all its processes) under which it counts as idle (A64_STALL_IDLE_CPU)
const IDLE_CPU: f64 = 5.0;
/// fresh-device first-boot low-CPU threshold (A64_STALL_FRESH_CPU), matching instance::first_boot_stalled
const FRESH_CPU: f64 = 30.0;
const GRACE_S: f64 = 20.0;
const POLL: Duration = Duration::from_secs(5);

fn default_home_s() -> f64 {
    // On ephemeral CI runners (typically paired with `wait home 600`), trigger active boot-logo recovery at
    // 300 s when A64_STALL_HOME is unset so the single auto-restart still has 300 s to reach Home (darwinkit#82).
    if std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true") {
        300.0
    } else {
        420.0
    }
}

fn env_s(name: &str, default: f64) -> f64 {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub(crate) const RESTART_MARKER: &str = ".stall-restart";
pub(crate) const STOPPING_MARKER: &str = ".stopping";

pub fn marker(dir: &Path) -> PathBuf {
    dir.join(RESTART_MARKER)
}

/// Written by `boot::container::stop` on intentional stops and removed before `Boot::start_container` so
/// `bootwatch::watch` can distinguish an explicit `x86sim stop` from an unexpected mid-boot container exit (#105).
pub(crate) fn stopping_marker(dir: &Path) -> PathBuf {
    dir.join(STOPPING_MARKER)
}

/// The phone was restarted for a stall within the cooldown
pub fn restarted_recently(dir: &Path) -> bool {
    let t = last_restart(dir).map_or(0.0, |r| r.0);
    now() - t < env_s("A64_STALL_COOLDOWN", 600.0)
}

/// Records a restart for a stall (`why`): the time, then the reason (atomically so concurrent readers never see a truncated file)
pub fn note_restart(dir: &Path, why: &str) {
    let _ = crate::devlife::atomic_write(&marker(dir), format!("{:.0}\n{why}\n", now()).as_bytes());
}

/// True when `f` has visible non-black content (at least 0.1% of sampled pixels > 24 in any channel).
/// iOS 27.2's centered white Apple boot logo on iPhone 17 Pro covers ~0.9% of pixels (`bright=0.009`),
/// which failed the old 1.0% (`lit * 100 >= n`) threshold and triggered false `no frame` restarts (darwinkit#82).
fn frame_is_lit(f: &crate::ring::Frame) -> bool {
    if f.w == 0 || f.h == 0 {
        return false;
    }
    let (mut n, mut lit) = (0usize, 0usize);
    for gy in 0..64usize {
        let y = gy * f.h as usize / 64;
        for gx in 0..32usize {
            let o = y * f.stride as usize + (gx * f.w as usize / 32) * 4;
            if let Some(p) = f.bgra.get(o..o + 3) {
                n += 1;
                if p.iter().any(|c| *c > 24) {
                    lit += 1;
                }
            }
        }
    }
    n > 0 && lit * 1000 >= n
}

/// The newest frame came after `after` (unix s) and has something on it (not all black)
fn lit_frame(inst: &Instance, after: f64) -> bool {
    let lit = |path: &Path| {
        crate::ring::Ring::new(path)
            .latest()
            .filter(|f| f.t_ns as f64 / 1e9 >= after)
            .is_some_and(|f| frame_is_lit(&f))
    };
    lit(&inst.ring) || inst.inner.as_ref().is_some_and(|d| lit(&d.ring))
}

#[derive(Debug, PartialEq)]
pub enum Verdict {
    /// at its home screen (or its shell answers)
    Home,
    /// stopped (or never started) while watched
    Off,
    /// stalled: why, in a sentence
    Stalled(String),
}

/// What the stall rules make of one moment of a boot: `uptime` s since launchd_sim started, a lit frame seen this boot,
/// `idle_for` s without CPU in a row, and optional `home_s` (> 0) overall deadline before home/liveness is reached.
fn judge(uptime: f64, framed: bool, idle_for: f64, no_frame_s: f64, idle_s: f64, home_s: f64) -> Option<String> {
    if !framed && uptime >= no_frame_s {
        return Some(format!("no frame {uptime:.0} s into the boot"));
    }
    if uptime >= GRACE_S && idle_for >= idle_s {
        return Some(format!("no CPU for {idle_for:.0} s, {uptime:.0} s into the boot, before its home screen"));
    }
    if home_s > 0.0 && uptime >= home_s {
        return Some(format!("stuck before home (boot logo) {uptime:.0} s into the boot"));
    }
    None
}

/// Extends `judge` with fresh-device first-boot low-CPU stall detection (matching `instance::first_boot_stalled`):
/// a brand-new device whose first boot sits below `A64_STALL_FRESH_CPU` (30%) for `idle_s` straight past
/// `A64_STALL_FRESH` (180 s) without reaching Home (e.g. LaunchServices/SpringBoard wedged while backboardd ticks
/// gently on the boot logo) is restarted once (darwinkit#82).
#[allow(clippy::too_many_arguments)]
fn judge_with_fresh(
    uptime: f64,
    framed: bool,
    idle_for: f64,
    fresh: bool,
    fresh_low_for: f64,
    no_frame_s: f64,
    idle_s: f64,
    fresh_s: f64,
    home_s: f64,
) -> Option<String> {
    if let Some(why) = judge(uptime, framed, idle_for, no_frame_s, idle_s, home_s) {
        return Some(why);
    }
    if fresh && fresh_s > 0.0 && uptime >= fresh_s && fresh_low_for >= idle_s {
        return Some(format!(
            "fresh first boot stalled (low CPU for {fresh_low_for:.0} s, {uptime:.0} s into the boot, before its home screen)"
        ));
    }
    None
}

/// At home: home, once its input is up (or the phone has none by design); else stalled (unless an intentional stop began)
fn home_input(inst: &Instance) -> Verdict {
    match crate::health::wait_input(inst, crate::safe_duration_secs(env_s("A64_INPUT_WAIT", 60.0), 60.0, 3600.0)) {
        _ if stopping_marker(&inst.dir).exists() => Verdict::Off,
        st if st.ready() || matches!(st, crate::health::InputState::None(_)) => Verdict::Home,
        st => Verdict::Stalled(format!("home screen up, input never came up ({})", st.describe())),
    }
}

/// Evaluates the case where `launchd_sim` is absent during `watch` (`st.boot_time.is_none()`):
/// - If an intentional stop is underway (`stopping == true`), exits quietly with `Verdict::Off`.
/// - If `launchd_sim` had already started (`boot_seen_at.is_some()`), its disappearance before Home is an
///   unexpected container crash (`darlingserver` / `launchd_sim` died while `x86sim-boot` remained alive in
///   `Phase::Starting`), which must trigger auto-restart instead of deadlocking `wait home` (darwinkit#105).
/// - If `launchd_sim` never appeared within `start_timeout_s`, also reports `Verdict::Stalled`.
fn judge_missing_launchd(boot_seen_at: Option<f64>, now_s: f64, elapsed_s: f64, stopping: bool, start_timeout_s: f64) -> Option<Verdict> {
    if stopping {
        return Some(Verdict::Off);
    }
    if let Some(b) = boot_seen_at {
        return Some(Verdict::Stalled(format!(
            "container exited unexpectedly {:.0} s into the boot, before its home screen",
            (now_s - b).max(0.0)
        )));
    }
    if start_timeout_s > 0.0 && elapsed_s >= start_timeout_s {
        return Some(Verdict::Stalled(format!("launchd_sim never started within {elapsed_s:.0} s")));
    }
    None
}

/// Watches a boot until it reaches home, stops, or stalls. `test` (A64_STALL_TEST=1): home never counts.
pub fn watch(inst: &Instance, test: bool) -> Verdict {
    let (no_frame_s, idle_s, idle_cpu, fresh_s, fresh_cpu, home_s, start_timeout_s) = (
        env_s("A64_STALL_NOFRAME", 180.0),
        env_s("A64_STALL_IDLE", 30.0),
        env_s("A64_STALL_IDLE_CPU", IDLE_CPU),
        env_s("A64_STALL_FRESH", 180.0),
        env_s("A64_STALL_FRESH_CPU", FRESH_CPU),
        env_s("A64_STALL_HOME", default_home_s()),
        env_s("A64_STALL_START", 90.0),
    );
    let mut mon = instance::Monitor::default();
    let t0 = Instant::now();
    let (mut framed, mut idle_since, mut fresh_low_since): (bool, Option<Instant>, Option<Instant>) = (false, None, None);
    let mut boot = None;
    loop {
        if stopping_marker(&inst.dir).exists() {
            return Verdict::Off;
        }
        let Some(st) = mon.poll(std::slice::from_ref(inst)).into_iter().next() else { return Verdict::Off };
        match st.phase {
            Phase::Running if !test => return home_input(inst),
            Phase::Stopping => return Verdict::Off,
            Phase::Off if boot.is_none() && t0.elapsed() > Duration::from_secs(60) => return Verdict::Off,
            _ => {}
        }
        if let (Some(b), Some(up)) = (st.boot_time, st.uptime_s) {
            if boot.is_some_and(|x: f64| (x - b).abs() > 1.0) {
                // another boot (restarted by someone else): start over
                framed = false;
                idle_since = None;
                fresh_low_since = None;
            }
            boot = Some(b);
            framed = framed || lit_frame(inst, b - 2.0);
            // the first poll has no CPU figure yet (sampled between polls)
            let now = Instant::now();
            if st.cpu_pct < idle_cpu && t0.elapsed() > POLL / 2 {
                idle_since.get_or_insert(now);
            } else {
                idle_since = None;
            }
            if st.fresh && st.cpu_pct < fresh_cpu && t0.elapsed() > POLL / 2 {
                fresh_low_since.get_or_insert(now);
            } else {
                fresh_low_since = None;
            }
            let idle_for = idle_since.map(|t| now.duration_since(t).as_secs_f64()).unwrap_or(0.0);
            let fresh_low_for = fresh_low_since.map(|t| now.duration_since(t).as_secs_f64()).unwrap_or(0.0);
            if let Some(why) = judge_with_fresh(up, framed, idle_for, st.fresh, fresh_low_for, no_frame_s, idle_s, fresh_s, home_s) {
                // a shell that answers its reader is up: its home frame is only not recognised
                if !test && crate::liveness::check(inst, b).responsive == Some(true) {
                    return home_input(inst);
                }
                return Verdict::Stalled(why);
            }
        } else {
            idle_since = None;
            fresh_low_since = None;
            if let Some(v) = judge_missing_launchd(boot, now(), t0.elapsed().as_secs_f64(), stopping_marker(&inst.dir).exists(), start_timeout_s) {
                if v == Verdict::Off {
                    return Verdict::Off;
                }
                // Confirm over 3 s so a concurrent intentional `x86sim stop` (which writes `.stopping` and
                // terminates `x86sim-boot` within <=1.5 s) or a brief /proc blip never triggers a spurious restart.
                std::thread::sleep(Duration::from_secs(3));
                if stopping_marker(&inst.dir).exists() {
                    return Verdict::Off;
                }
                let Some(st2) = mon.poll(std::slice::from_ref(inst)).into_iter().next() else { return Verdict::Off };
                match st2.phase {
                    Phase::Running if !test => return home_input(inst),
                    Phase::Stopping => return Verdict::Off,
                    _ => {}
                }
                if st2.boot_time.is_none() {
                    if let Some(v2) = judge_missing_launchd(boot, now(), t0.elapsed().as_secs_f64(), stopping_marker(&inst.dir).exists(), start_timeout_s) {
                        return v2;
                    }
                }
            }
        }
        std::thread::sleep(POLL);
    }
}

/// When the phone was last restarted for a stall, and why
pub fn last_restart(dir: &Path) -> Option<(f64, String)> {
    let t = std::fs::read_to_string(marker(dir)).ok()?;
    let mut l = t.lines();
    Some((l.next()?.trim().parse().ok()?, l.next().unwrap_or("").to_string()))
}

/// Watches a boot (`watch`); a stalled one gets its diagnostics saved to <state>/stall-<time>/ (the launchd log, every
/// thread of the phone's processes: comm, wchan, syscall), a line in <state>/bootwatch.log and the boot's log, and one
/// restart, outside this boot (the restart's stop ends it) in a transient scope (a service's end would kill the
/// restarted boot). Within the cooldown a phone that stalls again is left as it is, for a look. A64_STALL_CORES=1 also
/// takes cores of fork children stuck on a futex (a single thread in __futex_wait: launchd's spawn children were): the
/// registers name the lock; their signal handlers may swallow one signal, so QUIT, then ABRT, then SEGV.
pub fn guard(dev: &Path, st: &Path, prefix: &Path, at_home: impl FnOnce()) {
    let inst = instance::load(dev);
    crate::log::to_file("bootwatch", &st.join("bootwatch.log"), true);
    let _c = crate::log::component("bootwatch");
    let v = watch(&inst, std::env::var("A64_STALL_TEST").is_ok_and(|v| v == "1"));
    tracing::debug!("{v:?}");
    let Verdict::Stalled(why) = v else {
        if v == Verdict::Home {
            // Release boot concurrency claim immediately upon reaching Home (OPT-O2-1 / HIGH-5).
            let _ = crate::limits::Claim::release_at_home(dev, None);
            at_home();
        }
        return;
    };
    if stopping_marker(dev).exists() {
        return;
    }
    if restarted_recently(dev) {
        return tracing::warn!("{}: stalled again ({why}), within {:.0} s of the last restart: left as it is", inst.name, env_s("A64_STALL_COOLDOWN", 600.0));
    }
    note_restart(dev, &why);
    let now = crate::capture::local_time(now()).replace('-', "").replace(' ', "-").replace(':', "");
    let out = st.join(format!("stall-{now}"));
    let _ = std::fs::create_dir_all(&out);
    let _ = std::fs::copy(st.join("launchd.log"), out.join("launchd.log"));
    let (env_a, env_b) = (format!("DPREFIX={}", prefix.display()), format!("__mldr_sockpath={}/.darlingserver.sock", prefix.display()));
    let phone: Vec<crate::boot::proc::Proc> = crate::boot::proc::Proc::all().filter(|p| p.env().iter().any(|kv| *kv == env_a || *kv == env_b)).collect();
    let rd = |p: String| std::fs::read_to_string(p).unwrap_or_default().trim().to_string();
    let mut threads = String::new();
    for p in &phone {
        for t in std::fs::read_dir(format!("/proc/{}/task", p.0)).into_iter().flatten().flatten() {
            let t = t.path();
            let sc = rd(format!("{}/syscall", t.display()));
            let sc: Vec<&str> = sc.split(' ').take(3).collect();
            threads += &format!(
                "{} {} {} {} {} {}\n",
                p.comm(),
                p.0,
                t.file_name().unwrap_or_default().to_string_lossy(),
                rd(format!("{}/comm", t.display())),
                rd(format!("{}/wchan", t.display())),
                sc.join(" ")
            );
        }
    }
    let _ = std::fs::write(out.join("threads.txt"), threads);
    // Capture current framecheck stats and guest/host daemon log tails for post-mortem diagnosis (darwinkit#82).
    let (_, fc_line) = crate::framecheck::Source::new(Some(inst.ring.clone())).check("home", None);
    let _ = std::fs::write(out.join("framecheck.txt"), format!("{fc_line}\n"));
    let mut diag = String::new();
    let tail_file = |buf: &mut String, label: &str, path: &Path, max_bytes: usize| {
        if let Ok(bytes) = std::fs::read(path) {
            let start = bytes.len().saturating_sub(max_bytes);
            let text = String::from_utf8_lossy(&bytes[start..]);
            buf.push_str(&format!("=== {label} ({}) ===\n{text}\n", path.display()));
        }
    };
    tail_file(&mut diag, "lsim.out", &st.join("lsim.out"), 8192);
    tail_file(&mut diag, "launcher-boot.log", &crate::instance::boot_log(&inst), 8192);
    if let Ok(entries) = std::fs::read_dir(st) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("mtlvk") && name.ends_with(".log") {
                tail_file(&mut diag, &name, &e.path(), 8192);
            }
        }
    }
    let guest_logs = dev.join("data/var/log");
    for log_name in [
        "com.apple.SpringBoard.log",
        "com.apple.backboardd.log",
        "com.apple.lsd.log",
        "com.apple.metalhostd.log",
        "com.apple.runningboardd.log",
    ] {
        tail_file(&mut diag, log_name, &guest_logs.join(log_name), 8192);
    }
    if !diag.is_empty() {
        let _ = std::fs::write(out.join("daemon-logs.txt"), diag);
    }
    if std::env::var("A64_STALL_CORES").is_ok_and(|v| v == "1") {
        for p in phone.iter().filter(|p| std::fs::read_dir(format!("/proc/{}/task", p.0)).map(|d| d.count()).unwrap_or(0) == 1 && rd(format!("/proc/{}/wchan", p.0)) == "__futex_wait") {
            let _ =
                std::fs::OpenOptions::new().create(true).append(true).open(out.join("forkstuck.txt")).and_then(|mut f| std::io::Write::write_all(&mut f, format!("{} {}\n", p.0, p.comm()).as_bytes()));
            for sig in [libc::SIGQUIT, libc::SIGABRT, libc::SIGSEGV] {
                if !p.alive() {
                    break;
                }
                crate::boot::proc::kill(p.0, sig);
                std::thread::sleep(Duration::from_secs(3));
            }
            std::thread::sleep(Duration::from_secs(2));
            let _ = std::process::Command::new("coredumpctl").args(["--no-pager", "dump", &p.0.to_string(), "-o"]).arg(out.join(format!("core.{}", p.0))).output();
        }
    }
    if stopping_marker(dev).exists() {
        return;
    }
    tracing::warn!("{}: boot stalled ({why}): restarting it once (diagnostics in {})", inst.name, out.display());
    let aot = crate::aot::bin();
    let ph = dev.file_name().unwrap_or_default().to_string_lossy();
    let unit = format!("--unit=x86sim-bootwatch-{}-{now}", ph.strip_prefix("device-a64-").unwrap_or(&ph));
    let mut c = std::process::Command::new("systemd-run");
    c.args(["--user", "--quiet", "--scope", &unit]).arg(&aot).arg("aot");
    if !crate::sim::user_systemd() {
        c = crate::aot::tool("aot");
    }
    c.arg("--device").arg(dev).args(["sim", "restart"]).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    let _ = crate::boot::proc::spawn_detached(&mut c, true, false);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stall_rules() {
        // a busy boot with frames below home_s (or with home_s disabled): never
        assert_eq!(judge(400.0, true, 0.0, 180.0, 30.0, 0.0), None);
        assert_eq!(judge(400.0, true, 0.0, 180.0, 30.0, 420.0), None);
        // Apple boot-logo stall (framed=true, active CPU, never reaches home): caught at home_s
        assert!(judge(420.0, true, 0.0, 180.0, 30.0, 420.0).unwrap().contains("before home"));
        // no frame: only after the limit
        assert_eq!(judge(170.0, false, 0.0, 180.0, 30.0, 420.0), None);
        assert!(judge(181.0, false, 0.0, 180.0, 30.0, 420.0).unwrap().starts_with("no frame"));
        // idle: 30 s in a row, after the grace
        assert_eq!(judge(40.0, true, 29.0, 180.0, 30.0, 420.0), None);
        assert!(judge(40.0, true, 30.0, 180.0, 30.0, 420.0).unwrap().starts_with("no CPU for 30 s"));
        assert_eq!(judge(15.0, true, 30.0, 180.0, 30.0, 420.0), None);
        let d = std::env::temp_dir().join(format!("bootwatch-test-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        assert!(!restarted_recently(&d));
        note_restart(&d, "test");
        assert!(restarted_recently(&d));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn lit_frame_recognizes_ios_boot_logo_and_rejects_black() {
        let make = |w: u32, h: u32, lit_box: Option<(u32, u32, u32, u32)>| {
            let stride = w * 4;
            let mut bgra = vec![0u8; (stride * h) as usize];
            if let Some((x0, y0, x1, y1)) = lit_box {
                for y in y0..y1 {
                    for x in x0..x1 {
                        let o = (y * stride + x * 4) as usize;
                        bgra[o..o + 4].copy_from_slice(&[255, 255, 255, 255]);
                    }
                }
            }
            crate::ring::Frame { w, h, stride, seq: 1, t_ns: 0, bgra }
        };
        // Pure black screen -> not lit
        assert!(!frame_is_lit(&make(804, 1748, None)));
        // Centered 0.9% white Apple boot logo on 804x1748 iPhone 17 Pro (~76x166 px = 0.898% area; darwinkit#82)
        assert!(frame_is_lit(&make(804, 1748, Some((364, 791, 440, 957)))));
        // Zero-dimension frame -> not lit
        assert!(!frame_is_lit(&crate::ring::Frame { w: 0, h: 0, stride: 0, seq: 0, t_ns: 0, bgra: vec![] }));
    }

    #[test]
    fn fresh_first_boot_stall_rules() {
        // Busy fresh boot (fresh_low_for = 0) past 180s is never falsely killed
        assert_eq!(judge_with_fresh(210.0, true, 0.0, true, 0.0, 180.0, 30.0, 180.0, 300.0), None);
        // Fresh boot with low CPU (<30%) sustained for 30s past 180s -> caught even while >5% idle_cpu
        let why = judge_with_fresh(185.0, true, 0.0, true, 30.0, 180.0, 30.0, 180.0, 300.0).unwrap();
        assert!(why.contains("fresh first boot stalled"), "{why}");
        // Non-fresh device (already reached home previously) does not trigger fresh first-boot rule
        assert_eq!(judge_with_fresh(185.0, true, 0.0, false, 30.0, 180.0, 30.0, 180.0, 300.0), None);
        // Fresh boot before fresh_s deadline does not trigger early
        assert_eq!(judge_with_fresh(150.0, true, 0.0, true, 35.0, 180.0, 30.0, 180.0, 300.0), None);
    }

    #[test]
    fn missing_launchd_distinguishes_crash_from_intentional_stop() {
        // Intentional stop (.stopping marker) always yields Verdict::Off, never restarts.
        assert_eq!(judge_missing_launchd(Some(1000.0), 1065.0, 65.0, true, 90.0), Some(Verdict::Off));
        assert_eq!(judge_missing_launchd(None, 1100.0, 100.0, true, 90.0), Some(Verdict::Off));
        // Unexpected mid-boot disappearance after launchd_sim started -> Verdict::Stalled for auto-restart (#105).
        match judge_missing_launchd(Some(1000.0), 1065.0, 65.0, false, 90.0) {
            Some(Verdict::Stalled(why)) => assert!(why.contains("container exited unexpectedly 65 s"), "{why}"),
            other => panic!("expected Stalled, got {other:?}"),
        }
        // Before launchd_sim starts and before start_timeout_s: still starting, wait.
        assert_eq!(judge_missing_launchd(None, 1020.0, 20.0, false, 90.0), None);
        // launchd_sim never appears within start_timeout_s -> Verdict::Stalled; disabled when start_timeout_s == 0.
        match judge_missing_launchd(None, 1095.0, 95.0, false, 90.0) {
            Some(Verdict::Stalled(why)) => assert!(why.contains("launchd_sim never started within 95 s"), "{why}"),
            other => panic!("expected Stalled, got {other:?}"),
        }
        assert_eq!(judge_missing_launchd(None, 1095.0, 95.0, false, 0.0), None);
        // Backward wall-clock skew clamps cleanly to 0 s instead of negative duration.
        match judge_missing_launchd(Some(1050.0), 1000.0, 10.0, false, 90.0) {
            Some(Verdict::Stalled(why)) => assert!(why.contains("container exited unexpectedly 0 s"), "{why}"),
            other => panic!("expected Stalled, got {other:?}"),
        }
    }
}
