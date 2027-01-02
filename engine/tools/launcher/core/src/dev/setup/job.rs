//! The setup job: one `x86sim dev setup STEP` at a time in the background (its own session, so it outlives the hub),
//! its log, step and exit status in the dev work dir, so the hub, MCP and the CLI's --bg see the same progress
use super::super::work_dir;
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::io::{BufRead, Read};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// The steps `x86sim dev setup` (and --bg, MCP dev_setup, the hub) runs
pub const STEPS: &[&str] = &["all", "swift", "toolchain", "sdk", "repair", "verify", "lldb", "cocoapods", "swiftbuild", "metal", "carthage", "xcodegen", "tuist", "rust", "dotnet", "flutter", "xcode"];

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct Job {
    /// what runs: swift, toolchain, sdk, repair, verify, all
    pub kind: String,
    pub pid: u32,
    pub running: bool,
    /// the exit code once finished
    pub rc: Option<i32>,
    pub log: PathBuf,
    /// the installer's last "== N. step ==" heading
    pub step: String,
    /// the last line (a download's progress included)
    pub last: String,
    /// 0..1 from the steps seen so far
    pub progress: f32,
    pub started: u64,
}

fn valid_pgid_pid(pid: u32) -> Option<libc::pid_t> {
    (pid > 1 && pid <= i32::MAX as u32).then_some(pid as libc::pid_t)
}

/// Parses `(state_char, starttime_ticks)` from Linux `/proc/<pid>/stat`.
fn parse_proc_stat(stat: &str) -> Option<(char, u64)> {
    let rest = stat.rsplit(')').next()?.trim_start();
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    // Field 3 is `state`; field 22 is `starttime` (18 fields after `state`).
    let starttime = fields.nth(18)?.parse::<u64>().ok()?;
    Some((state, starttime))
}

fn proc_starttime(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat(&stat).map(|(_, st)| st)
}

/// Parses `<pid>[ <starttime>]` from `job.pid` (backwards-compatible with bare `<pid>`).
fn parse_pid_record(raw: &str) -> Option<(u32, Option<u64>)> {
    let mut parts = raw.split_whitespace();
    let pid = parts.next()?.parse::<u32>().ok()?;
    let start = parts.next().and_then(|s| s.parse::<u64>().ok());
    Some((pid, start))
}

fn looks_like_setup_job(pid: u32) -> bool {
    let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else { return false };
    let cmd = String::from_utf8_lossy(&raw);
    cmd.contains("dev\0setup\0") || cmd.contains("x86sim") || cmd.contains("darwinkit") || cmd.contains("job.rc")
}

fn alive_with_start(pid: u32, recorded_start: Option<u64>) -> bool {
    let Some(p) = valid_pgid_pid(pid) else { return false };
    if unsafe { libc::kill(p, 0) != 0 } {
        return false;
    }
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some((state, cur_start)) = parse_proc_stat(&stat) else {
        return false;
    };
    if state == 'Z' {
        return false;
    }
    match recorded_start {
        Some(expected) => cur_start == expected,
        None => looks_like_setup_job(pid),
    }
}

struct JobLock(#[allow(dead_code)] std::fs::File);

impl JobLock {
    fn acquire(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let f = std::fs::OpenOptions::new().create(true).read(true).write(true).truncate(false).open(dir.join("job.lock")).context("opening setup job lock")?;
        loop {
            let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) };
            if rc == 0 {
                return Ok(JobLock(f));
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(anyhow::Error::from(err).context("locking setup job"));
        }
    }
}

/// Streams a job log from byte 0 so step headings never scroll out once the log exceeds 256 KiB.
fn scan_log(mut reader: impl BufRead, kind: &str) -> (usize, String, String) {
    let steps = job_steps(kind);
    let mut seen = 0usize;
    let mut step = String::new();
    let mut last = String::new();
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {
                let raw = String::from_utf8_lossy(&buf);
                let l = raw.trim_end_matches(['\r', '\n']);
                if let Some(i) = steps.iter().position(|s| l.starts_with(s)) {
                    seen = seen.max(i + 1);
                }
                if l.starts_with("== ") {
                    step = l.trim_matches(|c| c == '=' || c == ' ').to_string();
                }
                if let Some(seg) = l.rsplit('\r').find(|s| !s.trim().is_empty()) {
                    last = seg.trim().to_string();
                }
            }
            Err(_) => break,
        }
    }
    (seen, step, last)
}

