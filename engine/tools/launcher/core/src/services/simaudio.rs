//! The phone's audio devices on Linux (the Mac's coreaudiod): `x86sim ctl simaudio SOCKET`, started on every boot.
//! libsimaudio (host/simaudio, in every simulator process) connects once a stream: a 16-byte header ("x86A", u32
//! direction 0 out / 1 in, u32 rate, u32 channels, little endian), then float32 interleaved PCM. With
//! X86SIM_AUDIO_PLAYBACK=1 each output stream plays through its own `pw-cat --playback` (or pacat on PipeWire < 1.4)
//! and input streams record the host's default source (X86SIM_AUDIO_MIC=0: silence); a player that fails leaves its
//! stream connected (output dropped, input silent) so the phone never reconnects in a loop.
//! The tap (SOCKET's folder/simaudio-tap.sock, x86sim serve's share/audio.rs): messages u8 op, u32 stream id, u32
//! length, payload. Out: 1 open (u32 rate, u32 channels), 2 data, 3 close; in: 4 microphone (f32 mono 48 kHz, replaces
//! the input streams' source while it arrives), 5 microphone off. A slow tap loses data, never slows a stream.
//! <state>/simaudio-out/<Linux pid> marks a process with an output stream open (jetsam keeps audio apps that play).
//! <state>/simaudio-streams.json maps active output stream IDs (matching simaudio-tap.sock) to their SO_PEERCRED
//! host_pid, rate, and channels without changing the 8-byte OPEN tap wire format.
//! env: X86SIM_AUDIO_VOLUME (0..1, 0.5), X86SIM_AUDIO_PLAYER (pw-cat | pacat)
use super::wait_timeout;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{info, warn};

pub const OPEN: u8 = 1;
pub const DATA: u8 = 2;
pub const CLOSE: u8 = 3;
pub const MIC_DATA: u8 = 4;
pub const MIC_OFF: u8 = 5;
const TAP_HDR: usize = 9;
const TAP_QUEUE: usize = 400;

