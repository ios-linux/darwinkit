//! Screen recording you start and stop (MCP `sim_record_video action=start|stop|status`, CLI `x86sim record`):
//! the recorder is `x86sim ctl simctl io recordVideo` (crate::simctl::record: simfb's frame ring to ffmpeg), run in the
//! background with --secs = max_secs; stop sends it SIGTERM (by the pid recorded at start), which it takes as Ctrl-C: ffmpeg finishes
//! the file (moov atom) and the recorder exits. One recording per device; its state is a small JSON file in the scratch
//! dir (record-<device id>.json).
use crate::aot::{repo_root, scratch};
use crate::instance::Instance;
use crate::json::Schema;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Rec {
    pid: u32,
    path: PathBuf,
    started: f64,
    max_secs: f64,
    log: PathBuf,
}

fn state_file(inst: &Instance) -> PathBuf {
    scratch().join(format!("record-{}.json", inst.id))
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Is `pid` still our recorder (its command line names recordVideo and the file): never signal a pid reused since
fn ours(r: &Rec) -> bool {
    let cl = std::fs::read(format!("/proc/{}/cmdline", r.pid)).map(|b| String::from_utf8_lossy(&b).replace('\0', " ")).unwrap_or_default();
    let st = std::fs::read_to_string(format!("/proc/{}/stat", r.pid)).unwrap_or_default();
    let zombie = st.rsplit(')').next().is_some_and(|x| x.trim_start().starts_with('Z'));
    !zombie && cl.contains("recordVideo") && cl.contains(&*r.path.to_string_lossy())
}

fn load(inst: &Instance) -> Option<Rec> {
    serde_json::from_slice(&std::fs::read(state_file(inst)).ok()?).ok()
}

/// A recording's state (`x86sim record`, MCP sim_record_video action=start|stop|status); MCP sim_record_video secs=N: the
/// finished file (stopped)
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct Recording {
    pub schema: Schema<1>,
    pub phone: String,
    /// the recorder is running
    pub recording: bool,
    /// it ended: stop's answer
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stopped: bool,
    /// the recorder's pid (start)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// the .mp4
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    /// its size so far
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// how long it has recorded
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// when it stops by itself
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_ms: Option<u64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
}

fn ms(secs: f64) -> Option<u64> {
    Some((secs * 1000.0).round() as u64)
}

fn file_info(inst: &Instance, p: &Path) -> Recording {
    Recording { phone: inst.name.clone(), path: Some(p.to_path_buf()), bytes: Some(std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)), ..Default::default() }
}

/// Starts recording into `path` (an .mp4), at most `max_secs`; returns at once
pub fn start(inst: &Instance, path: &Path, max_secs: f64, codec: &str) -> Result<Recording> {
    if let Some(r) = load(inst).filter(ours) {
        bail!("{} is already being recorded into {} (pid {}): stop it first", inst.name, r.path.display(), r.pid);
    }
    anyhow::ensure!(!path.as_os_str().is_empty() && !path.to_string_lossy().starts_with('-'), "path: the .mp4 to write");
    anyhow::ensure!(matches!(codec, "h264" | "hevc"), "codec: h264 or hevc");
    let path = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir()?.join(path) };
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).with_context(|| format!("{}", d.display()))?;
    }
    let max_secs = if max_secs.is_finite() { max_secs } else { 300.0 }.clamp(1.0, 3600.0);
    let log = scratch().join(format!("record-{}.log", inst.id));
    let out = std::fs::File::create(&log)?;
    let mut cmd = crate::aot::tool("ctl");
    cmd.args(["simctl", "io", "recordVideo", "--codec", codec, "--secs", &max_secs.to_string()]).arg(&path);
    // this device, and its frame ring whatever the caller's environment says: an MCP server started from a shell that
    // sourced cli/lib/config.sh inherits the configured device's SIMFB_RING_LINUX
    cmd.env("X86SIM_DEVICE", &inst.dir).env("SIMFB_RING_LINUX", crate::ax::screen_ring(inst));
    cmd.current_dir(repo_root()).stdin(Stdio::null()).stdout(out.try_clone()?).stderr(out);
    // its own session: an MCP server that exits does not take it along (it ends at max_secs, or at stop)
    use std::os::unix::process::CommandExt;
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn().context("starting the recorder")?;
    let r = Rec { pid: child.id(), path: path.clone(), started: now(), max_secs, log: log.clone() };
    // it says "recording" once ffmpeg is fed; a phone without frames fails at once
    let t0 = Instant::now();
    loop {
        if let Ok(Some(st)) = child.try_wait() {
            bail!("the recorder stopped ({st}): {}", std::fs::read_to_string(&log).unwrap_or_default().trim());
        }
        if std::fs::read_to_string(&log).unwrap_or_default().contains("recording") || t0.elapsed() > Duration::from_secs(5) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    std::fs::write(state_file(inst), serde_json::to_vec(&r)?)?;
    // reap it in the background when it ends by itself (max_secs), so no zombie lingers in a long-lived server
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(Recording { phone: inst.name.clone(), recording: true, pid: Some(r.pid), path: Some(path), max_ms: ms(max_secs), ..Default::default() })
}

/// Where the recording is: running or not, how long so far, the file
pub fn status(inst: &Instance) -> Result<Recording> {
    Ok(match load(inst) {
        Some(r) => {
            let recording = ours(&r);
            let note = if recording { "" } else { "ended (max_secs reached, or stopped): stop answers the file" };
            Recording { recording, duration_ms: ms((now() - r.started).min(r.max_secs)), max_ms: ms(r.max_secs), note: note.into(), ..file_info(inst, &r.path) }
        }
        None => Recording { phone: inst.name.clone(), ..Default::default() },
    })
}

/// Stops the recording (SIGTERM to the recorder it started: ffmpeg finishes the file) and answers the file: path,
/// length, size
pub fn stop(inst: &Instance) -> Result<Recording> {
    let Some(r) = load(inst) else { bail!("{} is not being recorded (sim_record_video action=start)", inst.name) };
    if ours(&r) {
        unsafe {
            libc::kill(r.pid as i32, libc::SIGTERM);
        }
        let t0 = Instant::now();
        while ours(&r) && t0.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(100));
        }
        anyhow::ensure!(!ours(&r), "the recorder (pid {}) did not finish within 60 s", r.pid);
    }
    let _ = std::fs::remove_file(state_file(inst));
    let log = std::fs::read_to_string(&r.log).unwrap_or_default();
    // "x86sim: wrote <path> (<n> frames, <s> s)"
    let secs = log
        .lines()
        .filter_map(|l| l.strip_prefix("x86sim: wrote "))
        .filter_map(|l| l.rsplit_once(", "))
        .filter_map(|(_, t)| t.trim_end_matches(')').trim_end_matches(" s").parse::<f64>().ok())
        .next_back();
    let v = file_info(inst, &r.path);
    anyhow::ensure!(v.bytes.unwrap_or(0) > 0, "no video written: {}", log.trim());
    Ok(Recording { stopped: true, duration_ms: ms(secs.unwrap_or((now() - r.started).min(r.max_secs))), ..v })
}
