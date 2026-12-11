//! The setup job: one `x86sim dev setup STEP` at a time in the background (its own session, so it outlives the hub),
//! its log, step and exit status in the dev work dir, so the hub, MCP and the CLI's --bg see the same progress
use super::super::work_dir;
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::io::Read;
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

fn alive(pid: u32) -> bool {
    pid > 0 && unsafe { libc::kill(pid as i32, 0) == 0 } && !std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| s.rsplit(')').next().is_some_and(|r| r.trim_start().starts_with('Z')))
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
    let pid: u32 = std::fs::read_to_string(d.join("job.pid")).ok()?.trim().parse().ok()?;
    let kind = std::fs::read_to_string(d.join("job.kind")).unwrap_or_default().trim().to_string();
    let rc = std::fs::read_to_string(d.join("job.rc")).ok().and_then(|s| s.trim().parse().ok());
    let log = d.join("job.log");
    let started = std::fs::metadata(d.join("job.pid")).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
    let text = tail_bytes(&log, 256 * 1024);
    let steps = job_steps(&kind);
    let mut seen = 0usize;
    let mut step = String::new();
    for l in text.lines() {
        if let Some(i) = steps.iter().position(|s| l.starts_with(s)) {
            seen = seen.max(i + 1);
        }
        if l.starts_with("== ") {
            step = l.trim_matches(|c| c == '=' || c == ' ').to_string();
        }
    }
    let last = text.lines().rev().map(|l| l.rsplit('\r').find(|s| !s.trim().is_empty()).unwrap_or("").trim().to_string()).find(|l| !l.is_empty()).unwrap_or_default();
    let running = rc.is_none() && alive(pid);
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
    if let Some(j) = job().filter(|j| j.running) {
        bail!("a setup job is already running ({}, pid {}): wait for it or cancel it", j.kind, j.pid);
    }
    anyhow::ensure!(STEPS.contains(&kind), "unknown setup step {kind:?}: {}", STEPS.join(", "));
    let d = work_dir();
    std::fs::create_dir_all(&d)?;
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
    std::fs::write(d.join("job.pid"), child.id().to_string())?;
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
    let j = job().filter(|j| j.running).context("no setup job is running")?;
    unsafe {
        libc::kill(-(j.pid as i32), libc::SIGTERM);
    }
    std::fs::write(work_dir().join("job.rc"), "143")?;
    Ok(())
}
