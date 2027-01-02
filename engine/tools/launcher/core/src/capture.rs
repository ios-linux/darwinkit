//! Captures: what a device showed and did when something went wrong, in one folder a person or an agent opens later.
//!
//! The frame keeper (`x86sim capture ring start`) keeps a device's last few seconds of screen in memory: a background
//! process that reads simfb's frame ring as it changes (at most `fps` frames a second), keeps each frame scaled down and
//! JPEG-compressed, and drops what is older than `secs`. It answers one JSON line per connection on a Unix socket in
//! the run dir: status, stop, or dump (the kept frames as an MP4, ffmpeg; without ffmpeg, the JPEGs in a folder). It
//! ends by itself when its owner process exits (`owner`, e.g. the `x86sim test` that started it) or after `max_life`.
//!
//! A capture bundle (`x86sim capture`, MCP `sim_capture`, `x86sim test --capture-on-failure`): screen.png (the newest
//! frame, upright), video.mp4 (the keeper's last seconds, when one runs), ax.txt / ax.json (the accessibility
//! snapshot), app.log (the app's crash report and os_log, as app_logs), state.json (device and app state), files the
//! caller attaches, capture.json (what is there, what failed and why), summary.md and index.html. Every part has its
//! own time limit; one that fails is named in capture.json, never the bundle's end.
use crate::aot::{repo_root, scratch};
use crate::appstate;
use crate::ax::{self, SnapOpts};
use crate::instance::{self, Instance};
use crate::json::Schema;
use crate::ring::Ring;
use anyhow::{anyhow, bail, Context, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// A frame keeper's state, as it answers it
#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
pub struct Keeper {
    pub pid: u32,
    /// how much screen it keeps
    pub window_ms: u64,
    /// frames a second it keeps
    pub fps: f64,
    /// frames kept now
    pub frames: usize,
    /// the time from the oldest kept frame to the newest
    pub span_ms: u64,
    pub kept_kb: usize,
    /// when it started (unix seconds)
    pub since: f64,
    /// the processes it runs for: it ends when they all have (none: until stopped)
    pub owners: Vec<u32>,
}

/// `x86sim capture ring start|stop|status --json`, MCP sim_capture ring_*: a device's frame keeper
#[derive(Debug, Clone, Serialize, Default, JsonSchema)]
pub struct RingState {
    pub schema: Schema<1>,
    pub phone: String,
    pub running: bool,
    /// start: this call started it (false: one ran already)
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub started: bool,
    /// stop: this call stopped one
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stopped: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keeper: Option<Keeper>,
}

/// `x86sim capture ring dump --json`: the kept frames as a video, or (no ffmpeg) as JPEGs
#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
pub struct Dump {
    #[serde(default)]
    pub schema: Schema<1>,
    /// the .mp4
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub path: Option<PathBuf>,
    /// the frames as JPEGs, named by their time, when no video could be made
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub frames_dir: Option<PathBuf>,
    /// frames written
    pub frames: usize,
    /// different frames among them (the video)
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub distinct: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub bytes: Option<u64>,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub note: String,
}

/// A capture bundle's capture.json
#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
pub struct Manifest {
    #[serde(default)]
    pub schema: Schema<1>,
    pub phone: String,
    pub model: String,
    pub os: String,
    pub label: Option<String>,
    pub note: Option<String>,
    /// the app captured (bundle id)
    pub app: Option<String>,
    /// when (unix seconds)
    pub time: f64,
    pub took_ms: u64,
    /// what each part wrote (screenshot, accessibility, video, state, app_log, attached:NAME): its file and details
    pub files: std::collections::BTreeMap<String, Value>,
    /// the parts that failed, and why
    pub errors: std::collections::BTreeMap<String, String>,
}

/// `x86sim capture --json`, MCP sim_capture: one bundle
#[derive(Debug, Clone, Serialize, Default, JsonSchema)]
pub struct Capture {
    pub schema: Schema<1>,
    pub dir: PathBuf,
    /// its capture.json
    pub capture: Manifest,
}

/// `x86sim capture index DIR --json`
#[derive(Debug, Clone, Serialize, Default, JsonSchema)]
pub struct CaptureIndex {
    pub schema: Schema<1>,
    pub dir: PathBuf,
    /// bundles in it
    pub captures: usize,
}

pub const DEFAULT_SECS: f64 = 12.0;
pub const DEFAULT_FPS: f64 = 8.0;
/// a keeper nobody stops ends after this (seconds)
pub const DEFAULT_LIFE: f64 = 3600.0;

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// The keeper's socket: in the run dir (short: a socket path is at most 107 bytes)
pub fn sock_path(inst: &Instance) -> PathBuf {
    crate::rundir::run_dir().join(format!("x86sim-capture-{}.sock", inst.id.strip_prefix("device-").unwrap_or(&inst.id)))
}

fn log_path(inst: &Instance) -> PathBuf {
    scratch().join(format!("capture-ring-{}.log", inst.id))
}

/// One request to the device's keeper: its JSON answer, or an error when none runs
pub fn ask(inst: &Instance, req: &Value, timeout: Duration) -> Result<Value> {
    let p = sock_path(inst);
    let mut s = UnixStream::connect(&p).map_err(|e| anyhow!("{}: no frame keeper running ({e}; x86sim capture ring start)", inst.name))?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
    writeln!(s, "{req}")?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).with_context(|| format!("{}: the frame keeper did not answer", inst.name))?;
    let v: Value = serde_json::from_str(line.trim()).with_context(|| format!("frame keeper answered {line:?}"))?;
    if let Some(e) = v["error"].as_str() {
        bail!("{}: {e}", inst.name);
    }
    Ok(v)
}

