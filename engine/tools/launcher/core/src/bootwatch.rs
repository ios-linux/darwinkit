//! A boot that stalls before its home screen (`guard`, run by every boot: crate::boot; A64_BOOTWATCH=0: off): the phone
//! is restarted once. A boot counts as stalled when, its launchd_sim up and no home screen yet,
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
const GRACE_S: f64 = 20.0;
const POLL: Duration = Duration::from_secs(5);

fn env_s(name: &str, default: f64) -> f64 {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub fn marker(dir: &Path) -> PathBuf {
    dir.join(".stall-restart")
}

/// The phone was restarted for a stall within the cooldown
pub fn restarted_recently(dir: &Path) -> bool {
    let t = last_restart(dir).map_or(0.0, |r| r.0);
    now() - t < env_s("A64_STALL_COOLDOWN", 600.0)
}

/// Records a restart for a stall (`why`): the time, then the reason
pub fn note_restart(dir: &Path, why: &str) {
    let _ = std::fs::write(marker(dir), format!("{:.0}\n{why}\n", now()));
}

/// The newest frame came after `after` (unix s) and has something on it (not all black)
fn lit_frame(inst: &Instance, after: f64) -> bool {
    let lit = |path: &Path| {
        crate::ring::Ring::new(path).latest().filter(|f| f.t_ns as f64 / 1e9 >= after && f.w > 0 && f.h > 0).is_some_and(|f| {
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
            n > 0 && lit * 100 >= n
        })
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

/// At home: home, once its input is up (or the phone has none by design); else stalled
fn home_input(inst: &Instance) -> Verdict {
    match crate::health::wait_input(inst, Duration::from_secs_f64(env_s("A64_INPUT_WAIT", 60.0))) {
        st if st.ready() || matches!(st, crate::health::InputState::None(_)) => Verdict::Home,
        st => Verdict::Stalled(format!("home screen up, input never came up ({})", st.describe())),
    }
}

/// Watches a boot until it reaches home, stops, or stalls. `test` (A64_STALL_TEST=1): home never counts.
pub fn watch(inst: &Instance, test: bool) -> Verdict {
    let (no_frame_s, idle_s, idle_cpu, home_s) = (
        env_s("A64_STALL_NOFRAME", 180.0),
        env_s("A64_STALL_IDLE", 30.0),
        env_s("A64_STALL_IDLE_CPU", IDLE_CPU),
        env_s("A64_STALL_HOME", 420.0),
    );
    let mut mon = instance::Monitor::default();
    let t0 = Instant::now();
    let (mut framed, mut idle_since): (bool, Option<Instant>) = (false, None);
    let mut boot = None;
    loop {
        let Some(st) = mon.poll(std::slice::from_ref(inst)).into_iter().next() else { return Verdict::Off };
        match st.phase {
            Phase::Running if !test => return home_input(inst),
            Phase::Off | Phase::Stopping if t0.elapsed() > Duration::from_secs(60) || st.phase == Phase::Stopping => return Verdict::Off,
            _ => {}
        }
        if let (Some(b), Some(up)) = (st.boot_time, st.uptime_s) {
            if boot.is_some_and(|x: f64| (x - b).abs() > 1.0) {
                // another boot (restarted by someone else): start over
                framed = false;
                idle_since = None;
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
            let idle_for = idle_since.map(|t| now.duration_since(t).as_secs_f64()).unwrap_or(0.0);
            if let Some(why) = judge(up, framed, idle_for, no_frame_s, idle_s, home_s) {
                // a shell that answers its reader is up: its home frame is only not recognised
                if !test && crate::liveness::check(inst, b).responsive == Some(true) {
                    return home_input(inst);
                }
                return Verdict::Stalled(why);
            }
        } else {
            idle_since = None;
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
            at_home();
        }
        return;
    };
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
}