/// A tap message: u8 op, u32 stream id, u32 length (little endian), payload
pub fn tap_msg(op: u8, sid: u32, payload: &[u8]) -> Vec<u8> {
    [&[op][..], &sid.to_le_bytes(), &(payload.len() as u32).to_le_bytes(), payload].concat()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Player {
    PwCat,
    Pacat,
}

/// pw-cat when it has raw mode (-a: PipeWire 1.4+), else pacat/parec (pipewire-pulse), else none
pub fn pick_player() -> Option<Player> {
    match std::env::var("X86SIM_AUDIO_PLAYER").as_deref() {
        Ok("pw-cat") => return Some(Player::PwCat),
        Ok("pacat") => return Some(Player::Pacat),
        _ => {}
    }
    let help = Command::new("pw-cat").arg("--help").stdin(Stdio::null()).output().map(|o| [o.stdout, o.stderr].concat()).unwrap_or_default();
    if String::from_utf8_lossy(&help).contains("--raw") {
        return Some(Player::PwCat);
    }
    let found = |t: &str| Command::new(t).arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok();
    if !(found("pacat") && found("parec")) {
        warn!("no audio player: pw-cat has no raw mode (PipeWire < 1.4) and pacat / parec are missing");
        return None;
    }
    Some(Player::Pacat)
}

/// The command that plays (output) or records float32 interleaved PCM on stdin/stdout
pub fn player_cmd(player: Player, output: bool, rate: u32, ch: u32, name: &str, volume: &str) -> Vec<String> {
    let mut cmd: Vec<String>;
    match player {
        Player::PwCat => {
            cmd = vec![
                "pw-cat".into(),
                if output { "--playback" } else { "--record" }.into(),
                "-a".into(),
                "--format".into(),
                "f32".into(),
                "--rate".into(),
                rate.to_string(),
                "--channels".into(),
                ch.to_string(),
                "--latency".into(),
                "40ms".into(),
                "-P".into(),
                format!("{{ node.name = \"{name}\" media.name = \"iOS Simulator\" application.name = \"x86sim\" }}"),
            ];
            if output {
                cmd.extend(["--volume".into(), volume.to_string()]);
            }
            cmd.push("-".into());
        }
        Player::Pacat => {
            cmd = vec![
                if output { "pacat" } else { "parec" }.into(),
                "--raw".into(),
                "--format=float32le".into(),
                format!("--rate={rate}"),
                format!("--channels={ch}"),
                "--latency-msec=40".into(),
                "--client-name=x86sim".into(),
                "--stream-name=iOS Simulator".into(),
                format!("--property=node.name={name}"),
                "--property=state.restore-props=false".into(),
            ];
            if output {
                // the volume goes into the samples (serve(), GAIN), the stream's own is 100% and opts out of
                // WirePlumber's stream restore: that keeps a stream volume per application.name (x86sim) and puts it on
                // later streams, so pw-cat's --volume would land on pacat's too (twice the attenuation) and a pacat
                // --volume on pw-cat's
                cmd.push("--volume=65536".into());
            }
        }
    }
    cmd
}

/// A browser's microphone: float32 mono 48 kHz, kept for half a second; each input stream reads at its own place
#[derive(Default)]
pub struct MicFeed {
    buf: Vec<f32>,
    /// samples ever written
    end: u64,
    /// when the last frames came
    last: Option<Instant>,
}

impl MicFeed {
    const KEEP: usize = 24000;

    pub fn write(&mut self, b: &[u8]) {
        self.buf.extend(b.as_chunks::<4>().0.iter().map(|c| f32::from_ne_bytes(*c)));
        self.end += (b.len() / 4) as u64;
        self.buf.drain(..self.buf.len().saturating_sub(Self::KEEP));
        self.last = Some(Instant::now());
    }

    pub fn off(&mut self) {
        self.last = None;
    }

    pub fn active(&self) -> bool {
        self.last.is_some_and(|t| t.elapsed() < Duration::from_millis(500))
    }

    /// n samples from `pos` (None: start near the newest); returns (samples, new pos). Latency stays bounded: a reader
    /// more than 60 ms behind skips ahead to 20 ms behind
    pub fn read(&self, pos: Option<u64>, n: usize) -> (Vec<f32>, u64) {
        let start = self.end - self.buf.len() as u64;
        let pos = match pos {
            Some(p) if p >= start && self.end - p <= 2880 => p,
            _ => start.max(self.end.saturating_sub(960)),
        };
        let i = (pos - start) as usize;
        let got = &self.buf[i.min(self.buf.len())..(i + n).min(self.buf.len())];
        let mut out = got.to_vec();
        out.resize(n, 0.0);
        (out, pos + got.len() as u64)
    }
}

/// nframes of the browser's microphone at the stream's rate and channels (float32 bytes) and the new read place
pub fn mic_frames(feed: &MicFeed, pos: Option<u64>, rate: u32, ch: u32, nframes: usize) -> (Vec<u8>, u64) {
    let need = if rate == 48000 { nframes } else { (nframes as f64 * 48000.0 / rate as f64 + 0.5) as usize };
    let (mut m, pos) = feed.read(pos, need);
    if rate != 48000 {
        m = (0..nframes).map(|i| m[(need as i64 - 1).min(((i * need) as f64 / nframes as f64) as i64).max(0) as usize]).collect();
    }
    if ch == 2 {
        m = m.iter().flat_map(|&x| [x, x]).collect();
    }
    (m.iter().flat_map(|x| x.to_ne_bytes()).collect(), pos)
}

#[derive(Default)]
struct TapState {
    taps: Vec<(u64, SyncSender<Vec<u8>>)>,
    /// output stream id -> its open payload (rate, ch): told to a tap that connects later
    streams: BTreeMap<u32, Vec<u8>>,
    next: u64,
}

/// The tap: output streams out, a browser's microphone in
#[derive(Default)]
pub struct Taps {
    st: Mutex<TapState>,
}

impl Taps {
    /// To every tap; a full queue drops the message
    pub fn send(&self, op: u8, sid: u32, payload: &[u8]) {
        let mut st = self.st.lock().unwrap();
        match op {
            OPEN => drop(st.streams.insert(sid, payload.to_vec())),
            CLOSE => drop(st.streams.remove(&sid)),
            _ => {}
        }
        let msg = tap_msg(op, sid, payload);
        st.taps.iter().for_each(|t| drop(t.1.try_send(msg.clone())));
    }

    fn add(&self, conn: UnixStream, mic: &Mutex<MicFeed>) {
        let (tx, rx) = sync_channel::<Vec<u8>>(TAP_QUEUE);
        let id = {
            let mut st = self.st.lock().unwrap();
            for (sid, p) in &st.streams {
                let _ = tx.try_send(tap_msg(OPEN, *sid, p));
            }
            st.next += 1;
            let id = st.next;
            st.taps.push((id, tx));
            id
        };
        info!("tap connected");
        if let Ok(mut w) = conn.try_clone() {
            std::thread::spawn(move || rx.iter().try_for_each(|m| w.write_all(&m)));
        }
        let mut r = &conn;
        let mut hdr: Vec<u8> = Vec::new();
        let mut b = vec![0u8; 65536];
        loop {
            let n = match r.read(&mut b) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            hdr.extend_from_slice(&b[..n]);
            let mut at = 0;
            while hdr.len() - at >= TAP_HDR {
                let (op, len) = (hdr[at], u32::from_le_bytes(hdr[at + 5..at + 9].try_into().unwrap()) as usize);
                if hdr.len() - at < TAP_HDR + len {
                    break;
                }
                let payload = &hdr[at + TAP_HDR..at + TAP_HDR + len];
                match op {
                    MIC_DATA => mic.lock().unwrap().write(payload),
                    MIC_OFF => mic.lock().unwrap().off(),
                    _ => {}
                }
                at += TAP_HDR + len;
            }
            hdr.drain(..at);
        }
        mic.lock().unwrap().off();
        // (its sender dropped: the writer ends)
        self.st.lock().unwrap().taps.retain(|t| t.0 != id);
        let _ = conn.shutdown(std::net::Shutdown::Both);
        info!("tap gone");
    }
}

/// Active output stream attribution for a tap stream id (from kernel SO_PEERCRED).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct OutputStreamInfo {
    pub host_pid: i32,
    pub rate: u32,
    pub channels: u32,
}