fn keeper(inst: &Instance, req: &Value) -> Option<Keeper> {
    ask(inst, req, Duration::from_secs(3)).ok().and_then(|v| serde_json::from_value(v).ok())
}

/// The keeper's state (`running` false: none runs)
pub fn ring_status(inst: &Instance) -> RingState {
    let keeper = keeper(inst, &json!({"op": "status"}));
    RingState { phone: inst.name.clone(), running: keeper.is_some(), keeper, ..Default::default() }
}

/// Starts the device's frame keeper (or answers the one that runs). owner: it ends when that process does.
pub fn ring_start(inst: &Instance, secs: f64, fps: f64, owner: Option<u32>, max_life: f64) -> Result<RingState> {
    let st = ring_status(inst);
    if st.running {
        // one more owner: the keeper runs until every owner it has is gone (a share's run ending while the next
        // one starts does not end it under the new one)
        return Ok(match owner.and_then(|o| keeper(inst, &json!({"op": "adopt", "pid": o}))) {
            Some(k) => RingState { keeper: Some(k), ..st },
            None => st,
        });
    }
    let _ = std::fs::remove_file(sock_path(inst)); // a dead keeper's socket: nobody answers it
                                                   // x86sim mcp / x86sim serve start it too: the keeper is x86sim's, beside them
    let ax_bin = crate::aot::bin();
    let log = std::fs::File::create(log_path(inst))?;
    let mut cmd = Command::new(&ax_bin);
    cmd.arg("--phone").arg(&inst.dir).args(["capture", "ring", "serve", "--secs", &secs.to_string(), "--fps", &fps.to_string(), "--max-life", &max_life.to_string()]);
    if let Some(o) = owner {
        cmd.args(["--owner", &o.to_string()]);
    }
    use std::os::unix::process::CommandExt;
    // its own session: a Ctrl-C of the shell that started it does not end it before its owner does
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(log).spawn().with_context(|| format!("starting {}", ax_bin.display()))?;
    let pid = child.id();
    std::mem::forget(child); // (it outlives this process; init reaps it)
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(50));
        let st = ring_status(inst);
        if st.running {
            return Ok(RingState { started: true, ..st });
        }
        if std::fs::read_to_string(format!("/proc/{pid}/stat")).map(|s| s.rsplit(')').next().is_some_and(|x| x.trim_start().starts_with('Z'))).unwrap_or(true) {
            break;
        }
    }
    let tail = std::fs::read_to_string(log_path(inst)).unwrap_or_default();
    bail!("{}: the frame keeper did not start: {}", inst.name, tail.lines().last().unwrap_or("no message"))
}