/// The steps a job goes through (its "== " headings), for its progress
fn job_steps(kind: &str) -> &'static [&'static str] {
    match kind {
        "swift" => &["== swift: download", "== swift: unpack", "== swift: check"],
        "verify" => &["== verify: new project", "== verify: build"],
        "lldb" => &["== swift lldb: /", "== swift lldb: download", "== swift lldb: unpack", "== swift lldb: toolchain view"],
        "cocoapods" => &["== cocoapods", "== Ruby", "== CocoaPods"],
        "swiftbuild" => &["== swiftbuild", "== download sweetpad"],
        "metal" => &["== metal: query gdmf", "== metal: download", "== metal: decrypt AEA", "== metal: extract compiler binaries", "== metal: build libmetalshim.dylib"],
        "rust" => &["rust: rustup target add"],
        "flutter" => &["== 1. Flutter's iOS engine", "== 2. Dart SDK source", "== 3. gen_snapshot", "== 4. Put it"],
        "dotnet" => &["[dotnet] .NET SDK", "[dotnet] mono toolchain", "[dotnet] dotnet workload install", "[dotnet] startup hook", "[dotnet] Xcode.app"],
        k if super::gen::is_tool(k) => super::gen::job_steps(k),
        "repair" => &["venv ok", "Installed actool", "Building OpenAppleMacrosServer"],
        // Download Xcode (account.rs get_xcode)
        "xcode" => &["== xcode: sign-in", "== xcode: download", "== xcode: verify", "== xcode: sdk", "== xcode: device types", "== xcode: done"],
        _ => &["== swift", "== 1", "== 3.", "== 4.", "== 5.", "== 6.", "Installed actool", "Building OpenAppleMacrosServer", "== 7."],
    }
}

/// The last job (running or finished), if any
pub fn job() -> Option<Job> {
    let d = work_dir();
    let raw_pid = std::fs::read_to_string(d.join("job.pid")).ok()?;
    let (pid, recorded_start) = parse_pid_record(&raw_pid)?;
    let kind = std::fs::read_to_string(d.join("job.kind")).unwrap_or_default().trim().to_string();
    let rc = std::fs::read_to_string(d.join("job.rc")).ok().and_then(|s| s.trim().parse().ok());
    let log = d.join("job.log");
    let started = std::fs::metadata(d.join("job.pid")).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
    let steps = job_steps(&kind);
    let (seen, step, last) = match std::fs::File::open(&log) {
        Ok(f) => scan_log(std::io::BufReader::new(f), &kind),
        Err(_) => (0, String::new(), String::new()),
    };
    let running = rc.is_none() && alive_with_start(pid, recorded_start);
    let mut progress = if rc == Some(0) { 1.0 } else { seen as f32 / (steps.len() as f32 + 1.0) };
    // Download Xcode: the download's own percentage within its step ("download: 41.2% ...")
    if kind == "xcode" && rc.is_none() && seen == 2 {
        if let Some(p) = last.strip_prefix("download: ").and_then(|r| r.split('%').next()).and_then(|p| p.trim().parse::<f32>().ok()) {
            progress = (1.0 + p / 100.0) / (steps.len() as f32 + 1.0);
        }
    }
    Some(Job { kind, pid, running, rc: rc.or(if running { None } else { Some(-1) }), log, step, last, progress, started })
}