#[derive(Serialize)]
struct StreamsSnapshot<'a> {
    schema: u32,
    streams: &'a BTreeMap<String, OutputStreamInfo>,
}

struct StreamRegistry {
    path: Option<PathBuf>,
    streams: Mutex<BTreeMap<u32, OutputStreamInfo>>,
}

impl StreamRegistry {
    fn new(path: Option<PathBuf>) -> Self {
        let reg = Self { path, streams: Mutex::default() };
        let empty = BTreeMap::new();
        reg.flush_locked(&empty);
        reg
    }

    fn insert(&self, sid: u32, info: OutputStreamInfo) {
        let mut streams = self.streams.lock().unwrap();
        streams.insert(sid, info);
        self.flush_locked(&streams);
    }

    fn remove(&self, sid: u32) {
        let mut streams = self.streams.lock().unwrap();
        if streams.remove(&sid).is_some() {
            self.flush_locked(&streams);
        }
    }

    fn flush_locked(&self, streams: &BTreeMap<u32, OutputStreamInfo>) {
        let Some(path) = self.path.as_ref() else { return };
        let keyed: BTreeMap<String, OutputStreamInfo> = streams.iter().map(|(sid, info)| (sid.to_string(), *info)).collect();
        let Ok(bytes) = serde_json::to_vec(&StreamsSnapshot { schema: 1, streams: &keyed }) else { return };
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, &bytes).is_ok() {
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
            if std::fs::rename(&tmp, path).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }
}

struct Service {
    playback: bool,
    mic: bool,
    player: Option<Player>,
    volume: String,
    gain: f32,
    taps: Taps,
    micfeed: Mutex<MicFeed>,
    out_dir: Option<PathBuf>,
    out_n: Mutex<HashMap<i32, i64>>,
    streams: StreamRegistry,
}

/// a player that stopped while its stream still ran (once a connection): its exit status, if it ends within 1 s
fn ended(n: u64, p: &mut Child, what: &str) {
    let st = wait_timeout(p, Duration::from_secs(1));
    info!("conn {n}: {what} stopped ({}); the stream goes on without it", st.map_or("still running".into(), |s| s.to_string()));
}