pub fn ring_stop(inst: &Instance) -> RingState {
    let stopped = ask(inst, &json!({"op": "stop"}), Duration::from_secs(5)).is_ok();
    RingState { phone: inst.name.clone(), stopped, ..Default::default() }
}

/// The keeper's frames as an MP4 at `path` (its last `secs`, default all it keeps)
pub fn ring_dump(inst: &Instance, path: &Path, secs: Option<f64>) -> Result<Dump> {
    ring_dump_until(inst, path, secs, None)
}

/// ring_dump, the video ending at `until` (unix seconds; default now)
pub fn ring_dump_until(inst: &Instance, path: &Path, secs: Option<f64>, until: Option<f64>) -> Result<Dump> {
    let path = std::path::absolute(path)?;
    Ok(serde_json::from_value(ask(inst, &json!({"op": "dump", "path": path, "secs": secs, "until": until}), Duration::from_secs(60))?)?)
}

#[derive(Clone)]
struct Kept {
    t: f64,
    w: u32,
    h: u32,
    jpeg: Arc<Vec<u8>>,
}

/// What the keeper's loop and its connections share
struct Keep {
    frames: Mutex<VecDeque<Kept>>,
    /// the processes it runs for (none: until stopped or max_life); it ends when every one of them has exited
    owners: Mutex<Vec<u32>>,
    stop: AtomicBool,
    inst: Instance,
    secs: f64,
    fps: f64,
    started: f64,
}

/// The keeper (x86sim capture ring serve): runs until stopped, its owner exits or max_life passes
pub fn serve(inst: &Instance, secs: f64, fps: f64, owner: Option<u32>, max_life: f64) -> Result<()> {
    let secs = secs.clamp(1.0, 120.0);
    let fps = fps.clamp(1.0, 30.0);
    let sock = sock_path(inst);
    if UnixStream::connect(&sock).is_ok() {
        bail!("a frame keeper already runs for {}", inst.name);
    }
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).with_context(|| format!("binding {}", sock.display()))?;
    let k = Arc::new(Keep { frames: Mutex::new(VecDeque::new()), owners: Mutex::new(owner.into_iter().collect()), stop: AtomicBool::new(false), inst: inst.clone(), secs, fps, started: now() });
    // scaled to about points (a 3x phone's frame at a third of its pixels is 30 MB a minute in JPEG; half is readable)
    let div = if inst.scale >= 2.0 { 2 } else { 1 };
    {
        let (k, sock) = (k.clone(), sock.clone());
        std::thread::spawn(move || {
            for c in listener.incoming() {
                let Ok(c) = c else { continue };
                let k2 = k.clone();
                std::thread::spawn(move || {
                    let _ = answer(c, &k2);
                });
                if k.stop.load(Ordering::Relaxed) {
                    break;
                }
            }
            let _ = std::fs::remove_file(sock);
        });
    }
    let mut ring = Ring::new(&ax::screen_ring(inst));
    let mut seq = 0u64;
    let mut last_kept = 0.0f64;
    let gap = 1.0 / if fps.is_finite() && fps > 0.0 { fps } else { 1.0 };
    let t_end = Instant::now() + crate::safe_duration_secs(max_life.max(10.0), 3600.0, 86_400.0);
    while !k.stop.load(Ordering::Relaxed) {
        if Instant::now() > t_end {
            eprintln!("frame keeper: max life reached");
            break;
        }
        {
            let mut ow = k.owners.lock().unwrap();
            let had = !ow.is_empty();
            ow.retain(|&o| !(unsafe { libc::kill(o as i32, 0) } != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)));
            if had && ow.is_empty() {
                eprintln!("frame keeper: its owners exited");
                break;
            }
        }
        let s = ring.wait(seq, Duration::from_millis(500));
        if s == seq || s == 0 {
            if s == 0 {
                std::thread::sleep(Duration::from_millis(250)); // no ring (the device is off or booting)
            }
            continue;
        }
        let t = now();
        if t - last_kept < gap {
            // too soon: sleep the rest of the gap, then keep the newest frame (no seq update: the next wait returns)
            std::thread::sleep(crate::safe_duration_secs(gap - (t - last_kept), 0.0, gap));
        }
        let Ok((rgb, w, h, fseq)) = ax::upright_frame(inst, 0, div) else { continue };
        seq = fseq.max(s);
        last_kept = now();
        let mut jpeg = Vec::with_capacity(rgb.len() / 12);
        let e = jpeg_encoder::Encoder::new(&mut jpeg, 72);
        if e.encode(&rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb).is_err() {
            continue;
        }
        let mut q = k.frames.lock().unwrap();
        q.push_back(Kept { t: last_kept, w: w as u32, h: h as u32, jpeg: Arc::new(jpeg) });
        // older than secs: dropped, but the newest frame from before the window stays (it is the screen at its start)
        while q.len() > 1 && q[1].t < last_kept - secs {
            q.pop_front();
        }
    }
    k.stop.store(true, Ordering::Relaxed);
    let _ = std::fs::remove_file(&sock);
    Ok(())
}