pub fn tail_bytes(p: &Path, max: u64) -> String {
    let Ok(mut f) = std::fs::File::open(p) else { return String::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len > max {
        use std::io::Seek;
        let _ = f.seek(std::io::SeekFrom::Start(len - max));
    }
    let mut b = vec![];
    let _ = f.read_to_end(&mut b);
    String::from_utf8_lossy(&b).into_owned()
}

/// Starts `x86sim dev setup <kind> <args>` in the background (its own session: it outlives the GUI). One job at a time.
pub fn start_job(kind: &str, args: &[String]) -> Result<Job> {
    anyhow::ensure!(STEPS.contains(&kind), "unknown setup step {kind:?}: {}", STEPS.join(", "));
    let d = work_dir();
    let lock = JobLock::acquire(&d)?;
    if let Some(j) = job().filter(|j| j.running) {
        bail!("a setup job is already running ({}, pid {}): wait for it or cancel it", j.kind, j.pid);
    }
    for f in ["job.rc", "job.log"] {
        let _ = std::fs::remove_file(d.join(f));
    }
    std::fs::write(d.join("job.kind"), kind)?;
    let child = Command::new("setsid")
        .arg("sh")
        .arg("-c")
        .arg(r#"log=$1; rc=$2; shift 2; "$@" > "$log" 2>&1 < /dev/null; echo $? > "$rc""#)
        .arg("sh")
        .arg(d.join("job.log"))
        .arg(d.join("job.rc"))
        .arg(crate::aot::bin())
        .args(["dev", "setup"])
        .arg(kind)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("starting the setup job (setsid)")?;
    let pid = child.id();
    let record = match proc_starttime(pid) {
        Some(st) => format!("{pid} {st}"),
        None => pid.to_string(),
    };
    std::fs::write(d.join("job.pid"), record)?;
    drop(lock);
    // reap it in the background so it never lingers as a zombie of a long-lived GUI / MCP server
    std::thread::spawn(move || {
        let mut c = child;
        let _ = c.wait();
    });
    std::thread::sleep(Duration::from_millis(200));
    job().context("job vanished")
}

/// Stops the running setup job (its whole session: the installer and what it started)
pub fn cancel_job() -> Result<()> {
    let d = work_dir();
    let _lock = JobLock::acquire(&d)?;
    let j = job().filter(|j| j.running).context("no setup job is running")?;
    let pgid = valid_pgid_pid(j.pid).context("refusing to signal invalid setup job pid")?;
    let recorded_start = std::fs::read_to_string(d.join("job.pid")).ok().and_then(|s| parse_pid_record(&s)).and_then(|(_, st)| st);
    anyhow::ensure!(alive_with_start(j.pid, recorded_start), "setup job pid {} is no longer running", j.pid);
    unsafe {
        libc::kill(-pgid, libc::SIGTERM);
    }
    std::fs::write(d.join("job.rc"), "143")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_pgid_pid_rejects_kill_all_and_overflow_values() {
        assert_eq!(valid_pgid_pid(0), None);
        assert_eq!(valid_pgid_pid(1), None);
        assert_eq!(valid_pgid_pid((i32::MAX as u32) + 1), None);
        assert_eq!(valid_pgid_pid(u32::MAX), None);
        assert_eq!(valid_pgid_pid(2), Some(2));
        assert_eq!(valid_pgid_pid(i32::MAX as u32), Some(i32::MAX));
    }

    #[test]
    fn proc_stat_and_alive_guard_prevent_pid_reuse_and_zombies() {
        let stat_run = "4242 (sh (setup)) S 1 4242 4242 0 -1 4194304 1 0 0 0 0 0 0 0 20 0 1 0 555666 1000 10";
        assert_eq!(parse_proc_stat(stat_run), Some(('S', 555666)));
        let stat_zombie = "4242 (sh) Z 1 4242 4242 0 -1 4194304 1 0 0 0 0 0 0 0 20 0 1 0 555666 1000 10";
        assert_eq!(parse_proc_stat(stat_zombie), Some(('Z', 555666)));
        assert_eq!(parse_pid_record("4242 555666\n"), Some((4242, Some(555666))));
        assert_eq!(parse_pid_record("4242\n"), Some((4242, None)));
        assert_eq!(parse_pid_record("-1"), None);

        let me = std::process::id();
        let my_start = proc_starttime(me).expect("proc starttime for current process");
        assert!(alive_with_start(me, Some(my_start)));
        assert!(!alive_with_start(me, Some(my_start.wrapping_add(1))));
        assert!(!alive_with_start(1, Some(1)));
        assert!(!alive_with_start(0, None));
        assert!(!alive_with_start(u32::MAX, None));
    }

    #[test]
    fn scan_log_retains_step_headings_past_256kib() {
        let mut log = String::from("== xcode: sign-in ==\n== xcode: download ==\n");
        // Emit >300 KiB of verbose progress output after the headings.
        for i in 0..4000 {
            log.push_str(&format!("progress chunk {i:04} ......................................................................\n"));
        }
        log.push_str("download: 12.0%\rdownload: 41.5% (1.2 GB / 2.9 GB)\n");
        assert!(log.len() > 300 * 1024);

        let (seen, step, last) = scan_log(std::io::Cursor::new(log.as_bytes()), "xcode");
        assert_eq!(seen, 2);
        assert_eq!(step, "xcode: download");
        assert_eq!(last, "download: 41.5% (1.2 GB / 2.9 GB)");
    }
}