/// SIGTERM, then reaped in the background (the player may take a moment)
fn terminate(mut p: Child) {
    // SAFETY: kill(2) on our own child's pid
    unsafe { libc::kill(p.id() as i32, libc::SIGTERM) };
    std::thread::spawn(move || {
        let _ = p.wait();
    });
}

fn peer_cred(c: &UnixStream) -> Option<libc::ucred> {
    let mut cred = libc::ucred { pid: 0, uid: u32::MAX, gid: u32::MAX };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: cred and len are valid out-parameters of the right size
    let r = unsafe { libc::getsockopt(c.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, &mut cred as *mut _ as *mut libc::c_void, &mut len) };
    (r == 0 && len as usize == std::mem::size_of::<libc::ucred>()).then_some(cred)
}

fn peer_pid(c: &UnixStream) -> i32 {
    peer_cred(c).map(|cred| cred.pid).unwrap_or(0)
}

fn peer_uid_ok(c: &UnixStream) -> bool {
    peer_cred(c).is_some_and(|cred| cred.uid == unsafe { libc::geteuid() })
}

impl Service {
    /// start the player for connection n, its stderr copied to this log; None when there is none or it can't start
    fn spawn(&self, n: u64, output: bool, rate: u32, ch: u32) -> Option<Child> {
        let player = self.player?;
        let name = format!("x86sim-{}-{n}", if output { "out" } else { "in" });
        let cmd = player_cmd(player, output, rate, ch, &name, &self.volume);
        let mut c = Command::new(&cmd[0]);
        c.args(&cmd[1..]).stderr(Stdio::piped());
        if output {
            c.stdin(Stdio::piped()).stdout(Stdio::null());
        } else {
            c.stdin(Stdio::null()).stdout(Stdio::piped());
        }
        let mut p = match crate::proc_guard::spawn_guarded(&mut c) {
            Ok(p) => p,
            Err(e) => {
                warn!("conn {n}: {}: {e}", cmd[0]);
                return None;
            }
        };
        if let Some(err) = p.stderr.take() {
            let tool = cmd[0].clone();
            std::thread::spawn(move || {
                let mut r = BufReader::new(err);
                let mut line = Vec::new();
                while r.read_until(b'\n', &mut line).is_ok_and(|k| k > 0) {
                    info!("conn {n}: {tool}: {}", String::from_utf8_lossy(&line).trim_end());
                    line.clear();
                }
            });
        }
        Some(p)
    }

    fn out_mark(&self, pid: i32, d: i64) {
        let Some(dir) = self.out_dir.as_ref().filter(|_| pid != 0) else { return };
        let mut m = self.out_n.lock().unwrap();
        let v = m.entry(pid).or_insert(0);
        *v += d;
        let f = dir.join(pid.to_string());
        if *v > 0 {
            let _ = std::fs::File::create(&f);
        } else {
            m.remove(&pid);
            let _ = std::fs::remove_file(&f);
        }
    }

    fn serve(&self, conn: UnixStream, n: u64) {
        let mut hdr = [0u8; 16];
        if (&conn).read_exact(&mut hdr).is_err() {
            return;
        }
        let u = |i: usize| u32::from_le_bytes(hdr[i..i + 4].try_into().unwrap());
        let (direction, rate, ch) = (u(4), u(8), u(12));
        if &hdr[..4] != b"x86A" || !(ch == 1 || ch == 2) || !(rate == 44100 || rate == 48000) {
            warn!("conn {n}: bad header {hdr:02x?}");
            return;
        }
        info!("conn {n}: {} {rate} Hz {ch} ch", if direction != 0 { "input" } else { "output" });
        if direction == 0 {
            let pid = peer_pid(&conn);
            self.out_mark(pid, 1);
            self.streams.insert(n as u32, OutputStreamInfo { host_pid: pid, rate, channels: ch });
            self.output(&conn, n, rate, ch);
            self.streams.remove(n as u32);
            self.out_mark(pid, -1);
        } else {
            self.input(&conn, n, rate, ch);
        }
    }