fn answer(mut c: UnixStream, k: &Keep) -> Result<()> {
    let (secs, fps) = (k.secs, k.fps);
    c.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut line = String::new();
    BufReader::new(c.try_clone()?).read_line(&mut line)?;
    let req: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
    let snap: Vec<Kept> = k.frames.lock().unwrap().iter().cloned().collect();
    let span = match (snap.first(), snap.last()) {
        (Some(a), Some(b)) => b.t - a.t,
        _ => 0.0,
    };
    let bytes: usize = snap.iter().map(|k| k.jpeg.len()).sum();
    let base = serde_json::to_value(Keeper {
        pid: std::process::id(),
        window_ms: (secs * 1000.0) as u64,
        fps,
        frames: snap.len(),
        span_ms: (span * 1000.0) as u64,
        kept_kb: bytes / 1024,
        since: k.started,
        owners: k.owners.lock().unwrap().clone(),
    })?;
    let ans = match req["op"].as_str() {
        Some("status") => base,
        Some("adopt") => {
            if let Some(p) = req["pid"].as_u64() {
                let mut ow = k.owners.lock().unwrap();
                if !ow.is_empty() && !ow.contains(&(p as u32)) {
                    ow.push(p as u32); // (a keeper with no owner runs until stopped: it stays so)
                }
            }
            base
        }
        Some("stop") => {
            k.stop.store(true, Ordering::Relaxed);
            // (the accept loop ends at its next connection: this one)
            let _ = UnixStream::connect(sock_path(&k.inst));
            json!({"stopping": true})
        }
        Some("dump") => {
            let path = PathBuf::from(req["path"].as_str().unwrap_or(""));
            match dump(&snap, &path, req["secs"].as_f64().unwrap_or(secs), fps, req["until"].as_f64()) {
                Ok(v) => serde_json::to_value(v)?,
                Err(e) => json!({"error": format!("{e:#}")}),
            }
        }
        _ => json!({"error": format!("unknown request {line:?}")}),
    };
    writeln!(c, "{ans}")?;
    Ok(())
}

/// The kept frames of the last `secs` as a constant-rate MP4 (each tick shows the newest frame at that time)
fn dump(snap: &[Kept], path: &Path, secs: f64, fps: f64, until: Option<f64>) -> Result<Dump> {
    if !path.is_absolute() || path.as_os_str().is_empty() {
        bail!("dump: an absolute path, not {path:?}");
    }
    // frames up to `until` (the newest before it shows the screen then)
    let snap: Vec<Kept> = match until {
        Some(u) if snap.first().is_some_and(|f| f.t <= u) => snap.iter().filter(|k| k.t <= u).cloned().collect(),
        _ => snap.to_vec(),
    };
    let Some(last) = snap.last() else { bail!("no frames kept yet (the screen has not been read)") };
    // one size: the newest frame's (a turn of the screen changes it; ffmpeg's stream has one)
    let snap: Vec<&Kept> = snap.iter().filter(|k| k.w == last.w && k.h == last.h).collect();
    let t1 = until.unwrap_or_else(now).max(last.t);
    let t0 = (t1 - secs).max(snap[0].t);
    let n = (((t1 - t0) * fps).ceil() as usize).max(1);
    let mut ticks: Vec<&Kept> = Vec::with_capacity(n);
    let mut i = 0;
    for k in 0..n {
        let t = t0 + k as f64 / fps;
        while i + 1 < snap.len() && snap[i + 1].t <= t {
            i += 1;
        }
        ticks.push(snap[i]);
    }
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut ff = Command::new("ffmpeg");
    ff.args(["-nostdin", "-loglevel", "error", "-y", "-f", "image2pipe", "-c:v", "mjpeg", "-framerate"])
        .arg(fps.to_string())
        .args(["-i", "-", "-vf", "scale=trunc(iw/2)*2:trunc(ih/2)*2", "-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p", "-movflags", "+faststart"])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let encoded = ff.spawn().ok().and_then(|mut c| {
        let mut sin = c.stdin.take()?;
        let fed = ticks.iter().all(|k| sin.write_all(&k.jpeg).is_ok());
        drop(sin);
        let o = wait_bounded(c, Duration::from_secs(45))?;
        (fed && o.status.success()).then_some(())
    });
    if encoded.is_some() {
        return Ok(Dump {
            path: Some(path.to_path_buf()),
            frames: ticks.len(),
            distinct: Some(snap.len()),
            duration_ms: Some((n as f64 / fps * 1000.0) as u64),
            bytes: Some(std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)),
            ..Default::default()
        });
    }
    // no ffmpeg (or it failed): the frames themselves, one JPEG each, named by their time
    let _ = std::fs::remove_file(path);
    let dir = path.with_extension("frames");
    std::fs::create_dir_all(&dir)?;
    for k in &snap {
        std::fs::write(dir.join(format!("{:.3}.jpg", k.t)), &*k.jpeg)?;
    }
    Ok(Dump { frames_dir: Some(dir), frames: snap.len(), note: "ffmpeg not available or failed: frames as JPEGs".into(), ..Default::default() })
}

/// Waits for a child at most `d`, then kills it (by its pid), draining stdout and stderr concurrently
/// on separate threads so >64 KiB pipe output cannot deadlock the child before exit.
fn wait_bounded(mut c: std::process::Child, d: Duration) -> Option<std::process::Output> {
    let out_t = crate::cancel::drain(c.stdout.take());
    let err_t = crate::cancel::drain(c.stderr.take());
    let t0 = Instant::now();
    loop {
        match c.try_wait() {
            Ok(Some(status)) => {
                return Some(std::process::Output {
                    status,
                    stdout: out_t.join().unwrap_or_default(),
                    stderr: err_t.join().unwrap_or_default(),
                });
            }
            Ok(None) if t0.elapsed() < d => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = c.kill();
                let _ = c.wait();
                return None;
            }
        }
    }
}

#[derive(Default, Clone)]
pub struct BundleOpts {
    /// the app the bundle is about (its logs and state); default: the app in front
    pub app: Option<String>,
    /// what this is: a test's name ("-[LoginTests testBadPassword]")
    pub label: Option<String>,
    /// why: a failure message
    pub note: Option<String>,
    /// files to copy in (a test's log)
    pub attach: Vec<PathBuf>,
    /// seconds of video from the keeper (default: all it keeps)
    pub secs: Option<f64>,
    /// app log lines (default 300)
    pub log_lines: Option<usize>,
}