    fn output(&self, conn: &UnixStream, n: u64, rate: u32, ch: u32) {
        let mut p = if self.playback { self.spawn(n, true, rate, ch) } else { None };
        let mut stdin = p.as_mut().and_then(|p| p.stdin.take());
        self.taps.send(OPEN, n as u32, &[rate.to_le_bytes(), ch.to_le_bytes()].concat());
        let frame = 4 * ch as usize;
        let mut rest: Vec<u8> = Vec::new();
        let mut total: u64 = 0;
        let scale = self.player == Some(Player::Pacat) && self.gain != 1.0;
        let mut odd: Vec<u8> = Vec::new();
        let mut b = vec![0u8; 65536];
        let mut r = conn;
        loop {
            let k = match r.read(&mut b) {
                Ok(0) | Err(_) => break,
                Ok(k) => k,
            };
            let chunk = &b[..k];
            total += k as u64;
            if let Some(si) = stdin.as_mut() {
                let wrote = if scale {
                    odd.extend_from_slice(chunk);
                    let cut = odd.len() / 4 * 4;
                    let out: Vec<u8> = odd[..cut].as_chunks::<4>().0.iter().flat_map(|c| ((f32::from_ne_bytes(*c) as f64 * self.gain as f64) as f32).to_ne_bytes()).collect();
                    odd.drain(..cut);
                    si.write_all(&out)
                } else {
                    si.write_all(chunk)
                };
                if let (Err(_), Some(mut pp)) = (wrote, p.take()) {
                    ended(n, &mut pp, "player");
                    // what it still buffered goes nowhere
                    stdin = None;
                    std::thread::spawn(move || pp.wait());
                }
            }
            // the tap gets whole frames only
            rest.extend_from_slice(chunk);
            let cut = rest.len() / frame * frame;
            if cut > 0 {
                self.taps.send(DATA, n as u32, &rest[..cut]);
                rest.drain(..cut);
            }
        }
        self.taps.send(CLOSE, n as u32, &[]);
        info!("conn {n}: output ended ({:.1} s)", total as f64 / (4 * ch * rate) as f64);
        drop(stdin);
        if let Some(pp) = p {
            terminate(pp);
        }
    }

    /// `nframes` of the browser's microphone while it sends (its read place in `pos`), else `other`'s
    fn mic_or(&self, pos: &mut Option<u64>, rate: u32, ch: u32, nframes: usize, other: impl FnOnce() -> Vec<u8>) -> Vec<u8> {
        let feed = self.micfeed.lock().unwrap();
        if feed.active() {
            let (d, np) = mic_frames(&feed, *pos, rate, ch, nframes);
            *pos = Some(np);
            d
        } else {
            *pos = None;
            other()
        }
    }

    fn input(&self, conn: &UnixStream, n: u64, rate: u32, ch: u32) {
        // 10 ms blocks: the browser's microphone while it sends, else the host's (the recorder), else silence
        let block = (rate / 100) as usize;
        let mut pos: Option<u64> = None;
        let mut p = if self.mic { self.spawn(n, false, rate, ch) } else { None };
        let mut w = conn;
        let run = |p: &mut Option<Child>, pos: &mut Option<u64>, w: &mut &UnixStream| -> std::io::Result<()> {
            if let Some(pp) = p.as_mut() {
                let mut out = pp.stdout.take();
                let mut b = vec![0u8; 4096];
                loop {
                    let k = out.as_mut().map(|o| o.read(&mut b).unwrap_or(0)).unwrap_or(0);
                    if k == 0 {
                        // the recorder failed or quit: silence from here (closing would have the simulator reconnect
                        // at once, and again, many times a second)
                        ended(n, pp, "recorder");
                        break;
                    }
                    w.write_all(&self.mic_or(pos, rate, ch, k / (4 * ch as usize), || b[..k].to_vec()))?;
                }
            }
            let silence = vec![0u8; 4 * ch as usize * block];
            let mut t = Instant::now();
            loop {
                w.write_all(&self.mic_or(pos, rate, ch, block, || silence.clone()))?;
                t += Duration::from_millis(10);
                if let Some(d) = t.checked_duration_since(Instant::now()) {
                    std::thread::sleep(d);
                }
            }
        };
        let _ = run(&mut p, &mut pos, &mut w);
        info!("conn {n}: input ended");
        if let Some(pp) = p {
            terminate(pp);
        }
    }
}