/// A capture bundle of the device into `dir` (made; files in it are replaced): see the module's doc
pub fn bundle(inst: &Instance, dir: &Path, o: &BundleOpts) -> Result<Capture> {
    let dir = std::path::absolute(dir)?;
    std::fs::create_dir_all(&dir).with_context(|| format!("making {}", dir.display()))?;
    let t_start = now();
    let mut files = std::collections::BTreeMap::new();
    let mut errors = std::collections::BTreeMap::new();
    let mut put = |key: &str, r: Result<Value>| match r {
        Ok(v) => {
            files.insert(key.into(), v);
        }
        Err(e) => {
            errors.insert(key.into(), format!("{e:#}"));
        }
    };
    // the screen first: the moment of the failure, before the test (or anything) moves it on
    put(
        "screenshot",
        (|| {
            let (png, w, h) = ax::screenshot(inst, 1)?;
            std::fs::write(dir.join("screen.png"), png)?;
            Ok(json!({"file": "screen.png", "width": w, "height": h}))
        })(),
    );
    let snap = ax::snapshot(inst, SnapOpts { timeout_ms: 3000, ..Default::default() });
    let front = snap.as_ref().ok().and_then(|s| s.front.first().cloned()).filter(|b| b != "com.apple.springboard" && !b.is_empty());
    put(
        "accessibility",
        snap.as_ref().map_err(|e| anyhow!("{e:#}")).and_then(|s| {
            std::fs::write(dir.join("ax.txt"), s.text())?;
            std::fs::write(dir.join("ax.json"), serde_json::to_vec_pretty(s)?)?;
            Ok(json!({"file": "ax.txt", "json": "ax.json", "elements": s.elements.len(), "front": s.front}))
        }),
    );
    put(
        "video",
        (|| {
            if !ring_status(inst).running {
                bail!("no frame keeper ran on this device (x86sim capture ring start, or x86sim test --capture-on-failure)");
            }
            // (the seconds up to the bundle's start: the moment it is about, not the snapshot's time after it)
            let v = ring_dump_until(inst, &dir.join("video.mp4"), o.secs, Some(t_start))?;
            Ok(if v.path.is_some() { json!({"file": "video.mp4", "duration_ms": v.duration_ms, "frames": v.distinct}) } else { json!({"dir": "video.frames", "frames": v.frames, "note": v.note}) })
        })(),
    );
    let app = o.app.clone().filter(|a| !a.is_empty()).or(front);
    put(
        "state",
        (|| {
            let sum = instance::summaries_unprobed(0).into_iter().find(|s| s.id == inst.id);
            let apps = appstate::app_state(inst, app.as_deref()).unwrap_or_default();
            let v = json!({"device": {"name": inst.name, "model": inst.model, "os": inst.ios, "build": inst.build, "udid": inst.udid,
                                   "state": sum.as_ref().map(|s| s.state.clone()), "memory_mb": sum.as_ref().map(|s| s.memory_mb)},
                       "app": app, "apps": apps});
            std::fs::write(dir.join("state.json"), serde_json::to_vec_pretty(&v)?)?;
            Ok(json!({"file": "state.json"}))
        })(),
    );
    if let Some(bid) = &app {
        put(
            "app_log",
            (|| {
                let mut cmd = Command::new(crate::aot::x86sim_cli());
                cmd.arg("logs")
                    .arg(&inst.dir)
                    .args(["--app", bid, "--lines", &o.log_lines.unwrap_or(300).to_string()])
                    .current_dir(repo_root())
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                let c = crate::proc_guard::spawn_guarded(&mut cmd)?;
                let out = wait_bounded(c, Duration::from_secs(30)).ok_or_else(|| anyhow!("x86sim logs took over 30 s"))?;
                let mut t = String::from_utf8_lossy(&out.stdout).into_owned();
                t += &String::from_utf8_lossy(&out.stderr);
                std::fs::write(dir.join("app.log"), &t)?;
                Ok(json!({"file": "app.log", "crash": t.contains("== crash")}))
            })(),
        );
    }
    for f in &o.attach {
        let name = f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "attached".into());
        put(&format!("attached:{name}"), std::fs::copy(f, dir.join(&name)).map(|_| json!({"file": name})).with_context(|| format!("copying {}", f.display())));
    }
    let m = Manifest {
        phone: inst.name.clone(),
        model: inst.model.clone(),
        os: inst.ios.clone(),
        label: o.label.clone(),
        note: o.note.clone(),
        app,
        time: t_start,
        took_ms: ((now() - t_start) * 1000.0) as u64,
        files,
        errors,
        ..Default::default()
    };
    let v = serde_json::to_value(&m)?;
    std::fs::write(dir.join("capture.json"), serde_json::to_vec_pretty(&m)?)?;
    std::fs::write(dir.join("summary.md"), summary_md(&v))?;
    std::fs::write(dir.join("index.html"), index_html(&v))?;
    Ok(Capture { dir, capture: m, ..Default::default() })
}

/// "%Y-%m-%d %H:%M:%S" in local time
pub fn local_time(t: f64) -> String {
    let secs = t as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&secs, &mut tm) };
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
}