fn ensure_private_socket_dir(d: &Path) -> std::io::Result<()> {
    if let Err(e) = std::fs::symlink_metadata(d) {
        if e.kind() == std::io::ErrorKind::NotFound {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d)?;
        } else {
            return Err(e);
        }
    }
    let m = std::fs::symlink_metadata(d)?;
    let uid = unsafe { libc::geteuid() };
    if !m.file_type().is_dir() || m.file_type().is_symlink() || m.uid() != uid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("unsafe socket directory {}", d.display()),
        ));
    }
    if m.mode() & 0o077 != 0 {
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn listen(path: &Path, mode: u32) -> std::io::Result<UnixListener> {
    if let Some(d) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        ensure_private_socket_dir(d)?;
    }
    let _ = std::fs::remove_file(path);
    let l = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(l)
}

fn abs_dir(path: &Path) -> PathBuf {
    std::path::absolute(path).ok().and_then(|p| Some(p.parent()?.to_path_buf())).unwrap_or_else(|| "/".into())
}

/// `x86sim ctl simaudio SOCKET`: serves until killed
pub fn run(path: &Path) -> std::io::Result<()> {
    // Handle SIGTERM/SIGINT cleanly so child pw-cat/pacat/parec processes receive PDEATHSIG / clean teardown.
    extern "C" fn on_term(_: libc::c_int) {
        // SAFETY: _exit is async-signal-safe; all child audio helpers have PR_SET_PDEATHSIG(SIGTERM) set via proc_guard.
        unsafe { libc::_exit(0) };
    }
    for sig in [libc::SIGTERM, libc::SIGINT] {
        unsafe { libc::signal(sig, on_term as *const () as libc::sighandler_t) };
    }
    let volume = std::env::var("X86SIM_AUDIO_VOLUME").unwrap_or_else(|_| "0.5".into());
    let playback = std::env::var("X86SIM_AUDIO_PLAYBACK").map(|v| v != "0").unwrap_or(true);
    let mic = std::env::var("X86SIM_AUDIO_MIC").map(|v| v != "0").unwrap_or(true) && playback;
    let player = if playback { pick_player() } else { None };
    // pacat: the volume, applied to the samples (pw-cat: --volume)
    let gain = volume.trim().parse::<f32>().ok().filter(|g| !g.is_nan()).map_or(0.5, |g| g.clamp(0.0, 1.0));
    let s = listen(path, 0o600)?;
    let tap_path = abs_dir(path).join("simaudio-tap.sock");
    let t = listen(&tap_path, 0o600)?;
    // the marks, a previous boot's removed
    let state_dir = abs_dir(path);
    let out = state_dir.join("simaudio-out");
    let _ = std::fs::remove_dir_all(&out);
    let out_dir = std::fs::create_dir_all(&out).is_ok().then_some(out);
    let streams = StreamRegistry::new(Some(state_dir.join("simaudio-streams.json")));
    let svc = Arc::new(Service { playback, mic, player, volume: volume.clone(), gain, taps: Taps::default(), micfeed: Mutex::default(), out_dir, out_n: Mutex::default(), streams });
    {
        let svc = svc.clone();
        std::thread::spawn(move || {
            for c in t.incoming().flatten() {
                if !peer_uid_ok(&c) {
                    continue;
                }
                let svc = svc.clone();
                std::thread::spawn(move || svc.taps.add(c, &svc.micfeed));
            }
        });
    }
    info!("listening on {} tap {} playback {playback} player {player:?} volume {volume} mic {mic}", path.display(), tap_path.display());
    for (i, c) in s.incoming().flatten().enumerate() {
        if !peer_uid_ok(&c) {
            continue;
        }
        let n = i as u64 + 1;
        let svc = svc.clone();
        std::thread::spawn(move || svc.serve(c, n));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn players() {
        let c = player_cmd(Player::PwCat, true, 48000, 2, "x86sim-out-3", "0.5");
        assert_eq!(c.join(" "), "pw-cat --playback -a --format f32 --rate 48000 --channels 2 --latency 40ms -P { node.name = \"x86sim-out-3\" media.name = \"iOS Simulator\" application.name = \"x86sim\" } --volume 0.5 -");
        let c = player_cmd(Player::Pacat, false, 44100, 1, "x86sim-in-4", "0.5");
        assert_eq!(c.join(" "), "parec --raw --format=float32le --rate=44100 --channels=1 --latency-msec=40 --client-name=x86sim --stream-name=iOS Simulator --property=node.name=x86sim-in-4 --property=state.restore-props=false");
        assert_eq!(tap_msg(OPEN, 7, &[1, 2]), vec![1, 7, 0, 0, 0, 2, 0, 0, 0, 1, 2]);
    }

    #[test]
    fn mic_feed() {
        let mut f = MicFeed::default();
        let samples: Vec<u8> = (0..3000).flat_map(|i| (i as f32).to_ne_bytes()).collect();
        f.write(&samples);
        assert!(f.active());
        // a new reader starts 20 ms behind the newest
        let (s, pos) = f.read(None, 10);
        assert_eq!(s[0], 2040.0);
        assert_eq!(pos, 2050);
        // at 44.1 kHz stereo: resampled by nearest sample, each one twice
        let (b, _) = mic_frames(&f, Some(2950), 44100, 2, 4);
        let v: Vec<f32> = b.as_chunks::<4>().0.iter().map(|c| f32::from_ne_bytes(*c)).collect();
        assert_eq!(v, vec![2950.0, 2950.0, 2951.0, 2951.0, 2952.0, 2952.0, 2953.0, 2953.0]);
        // past the end: zeros
        let (s, pos) = f.read(Some(2995), 10);
        assert_eq!(&s[..5], &[2995.0, 2996.0, 2997.0, 2998.0, 2999.0]);
        assert_eq!(&s[5..], &[0.0; 5]);
        assert_eq!(pos, 3000);
        f.off();
        assert!(!f.active());
    }

    #[test]
    fn stream_registry_tracks_open_and_close_atomically() {
        let path = std::env::temp_dir().join(format!("x86sim-simaudio-streams-{}.json", std::process::id()));
        let tmp = path.with_extension("json.tmp");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&tmp);

        let reg = StreamRegistry::new(Some(path.clone()));
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(v["schema"], 1);
        assert_eq!(v["streams"].as_object().unwrap().len(), 0);
        assert!(!tmp.exists());
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);

        reg.insert(1, OutputStreamInfo { host_pid: 4242, rate: 48000, channels: 2 });
        reg.insert(2, OutputStreamInfo { host_pid: 5151, rate: 44100, channels: 1 });
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(v["streams"]["1"]["host_pid"], 4242);
        assert_eq!(v["streams"]["1"]["rate"], 48000);
        assert_eq!(v["streams"]["1"]["channels"], 2);
        assert_eq!(v["streams"]["2"]["host_pid"], 5151);

        reg.remove(1);
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(v["streams"].get("1").is_none());
        assert_eq!(v["streams"]["2"]["host_pid"], 5151);

        reg.remove(2);
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(v["streams"].as_object().unwrap().len(), 0);
        assert!(!tmp.exists());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn peer_pid_on_unix_socketpair() {
        let (a, _b) = UnixStream::pair().unwrap();
        assert_eq!(peer_pid(&a), std::process::id() as i32);
        assert!(peer_uid_ok(&a));
    }

    #[test]
    fn audio_socket_uses_private_0600_mode() {
        let dir = std::env::temp_dir().join(format!("x86sim-simaudio-sock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let sock = dir.join("simaudio.sock");
        let _l = listen(&sock, 0o600).unwrap();
        assert_eq!(std::fs::symlink_metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::symlink_metadata(&sock).unwrap().permissions().mode() & 0o777, 0o600);
        let link = std::env::temp_dir().join(format!("x86sim-simaudio-link-{}", std::process::id()));
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(listen(&link.join("simaudio.sock"), 0o600).is_err());
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