fn summary_md(m: &Value) -> String {
    let mut s = format!("# {}\n\n", m["label"].as_str().unwrap_or("Capture"));
    s += &format!(
        "- Device: {} ({}, {})\n- Time: {}\n",
        m["phone"].as_str().unwrap_or(""),
        m["model"].as_str().unwrap_or(""),
        m["os"].as_str().unwrap_or(""),
        local_time(m["time"].as_f64().unwrap_or(0.0))
    );
    if let Some(a) = m["app"].as_str() {
        s += &format!("- App: {a}\n");
    }
    if let Some(n) = m["note"].as_str() {
        s += &format!("\n## Failure\n\n```\n{n}\n```\n");
    }
    s += "\n## Files\n\n";
    for (k, v) in m["files"].as_object().into_iter().flatten() {
        let f = v["file"].as_str().or(v["dir"].as_str()).unwrap_or("");
        s += &format!("- {k}: [{f}]({f})\n");
    }
    if let Some(e) = m["errors"].as_object().filter(|e| !e.is_empty()) {
        s += "\n## Not captured\n\n";
        for (k, v) in e {
            s += &format!("- {k}: {}\n", v.as_str().unwrap_or(""));
        }
    }
    s
}

pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

const STYLE: &str = "body{font:15px/1.5 system-ui,sans-serif;margin:16px;color:#111;background:#fff}h1{font-size:20px}\
img,video{max-height:80vh;max-width:100%;border:1px solid #ccc;border-radius:8px}.row{display:flex;gap:16px;flex-wrap:wrap}\
pre{background:#f4f4f5;padding:8px;overflow:auto;max-height:60vh;white-space:pre-wrap}a{color:#1d4ed8}\
@media (prefers-color-scheme:dark){body{color:#eee;background:#111}pre{background:#222}a{color:#93c5fd}}";

fn index_html(m: &Value) -> String {
    let title = html_escape(m["label"].as_str().unwrap_or("Capture"));
    let mut b =
        format!("<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>{title}</title><style>{STYLE}</style><body><h1>{title}</h1>");
    b += &format!(
        "<p>{} · {} · {} · {}</p>",
        html_escape(m["phone"].as_str().unwrap_or("")),
        html_escape(m["model"].as_str().unwrap_or("")),
        html_escape(m["os"].as_str().unwrap_or("")),
        local_time(m["time"].as_f64().unwrap_or(0.0))
    );
    if let Some(n) = m["note"].as_str() {
        b += &format!("<h2>Failure</h2><pre>{}</pre>", html_escape(n));
    }
    let f = &m["files"];
    b += "<div class=\"row\">";
    if f["screenshot"].is_object() {
        b += "<figure><img src=\"screen.png\" alt=\"The screen when it was captured\"><figcaption>Screen</figcaption></figure>";
    }
    if f["video"]["file"].is_string() {
        b += "<figure><video src=\"video.mp4\" controls muted playsinline aria-label=\"The last seconds of the screen\"></video><figcaption>Last seconds</figcaption></figure>";
    }
    b += "</div><h2>Files</h2><ul>";
    for (k, v) in f.as_object().into_iter().flatten() {
        let n = html_escape(v["file"].as_str().or(v["dir"].as_str()).unwrap_or(""));
        b += &format!("<li>{}: <a href=\"{n}\">{n}</a></li>", html_escape(k));
    }
    b += "</ul>";
    if let Some(e) = m["errors"].as_object().filter(|e| !e.is_empty()) {
        b += "<h2>Not captured</h2><ul>";
        for (k, v) in e {
            b += &format!("<li>{}: {}</li>", html_escape(k), html_escape(v.as_str().unwrap_or("")));
        }
        b += "</ul>";
    }
    b + "</body></html>\n"
}

/// index.html and summary.md of a folder of bundles (each subfolder with a capture.json), newest last
pub fn index(dir: &Path) -> Result<CaptureIndex> {
    let mut caps: Vec<(String, Value)> = vec![];
    for e in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))?.flatten() {
        let p = e.path().join("capture.json");
        if let Ok(t) = std::fs::read(&p) {
            if let Ok(v) = serde_json::from_slice::<Value>(&t) {
                caps.push((e.file_name().to_string_lossy().into_owned(), v));
            }
        }
    }
    caps.sort_by(|a, b| a.1["time"].as_f64().unwrap_or(0.0).total_cmp(&b.1["time"].as_f64().unwrap_or(0.0)));
    let mut md = format!("# Captures ({})\n\n", caps.len());
    let mut html = format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>Captures</title><style>{STYLE}</style><body><h1>Captures ({})</h1><ul>",
        caps.len()
    );
    for (d, v) in &caps {
        let label = v["label"].as_str().unwrap_or(d);
        let note = v["note"].as_str().and_then(|n| n.lines().next()).unwrap_or("");
        md += &format!("- [{label}]({d}/summary.md) on {}: {note}\n", v["phone"].as_str().unwrap_or(""));
        html += &format!("<li><a href=\"{}/index.html\">{}</a> on {}<br>{}</li>", html_escape(d), html_escape(label), html_escape(v["phone"].as_str().unwrap_or("")), html_escape(note));
    }
    html += "</ul></body></html>\n";
    std::fs::write(dir.join("summary.md"), md)?;
    std::fs::write(dir.join("index.html"), html)?;
    Ok(CaptureIndex { dir: dir.to_path_buf(), captures: caps.len(), ..Default::default() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept(t: f64, tag: u8) -> Kept {
        Kept { t, w: 2, h: 2, jpeg: Arc::new(vec![tag]) }
    }

    #[test]
    fn index_and_pages_escape_and_list() {
        let d = std::env::temp_dir().join(format!("x86sim-capture-test-{}", std::process::id()));
        let one = d.join("A.testB");
        std::fs::create_dir_all(&one).unwrap();
        let m = json!({"phone": "p<1>", "model": "iPhone", "os": "iOS 27.2", "label": "-[A testB]", "note": "XCTAssertEqual failed: (\"1\") is not equal to (\"2\")",
                       "time": 1.0, "files": {"screenshot": {"file": "screen.png"}}, "errors": {"video": "no frame keeper"}});
        std::fs::write(one.join("capture.json"), m.to_string()).unwrap();
        let h = index_html(&m);
        assert!(h.contains("p&lt;1&gt;") && h.contains("screen.png") && !h.contains("video.mp4") && h.contains("no frame keeper"));
        assert!(summary_md(&m).contains("## Not captured"));
        let v = index(&d).unwrap();
        assert_eq!(v.captures, 1);
        assert!(std::fs::read_to_string(d.join("summary.md")).unwrap().contains("[-[A testB]](A.testB/summary.md)"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn dump_needs_frames_and_an_absolute_path() {
        assert!(dump(&[], Path::new("/x/v.mp4"), 12.0, 8.0, None).is_err());
        assert!(dump(&[kept(1.0, 1)], Path::new("v.mp4"), 12.0, 8.0, None).is_err());
    }

    #[test]
    fn wait_bounded_drains_large_stdout_and_stderr_without_deadlock() {
        // Write 160 KiB concurrently to both stdout and stderr (> 64 KiB Linux pipe capacity).
        let c = Command::new("sh")
            .args([
                "-c",
                "dd if=/dev/zero bs=4096 count=40 2>/dev/null | tr '\\000' 'O' & \
                 dd if=/dev/zero bs=4096 count=40 2>/dev/null | tr '\\000' 'E' >&2 & \
                 wait",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let t0 = Instant::now();
        let out = wait_bounded(c, Duration::from_secs(5)).expect("wait_bounded must drain >128 KiB stdout+stderr without deadlock");
        assert!(t0.elapsed() < Duration::from_secs(4));
        assert!(out.status.success());
        assert_eq!(out.stdout.len(), 40 * 4096);
        assert_eq!(out.stderr.len(), 40 * 4096);
        assert!(out.stdout.iter().all(|&b| b == b'O'));
        assert!(out.stderr.iter().all(|&b| b == b'E'));

        // Timeout kills a slow child promptly and returns None.
        let slow = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let t1 = Instant::now();
        assert!(wait_bounded(slow, Duration::from_millis(150)).is_none());
        assert!(t1.elapsed() < Duration::from_secs(2));
    }
}
