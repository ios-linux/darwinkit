//! Native non-browser 60 FPS desktop viewer (`x86sim view`) and zero-encode raw-BGRA
//! frame/HID bridge (`x86sim raw-stream`) for Windows `darwinkit view` and Linux X11.
//!
//! Eliminates H.264 encoding, WebCodecs decoding, WebSocket framing, and browser compositing
//! by reading `simfb`'s shared-memory BGRA ring directly:
//! - On Linux with X11 (`DISPLAY` set + `libX11.so.6` loaded dynamically via `dlopen`):
//!   blits directly from `Ring` to an X11 window via `XPutImage` with zero IPC hops.
//! - For Windows hosts (`darwinkit view`): `x86sim raw-stream` streams packed 32-bit BGRA
//!   frames (`FRM1`) over token-authenticated direct `hv_netvsc` TCP (`TCP_NODELAY`) and
//!   accepts full-duplex newline-delimited HID commands back on the same socket.

use crate::hid::{self, Hid, WheelUnit};
use crate::instance::{self, Instance};
use crate::ring::Ring;
use anyhow::{bail, Context, Result};
use std::ffi::{c_char, c_int, c_uint, c_ulong, c_void, CString};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const FRM1_MAGIC: [u8; 4] = *b"FRM1";
pub const FRM1_HDR_LEN: usize = 32;
const MAX_FRAME_DIM: u32 = 8192;
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(15);
const AUTH_TIMEOUT: Duration = Duration::from_secs(3);

/// Outcome of `run_view` on Unix: `Done(code)` when handled natively, or `FallbackWeb(device)`
/// when `--web` was requested or no X11 display is available.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewOutcome {
    Done(i32),
    FallbackWeb(Option<String>),
}

pub fn encode_frm1_header(w: u32, h: u32, stride: u32, seq: u64, t_ns: u64) -> [u8; FRM1_HDR_LEN] {
    let mut hdr = [0u8; FRM1_HDR_LEN];
    hdr[0..4].copy_from_slice(&FRM1_MAGIC);
    hdr[4..8].copy_from_slice(&w.to_le_bytes());
    hdr[8..12].copy_from_slice(&h.to_le_bytes());
    hdr[12..16].copy_from_slice(&stride.to_le_bytes());
    hdr[16..24].copy_from_slice(&seq.to_le_bytes());
    hdr[24..32].copy_from_slice(&t_ns.to_le_bytes());
    hdr
}

pub fn decode_frm1_header(hdr: &[u8; FRM1_HDR_LEN]) -> Option<(u32, u32, u32, u64, u64)> {
    if hdr[0..4] != FRM1_MAGIC {
        return None;
    }
    let w = u32::from_le_bytes(hdr[4..8].try_into().ok()?);
    let h = u32::from_le_bytes(hdr[8..12].try_into().ok()?);
    let stride = u32::from_le_bytes(hdr[12..16].try_into().ok()?);
    let seq = u64::from_le_bytes(hdr[16..24].try_into().ok()?);
    let t_ns = u64::from_le_bytes(hdr[24..32].try_into().ok()?);
    if w == 0 || h == 0 || w > MAX_FRAME_DIM || h > MAX_FRAME_DIM {
        return None;
    }
    if stride != w.saturating_mul(4) {
        return None;
    }
    Some((w, h, stride, seq, t_ns))
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

fn random_token_hex() -> Result<String> {
    let mut bytes = [0u8; 32];
    let mut f = std::fs::File::open("/dev/urandom").context("opening /dev/urandom")?;
    f.read_exact(&mut bytes).context("reading session token")?;
    Ok(crate::hex(&bytes))
}

fn snapshot_local_ipv4s() -> (Vec<Ipv4Addr>, Vec<Ipv4Addr>) {
    let mut eth = Vec::new();
    let mut other = Vec::new();
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs allocates a linked list freed by freeifaddrs below.
    if unsafe { libc::getifaddrs(&mut ifap) } != 0 || ifap.is_null() {
        return (eth, other);
    }
    let mut cur = ifap;
    while !cur.is_null() {
        // SAFETY: `cur` is a valid node in the list returned by getifaddrs.
        let ifa = unsafe { &*cur };
        if !ifa.ifa_addr.is_null()
            && !ifa.ifa_name.is_null()
            && (ifa.ifa_flags & (libc::IFF_UP as u32)) != 0
            && (ifa.ifa_flags & (libc::IFF_LOOPBACK as u32)) == 0
        {
            // SAFETY: `ifa_addr` is non-null; check `sa_family` before casting to `sockaddr_in`.
            let family = unsafe { (*ifa.ifa_addr).sa_family } as i32;
            if family == libc::AF_INET {
                let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                if ip.is_private() {
                    let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }.to_string_lossy();
                    if name.starts_with("eth") {
                        if !eth.contains(&ip) {
                            eth.push(ip);
                        }
                    } else if !other.contains(&ip) {
                        other.push(ip);
                    }
                }
            }
        }
        cur = ifa.ifa_next;
    }
    // SAFETY: `ifap` was returned by `getifaddrs`.
    unsafe { libc::freeifaddrs(ifap) };
    (eth, other)
}

fn collect_local_ipv4_candidates() -> Vec<String> {
    let (mut eth, mut other) = snapshot_local_ipv4s();
    // Only retry briefly if no non-loopback IPv4 interface is up yet (avoid 600ms spin on enp*/wlan* Linux hosts).
    if eth.is_empty() && other.is_empty() {
        let deadline = Instant::now() + Duration::from_millis(200);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(40));
            (eth, other) = snapshot_local_ipv4s();
            if !eth.is_empty() || !other.is_empty() {
                break;
            }
        }
    }
    eth.extend(other);
    eth.truncate(7);
    let mut out: Vec<String> = eth.into_iter().map(|ip| ip.to_string()).collect();
    out.push("127.0.0.1".to_string());
    out
}

fn pick_viewer_device(explicit: Option<&str>) -> Result<Instance> {
    if let Some(key) = explicit {
        if key == "booted" {
            return Ok(instance::load(&crate::devlife::configured_device()));
        }
        if let Some(i) = instance::pick(key) {
            return Ok(i);
        }
        bail!("no device '{key}' (run `x86sim device list`)");
    }
    // Honor explicit `--phone NAME` (`X86SIM_PHONE_GIVEN=1`) set by `x86sim.rs`.
    if std::env::var("X86SIM_PHONE_GIVEN").as_deref() == Ok("1") {
        if let Some(dir) = std::env::var_os("X86SIM_DEVICE").filter(|v| !v.is_empty()) {
            let p = std::path::PathBuf::from(dir);
            if p.join("sim.env").is_file() {
                return Ok(instance::load(&p));
            }
        }
    }
    // Prefer the first currently running or starting device.
    let summaries = instance::summaries_unprobed(0);
    if let Some(running) = summaries
        .iter()
        .find(|s| matches!(s.state.as_str(), "running" | "starting"))
    {
        return Ok(instance::load(&running.path));
    }
    // Otherwise use the configured default device if it exists.
    let cfg = crate::devlife::configured_device();
    if cfg.join("sim.env").is_file() {
        return Ok(instance::load(&cfg));
    }
    if let Some(first) = instance::list().into_iter().next() {
        return Ok(first);
    }
    bail!("no simulator devices found (create one with `x86sim device create`)")
}

/// Applies one newline-delimited HID command from a native viewer onto `Hid`.
pub fn apply_hid_command(hid: &mut Hid, line: &str, screen_w: u32, screen_h: u32) -> bool {
    let parts: Vec<&str> = line.split_whitespace().collect();
    let Some(&cmd) = parts.first() else {
        return false;
    };
    match cmd {
        "ping" => true,
        "touch" if parts.len() >= 4 => {
            let phase = parts[1];
            if !matches!(phase, "down" | "move" | "up") {
                return false;
            }
            let (Ok(x), Ok(y)) = (parts[2].parse::<f32>(), parts[3].parse::<f32>()) else {
                return false;
            };
            if !x.is_finite() || !y.is_finite() {
                return false;
            }
            let edge = if phase == "down" {
                parts
                    .get(4)
                    .copied()
                    .filter(|e| matches!(*e, "top" | "bottom" | "left" | "right"))
                    .or_else(|| hid::edge_at(x, y, screen_w.max(1), screen_h.max(1)))
            } else {
                None
            };
            hid.touch(phase, x, y, edge);
            true
        }
        "wheel" if parts.len() >= 6 && parts[1] == "notch" => {
            let (Ok(dx), Ok(dy), Ok(x), Ok(y)) = (
                parts[2].parse::<f32>(),
                parts[3].parse::<f32>(),
                parts[4].parse::<f32>(),
                parts[5].parse::<f32>(),
            ) else {
                return false;
            };
            if [dx, dy, x, y].iter().all(|v| v.is_finite()) {
                hid.wheel(WheelUnit::Notch, dx, dy, x, y);
                true
            } else {
                false
            }
        }
        "wheel" if parts.len() >= 8 && parts[1] == "px" => {
            let (Ok(dx), Ok(dy), Ok(x), Ok(y), Ok(pw), Ok(ph)) = (
                parts[2].parse::<f32>(),
                parts[3].parse::<f32>(),
                parts[4].parse::<f32>(),
                parts[5].parse::<f32>(),
                parts[6].parse::<f32>(),
                parts[7].parse::<f32>(),
            ) else {
                return false;
            };
            if [dx, dy, x, y, pw, ph].iter().all(|v| v.is_finite()) {
                hid.wheel(WheelUnit::Px(pw, ph), dx, dy, x, y);
                true
            } else {
                false
            }
        }
        "wheel_end" => {
            hid.wheel_end();
            true
        }
        "key" if parts.len() == 3 => {
            let down = match parts[1] {
                "down" => true,
                "up" => false,
                _ => return false,
            };
            let Ok(usage) = parts[2].parse::<u32>() else {
                return false;
            };
            hid.key(down, usage);
            true
        }
        "button" if parts.len() == 3 => {
            let down = match parts[2] {
                "down" => true,
                "up" => false,
                _ => return false,
            };
            if !parts[1].bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
                return false;
            }
            hid.button(parts[1], down);
            true
        }
        "press" if parts.len() == 2 => {
            if !parts[1].bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
                return false;
            }
            hid.press(parts[1]);
            true
        }
        "rotate" if parts.len() == 2 => {
            match parts[1] {
                "left" => {
                    hid.rotate(true);
                    true
                }
                "right" => {
                    hid.rotate(false);
                    true
                }
                _ => false,
            }
        }
        "orientation" if parts.len() == 2 => {
            if !parts[1].bytes().all(|b| b.is_ascii_alphanumeric()) {
                return false;
            }
            hid.orientation(parts[1]);
            true
        }
        "shake" => {
            hid.shake();
            true
        }
        "softkb" => {
            hid.soft_keyboard_toggle();
            true
        }
        "hwkb" if parts.len() == 2 => match parts[1] {
            "on" | "connect" => {
                hid.hw_keyboard(true);
                true
            }
            "off" | "disconnect" => {
                hid.hw_keyboard(false);
                true
            }
            "toggle" => {
                let cur = hid.hw_keyboard_connected();
                hid.hw_keyboard(!cur);
                true
            }
            _ => false,
        },
        _ => false,
    }
}

/// Runs `x86sim raw-stream [DEVICE] [--listen ADDR]` inside Linux / WSL2.
///
/// Emits one JSON offer line to stdout with `{proto, port, addrs, token, device, model, width, height}`,
/// accepts one token-authenticated TCP viewer over direct `hv_netvsc`, streams packed raw BGRA frames
/// (`FRM1`), and forwards full-duplex HID commands directly to `simhid.sock`.
pub fn run_raw_stream(args: &[String]) -> Result<i32> {
    // Ignore SIGPIPE so TCP viewer close or simulator restart (simhid.sock EPIPE) returns an
    // io::Error and unwinds cleanly instead of killing the process with signal 13.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    let mut device_arg: Option<String> = None;
    let mut listen_addr = "0.0.0.0:0".to_string();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" | "help" => {
                println!("Usage: x86sim raw-stream [DEVICE] [--listen ADDR]");
                println!("Streams raw BGRA frames (FRM1) and full-duplex HID over token-authenticated TCP.");
                return Ok(0);
            }
            "--listen" => {
                let Some(v) = args.get(i + 1) else {
                    bail!("--listen requires an address (e.g. 0.0.0.0:0)");
                };
                listen_addr = v.clone();
                i += 2;
            }
            other if other.starts_with('-') => bail!("unknown option '{other}'"),
            other => {
                if device_arg.is_none() {
                    device_arg = Some(other.to_string());
                } else {
                    bail!("unexpected argument '{other}'");
                }
                i += 1;
            }
        }
    }

    let inst = pick_viewer_device(device_arg.as_deref())?;
    let token = random_token_hex()?;
    let listener = TcpListener::bind(&listen_addr)
        .with_context(|| format!("binding raw-stream listener on {listen_addr}"))?;
    let local_port = listener.local_addr()?.port();
    let addrs = collect_local_ipv4_candidates();

    let mut ring = Ring::new(&inst.ring);
    let (init_w, init_h) = ring.size().unwrap_or(inst.screen);

    let offer = serde_json::json!({
        "proto": "frm1",
        "port": local_port,
        "addrs": addrs,
        "token": token,
        "device": inst.name,
        "device_id": inst.id,
        "model": inst.model,
        "width": init_w,
        "height": init_h,
    });
    {
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "{offer}")?;
        stdout.flush()?;
    }

    let stop = Arc::new(AtomicBool::new(false));
    // Exit promptly if the parent viewer closes stdin (e.g. Windows viewer closed or killed).
    let stop_stdin = Arc::clone(&stop);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = [0u8; 64];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => {
                    stop_stdin.store(true, Ordering::Release);
                    break;
                }
                Ok(_) => {}
            }
        }
    });

    // Accept one authenticated client within ACCEPT_TIMEOUT, keeping listener alive across
    // stray probes / failed auth attempts (up to 8 rejections).
    listener.set_nonblocking(true)?;
    let accept_deadline = Instant::now() + ACCEPT_TIMEOUT;
    let mut rejected = 0u32;
    let mut stream = loop {
        if stop.load(Ordering::Acquire) {
            return Ok(0);
        }
        match listener.accept() {
            Ok((mut s, _peer)) => {
                let _ = s.set_nonblocking(false);
                let _ = s.set_nodelay(true);
                let _ = s.set_read_timeout(Some(AUTH_TIMEOUT));
                let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
                let mut got_tok = [0u8; 64];
                if s.read_exact(&mut got_tok).is_ok() && ct_eq(&got_tok, token.as_bytes()) {
                    if s.write_all(b"OK\n").is_ok() && s.flush().is_ok() {
                        break s;
                    }
                }
                rejected += 1;
                if rejected >= 8 {
                    bail!("raw-stream aborted after {rejected} rejected handshake attempts");
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= accept_deadline {
                    bail!("timed out waiting for viewer connection on port {local_port}");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e).context("accepting raw-stream connection"),
        }
    };
    drop(listener);

    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    // Short read timeout so HID reader thread checks `stop` periodically.
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));

    let cur_w = Arc::new(AtomicU32::new(init_w.max(1)));
    let cur_h = Arc::new(AtomicU32::new(init_h.max(1)));

    // Dedicated HID reader thread receiving newline commands from the viewer.
    let hid_stream = stream.try_clone().context("cloning raw-stream for HID")?;
    let hid_sock = inst.sock.clone();
    let stop_hid = Arc::clone(&stop);
    let hid_w = Arc::clone(&cur_w);
    let hid_h = Arc::clone(&cur_h);
    let hid_thread = std::thread::spawn(move || {
        let mut hid = Hid::new(&hid_sock);
        let mut reader = BufReader::new(hid_stream);
        let mut line = String::new();
        while !stop_hid.load(Ordering::Acquire) {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    stop_hid.store(true, Ordering::Release);
                    break;
                }
                Ok(_) => {
                    if line.len() <= 512 {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            apply_hid_command(
                                &mut hid,
                                trimmed,
                                hid_w.load(Ordering::Relaxed),
                                hid_h.load(Ordering::Relaxed),
                            );
                        }
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => {
                    stop_hid.store(true, Ordering::Release);
                    break;
                }
            }
        }
    });

    // Reusable packed-frame buffer (zero per-frame heap churn).
    let mut packed: Vec<u8> = Vec::new();
    let mut last_seq: u64 = 0;
    let mut last_gen: Option<(u64, u64)> = None;

    while !stop.load(Ordering::Acquire) {
        let mut sent_any = false;
        let cur_seq = ring.seq();
        let cur_gen = ring.generation();
        if cur_gen != last_gen {
            last_gen = cur_gen;
            last_seq = 0;
        }
        if cur_seq > last_seq {
            let frame_info = ring.latest_with(|fr, pixels| {
                if fr.seq <= last_seq {
                    return None;
                }
                let w = fr.w;
                let h = fr.h;
                let stride = fr.stride as usize;
                let row_bytes = (w as usize).saturating_mul(4);
                let total = row_bytes.saturating_mul(h as usize);
                if w == 0 || h == 0 || w > MAX_FRAME_DIM || h > MAX_FRAME_DIM || stride < row_bytes {
                    return None;
                }
                if stride == row_bytes {
                    if pixels.len() < total {
                        return None;
                    }
                    packed.clear();
                    packed.extend_from_slice(&pixels[..total]);
                } else {
                    if pixels.len() < stride.saturating_mul(h as usize) {
                        return None;
                    }
                    packed.clear();
                    packed.reserve(total);
                    for y in 0..h as usize {
                        let row_start = y * stride;
                        packed.extend_from_slice(&pixels[row_start..row_start + row_bytes]);
                    }
                }
                Some((w, h, row_bytes as u32, fr.seq, fr.t_ns))
            });

            if let Some(Some((w, h, out_stride, seq, t_ns))) = frame_info {
                if seq > last_seq {
                    cur_w.store(w, Ordering::Relaxed);
                    cur_h.store(h, Ordering::Relaxed);
                    let hdr = encode_frm1_header(w, h, out_stride, seq, t_ns);
                    if stream.write_all(&hdr).is_err() || stream.write_all(&packed).is_err() {
                        stop.store(true, Ordering::Release);
                        break;
                    }
                    last_seq = seq;
                    sent_any = true;
                }
            }
        }

        if !sent_any {
            let next = ring.wait(last_seq, Duration::from_millis(250));
            if next == 0 {
                // Simulator not booted yet or ring momentarily recreated: brief backoff.
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    let _ = stream.shutdown(std::net::Shutdown::Both);
    let _ = hid_thread.join();
    Ok(0)
}

/// Computes the aspect-ratio-preserving destination rect `(dx, dy, dw, dh)` for a source frame
/// `(fw, fh)` inside a window client area `(cw, ch)`.
pub fn aspect_fit_rect(cw: u32, ch: u32, fw: u32, fh: u32) -> (i32, i32, u32, u32) {
    if cw == 0 || ch == 0 || fw == 0 || fh == 0 {
        return (0, 0, cw.max(1), ch.max(1));
    }
    let scale = (cw as f64 / fw as f64).min(ch as f64 / fh as f64);
    let dw = ((fw as f64 * scale).round() as u32).clamp(1, cw);
    let dh = ((fh as f64 * scale).round() as u32).clamp(1, ch);
    let dx = ((cw - dw) / 2) as i32;
    let dy = ((ch - dh) / 2) as i32;
    (dx, dy, dw, dh)
}

/// Runs `x86sim view [DEVICE] [--scale F] [--bench-secs N] [--web]` on Linux/Unix.
///
/// Opens a native zero-encode 60 FPS X11 window via dynamic `dlopen("libX11.so.6")` reading
/// `simfb`'s shared-memory ring directly. Falls back cleanly to `ViewOutcome::FallbackWeb`
/// (browser hub) when `--web` is passed or no X11 `DISPLAY` is present.
pub fn run_view(args: &[String]) -> Result<ViewOutcome> {
    let mut device_arg: Option<String> = None;
    let mut scale: f64 = 1.0;
    let mut bench_secs: Option<u64> = None;
    let mut force_web = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" | "help" => {
                println!("Usage: x86sim view [DEVICE] [--scale F] [--bench-secs N] [--web]");
                println!();
                println!("Opens a native 60 FPS desktop window (zero browser/H.264 overhead) reading");
                println!("the simulator framebuffer directly. Falls back to the browser hub if no");
                println!("X11 DISPLAY is available or when --web is passed.");
                return Ok(ViewOutcome::Done(0));
            }
            "--web" => {
                force_web = true;
                i += 1;
            }
            "--scale" => {
                let Some(v) = args.get(i + 1) else {
                    bail!("--scale requires a positive number");
                };
                scale = v.parse::<f64>().context("parsing --scale")?;
                if !scale.is_finite() || scale <= 0.1 || scale > 4.0 {
                    bail!("--scale must be between 0.1 and 4.0");
                }
                i += 2;
            }
            "--bench-secs" => {
                let Some(v) = args.get(i + 1) else {
                    bail!("--bench-secs requires seconds");
                };
                bench_secs = Some(v.parse::<u64>().context("parsing --bench-secs")?);
                i += 2;
            }
            other if other.starts_with('-') => bail!("unknown option '{other}'"),
            other => {
                if device_arg.is_none() {
                    device_arg = Some(other.to_string());
                } else {
                    bail!("unexpected argument '{other}'");
                }
                i += 1;
            }
        }
    }

    if force_web {
        return Ok(ViewOutcome::FallbackWeb(device_arg));
    }

    let inst = pick_viewer_device(device_arg.as_deref())?;

    // Headless benchmark mode when requested without an X11 display.
    let has_display = std::env::var("DISPLAY").is_ok_and(|d| !d.trim().is_empty());
    if let Some(secs) = bench_secs {
        if !has_display {
            return run_ring_bench(&inst, secs).map(ViewOutcome::Done);
        }
    }
    if !has_display {
        return Ok(ViewOutcome::FallbackWeb(device_arg));
    }

    match x11::run_native_x11(&inst, scale, bench_secs) {
        Ok(code) => Ok(ViewOutcome::Done(code)),
        Err(e) => {
            if bench_secs.is_some() {
                return Err(e);
            }
            eprintln!("x86sim view: native X11 unavailable ({e:#}); falling back to browser hub");
            Ok(ViewOutcome::FallbackWeb(device_arg))
        }
    }
}

fn run_ring_bench(inst: &Instance, secs: u64) -> Result<i32> {
    let mut ring = Ring::new(&inst.ring);
    let start = Instant::now();
    let deadline = start + Duration::from_secs(secs.max(1));
    let mut last_seq = 0u64;
    let mut frames = 0u64;
    let mut intervals_ms: Vec<f64> = Vec::new();
    let mut prev_t: Option<Instant> = None;
    let mut last_dim = (0u32, 0u32);

    while Instant::now() < deadline {
        if let Some(fr) = ring.latest() {
            if fr.seq != last_seq {
                let now = Instant::now();
                if let Some(p) = prev_t {
                    intervals_ms.push(now.duration_since(p).as_secs_f64() * 1000.0);
                }
                prev_t = Some(now);
                last_seq = fr.seq;
                last_dim = (fr.w, fr.h);
                frames += 1;
                continue;
            }
        }
        ring.wait(last_seq, Duration::from_millis(50));
    }

    intervals_ms.sort_by(|a, b| a.total_cmp(b));
    let pct = |p: f64| -> f64 {
        if intervals_ms.is_empty() {
            0.0
        } else {
            let idx = ((intervals_ms.len() - 1) as f64 * p).round() as usize;
            intervals_ms[idx]
        }
    };
    let elapsed = start.elapsed().as_secs_f64().max(0.001);
    let report = serde_json::json!({
        "viewer": "linux-ring-direct",
        "device": inst.name,
        "width": last_dim.0,
        "height": last_dim.1,
        "elapsed_s": (elapsed * 100.0).round() / 100.0,
        "frames": frames,
        "fps": ((frames as f64 / elapsed) * 100.0).round() / 100.0,
        "p50_ms": (pct(0.50) * 100.0).round() / 100.0,
        "p95_ms": (pct(0.95) * 100.0).round() / 100.0,
        "p99_ms": (pct(0.99) * 100.0).round() / 100.0,
        "max_gap_ms": (intervals_ms.last().copied().unwrap_or(0.0) * 100.0).round() / 100.0,
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(0)
}

/// Minimal dynamic `dlopen("libX11.so.6")` native X11 60 FPS viewer (zero compile-time X11 link dep).
#[allow(dead_code)]
mod x11 {
    use super::*;

    const EXPOSURE_MASK: c_ulong = 1 << 15;
    const BUTTON_PRESS_MASK: c_ulong = 1 << 2;
    const BUTTON_RELEASE_MASK: c_ulong = 1 << 3;
    const POINTER_MOTION_MASK: c_ulong = 1 << 6;
    const KEY_PRESS_MASK: c_ulong = 1 << 0;
    const KEY_RELEASE_MASK: c_ulong = 1 << 1;
    const STRUCTURE_NOTIFY_MASK: c_ulong = 1 << 17;

    const KEY_PRESS: c_int = 2;
    const KEY_RELEASE: c_int = 3;
    const BUTTON_PRESS: c_int = 4;
    const BUTTON_RELEASE: c_int = 5;
    const MOTION_NOTIFY: c_int = 6;
    const EXPOSE: c_int = 12;
    const CONFIGURE_NOTIFY: c_int = 22;
    const CLIENT_MESSAGE: c_int = 33;
    const ZPIXMAP: c_int = 2;

    #[repr(C)]
    struct XEventRaw {
        event_type: c_int,
        pad: [c_ulong; 24],
    }

    #[repr(C)]
    struct XButtonEvent {
        event_type: c_int,
        serial: c_ulong,
        send_event: c_int,
        display: *mut c_void,
        window: c_ulong,
        root: c_ulong,
        subwindow: c_ulong,
        time: c_ulong,
        x: c_int,
        y: c_int,
        x_root: c_int,
        y_root: c_int,
        state: c_uint,
        button: c_uint,
        same_screen: c_int,
    }

    #[repr(C)]
    struct XMotionEvent {
        event_type: c_int,
        serial: c_ulong,
        send_event: c_int,
        display: *mut c_void,
        window: c_ulong,
        root: c_ulong,
        subwindow: c_ulong,
        time: c_ulong,
        x: c_int,
        y: c_int,
        x_root: c_int,
        y_root: c_int,
        state: c_uint,
        is_hint: c_char,
        same_screen: c_int,
    }

    #[repr(C)]
    struct XConfigureEvent {
        event_type: c_int,
        serial: c_ulong,
        send_event: c_int,
        display: *mut c_void,
        event: c_ulong,
        window: c_ulong,
        x: c_int,
        y: c_int,
        width: c_int,
        height: c_int,
        border_width: c_int,
        above: c_ulong,
        override_redirect: c_int,
    }

    #[repr(C)]
    struct XClientMessageEvent {
        event_type: c_int,
        serial: c_ulong,
        send_event: c_int,
        display: *mut c_void,
        window: c_ulong,
        message_type: c_ulong,
        format: c_int,
        data_l: [c_ulong; 5],
    }

    #[repr(C)]
    struct XKeyEvent {
        event_type: c_int,
        serial: c_ulong,
        send_event: c_int,
        display: *mut c_void,
        window: c_ulong,
        root: c_ulong,
        subwindow: c_ulong,
        time: c_ulong,
        x: c_int,
        y: c_int,
        x_root: c_int,
        y_root: c_int,
        state: c_uint,
        keycode: c_uint,
        same_screen: c_int,
    }

    struct LibX11 {
        handle: *mut c_void,
        open_display: unsafe extern "C" fn(*const c_char) -> *mut c_void,
        close_display: unsafe extern "C" fn(*mut c_void) -> c_int,
        default_screen: unsafe extern "C" fn(*mut c_void) -> c_int,
        root_window: unsafe extern "C" fn(*mut c_void, c_int) -> c_ulong,
        default_visual: unsafe extern "C" fn(*mut c_void, c_int) -> *mut c_void,
        default_depth: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
        create_simple_window: unsafe extern "C" fn(
            *mut c_void,
            c_ulong,
            c_int,
            c_int,
            c_uint,
            c_uint,
            c_uint,
            c_ulong,
            c_ulong,
        ) -> c_ulong,
        store_name: unsafe extern "C" fn(*mut c_void, c_ulong, *const c_char) -> c_int,
        select_input: unsafe extern "C" fn(*mut c_void, c_ulong, c_ulong) -> c_int,
        map_window: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int,
        create_gc: unsafe extern "C" fn(*mut c_void, c_ulong, c_ulong, *mut c_void) -> *mut c_void,
        free_gc: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
        create_image: unsafe extern "C" fn(
            *mut c_void,
            *mut c_void,
            c_uint,
            c_int,
            c_int,
            *mut c_char,
            c_uint,
            c_uint,
            c_int,
            c_int,
        ) -> *mut c_void,
        put_image: unsafe extern "C" fn(
            *mut c_void,
            c_ulong,
            *mut c_void,
            *mut c_void,
            c_int,
            c_int,
            c_int,
            c_int,
            c_uint,
            c_uint,
        ) -> c_int,
        pending: unsafe extern "C" fn(*mut c_void) -> c_int,
        next_event: unsafe extern "C" fn(*mut c_void, *mut XEventRaw) -> c_int,
        intern_atom: unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> c_ulong,
        set_wm_protocols: unsafe extern "C" fn(*mut c_void, c_ulong, *mut c_ulong, c_int) -> c_int,
        flush: unsafe extern "C" fn(*mut c_void) -> c_int,
        lookup_keysym: unsafe extern "C" fn(*mut XKeyEvent, c_int) -> c_ulong,
        free: unsafe extern "C" fn(*mut c_void) -> c_int,
    }

    impl Drop for LibX11 {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe { libc::dlclose(self.handle) };
            }
        }
    }

    unsafe fn sym<T: Copy>(handle: *mut c_void, name: &[u8]) -> Result<T> {
        let p = libc::dlsym(handle, name.as_ptr() as *const c_char);
        if p.is_null() {
            bail!("missing libX11 symbol {}", String::from_utf8_lossy(name));
        }
        Ok(std::mem::transmute_copy(&p))
    }

    impl LibX11 {
        fn load() -> Result<Self> {
            let lib_name = CString::new("libX11.so.6")?;
            let handle = unsafe { libc::dlopen(lib_name.as_ptr(), libc::RTLD_LAZY) };
            if handle.is_null() {
                bail!("could not dlopen libX11.so.6");
            }
            let res = unsafe {
                Ok(Self {
                    handle,
                    open_display: sym(handle, b"XOpenDisplay\0")?,
                    close_display: sym(handle, b"XCloseDisplay\0")?,
                    default_screen: sym(handle, b"XDefaultScreen\0")?,
                    root_window: sym(handle, b"XRootWindow\0")?,
                    default_visual: sym(handle, b"XDefaultVisual\0")?,
                    default_depth: sym(handle, b"XDefaultDepth\0")?,
                    create_simple_window: sym(handle, b"XCreateSimpleWindow\0")?,
                    store_name: sym(handle, b"XStoreName\0")?,
                    select_input: sym(handle, b"XSelectInput\0")?,
                    map_window: sym(handle, b"XMapWindow\0")?,
                    create_gc: sym(handle, b"XCreateGC\0")?,
                    free_gc: sym(handle, b"XFreeGC\0")?,
                    create_image: sym(handle, b"XCreateImage\0")?,
                    put_image: sym(handle, b"XPutImage\0")?,
                    pending: sym(handle, b"XPending\0")?,
                    next_event: sym(handle, b"XNextEvent\0")?,
                    intern_atom: sym(handle, b"XInternAtom\0")?,
                    set_wm_protocols: sym(handle, b"XSetWMProtocols\0")?,
                    flush: sym(handle, b"XFlush\0")?,
                    lookup_keysym: sym(handle, b"XLookupKeysym\0")?,
                    free: sym(handle, b"XFree\0")?,
                })
            };
            if res.is_err() {
                unsafe { libc::dlclose(handle) };
            }
            res
        }
    }

    fn fill_bgra_rect(dst: &mut [u8], cw: usize, x0: usize, y0: usize, x1: usize, y1: usize) {
        const BG: [u8; 4] = [0x14, 0x12, 0x12, 0xFF];
        for y in y0..y1 {
            let start = (y * cw + x0) * 4;
            let end = (y * cw + x1) * 4;
            if end <= dst.len() && start < end {
                for px in dst[start..end].chunks_exact_mut(4) {
                    px.copy_from_slice(&BG);
                }
            }
        }
    }

    fn blit_scaled_bgra(
        dst: &mut [u8],
        cw: usize,
        ch: usize,
        src: &[u8],
        fw: usize,
        fh: usize,
        src_stride: usize,
        x_src_cache: &mut (usize, usize, Vec<usize>),
    ) {
        let (dx, dy, dw, dh) = aspect_fit_rect(cw as u32, ch as u32, fw as u32, fh as u32);
        let (dx, dy, dw, dh) = (dx.max(0) as usize, dy.max(0) as usize, dw as usize, dh as usize);
        if dw == 0 || dh == 0 || fw == 0 || fh == 0 {
            fill_bgra_rect(dst, cw, 0, 0, cw, ch);
            return;
        }
        // Only paint letterbox strips instead of clearing and overwriting the entire canvas.
        if dy > 0 {
            fill_bgra_rect(dst, cw, 0, 0, cw, dy.min(ch));
        }
        let y_end = (dy + dh).min(ch);
        if y_end < ch {
            fill_bgra_rect(dst, cw, 0, y_end, cw, ch);
        }
        if dx > 0 {
            fill_bgra_rect(dst, cw, 0, dy, dx.min(cw), y_end);
        }
        let x_end = (dx + dw).min(cw);
        if x_end < cw {
            fill_bgra_rect(dst, cw, x_end, dy, cw, y_end);
        }
        if dw != fw && (x_src_cache.0 != dw || x_src_cache.1 != fw || x_src_cache.2.len() != dw) {
            x_src_cache.0 = dw;
            x_src_cache.1 = fw;
            x_src_cache.2.clear();
            x_src_cache.2.extend((0..dw).map(|x| ((x * fw) / dw) * 4));
        }
        for y in 0..dh {
            let sy = (y * fh) / dh;
            let srow = sy * src_stride;
            let drow = (dy + y) * cw * 4 + dx * 4;
            if srow + fw * 4 > src.len() || drow + dw * 4 > dst.len() {
                continue;
            }
            if dw == fw {
                dst[drow..drow + dw * 4].copy_from_slice(&src[srow..srow + fw * 4]);
            } else {
                let sline = &src[srow..];
                let dline = &mut dst[drow..drow + dw * 4];
                for (&sx_b, dpx) in x_src_cache.2.iter().zip(dline.chunks_exact_mut(4)) {
                    dpx.copy_from_slice(&sline[sx_b..sx_b + 4]);
                }
            }
        }
    }

    fn keysym_to_hid_usage(ks: c_ulong) -> Option<u32> {
        match ks {
            0xFF08 => Some(0x2A), // BackSpace
            0xFF09 => Some(0x2B), // Tab
            0xFF0D => Some(0x28), // Return
            0xFF1B => Some(0x29), // Escape
            0xFF51 => Some(0x50), // Left
            0xFF52 => Some(0x52), // Up
            0xFF53 => Some(0x4F), // Right
            0xFF54 => Some(0x51), // Down
            0xFFFF => Some(0x4C), // Delete
            0xFFE1 => Some(0xE1), // Shift_L
            0xFFE2 => Some(0xE5), // Shift_R
            0xFFE3 => Some(0xE0), // Control_L
            0xFFE4 => Some(0xE4), // Control_R
            0xFFE9 => Some(0xE2), // Alt_L
            0xFFEA => Some(0xE6), // Alt_R
            0x20..=0x7E => crate::keymap::us_stroke(ks as u8 as char).map(|s| s.usage),
            _ => None,
        }
    }

    pub fn run_native_x11(inst: &Instance, scale: f64, bench_secs: Option<u64>) -> Result<i32> {
        // Ignore SIGPIPE so simhid.sock reconnects cleanly if the simulator restarts while viewing.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
        let x11 = LibX11::load()?;
        let dpy = unsafe { (x11.open_display)(std::ptr::null()) };
        if dpy.is_null() {
            bail!("XOpenDisplay returned null");
        }
        let screen = unsafe { (x11.default_screen)(dpy) };
        let root = unsafe { (x11.root_window)(dpy, screen) };
        let visual = unsafe { (x11.default_visual)(dpy, screen) };
        let depth = unsafe { (x11.default_depth)(dpy, screen) };
        if depth < 24 {
            unsafe { (x11.close_display)(dpy) };
            bail!("X11 display depth {depth} < 24");
        }

        let mut ring = Ring::new(&inst.ring);
        let (mut fw, mut fh) = ring.size().unwrap_or(inst.screen);
        let init_h = ((fh.min(880) as f64) * scale).round().clamp(320.0, 1440.0) as u32;
        let init_w = ((init_h as f64 * fw as f64 / fh.max(1) as f64).round() as u32).clamp(200, 2048);
        let (mut cw, mut ch) = (init_w, init_h);

        let win = unsafe {
            (x11.create_simple_window)(dpy, root, 60, 60, cw, ch, 0, 0x0012_1214, 0x0012_1214)
        };
        let title_c = CString::new(format!("DarwinKit — {} ({})", inst.name, inst.model))?;
        unsafe {
            (x11.store_name)(dpy, win, title_c.as_ptr());
            (x11.select_input)(
                dpy,
                win,
                EXPOSURE_MASK
                    | BUTTON_PRESS_MASK
                    | BUTTON_RELEASE_MASK
                    | POINTER_MOTION_MASK
                    | KEY_PRESS_MASK
                    | KEY_RELEASE_MASK
                    | STRUCTURE_NOTIFY_MASK,
            );
        }
        let wm_del_name = CString::new("WM_DELETE_WINDOW")?;
        let mut wm_del = unsafe { (x11.intern_atom)(dpy, wm_del_name.as_ptr(), 0) };
        unsafe {
            (x11.set_wm_protocols)(dpy, win, &mut wm_del, 1);
            (x11.map_window)(dpy, win);
            (x11.flush)(dpy);
        }
        let gc = unsafe { (x11.create_gc)(dpy, win, 0, std::ptr::null_mut()) };

        let mut hid = Hid::new(&inst.sock);
        let mut dragging = false;
        let mut pending_move: Option<(f32, f32)> = None;
        let mut last_move_sent: Option<Instant> = None;
        const MOVE_MIN_INTERVAL: Duration = Duration::from_millis(8);
        let mut last_seq = 0u64;
        let mut last_gen = ring.generation();
        let mut last_frame: Vec<u8> = Vec::new();
        let mut staging_frame: Vec<u8> = Vec::new();
        let mut x_src_cache: (usize, usize, Vec<usize>) = (0, 0, Vec::new());
        let mut last_stride = 0usize;
        let mut canvas: Vec<u8> = vec![0u8; (cw as usize) * (ch as usize) * 4];
        let mut fps_frames = 0u32;
        let mut fps_t0 = Instant::now();
        let bench_start = Instant::now();
        let mut bench_frames = 0u64;
        let mut bench_gaps_ms: Vec<f64> = Vec::new();
        let mut prev_frame_t: Option<Instant> = None;

        let to_norm = |mx: i32, my: i32, cw: u32, ch: u32, fw: u32, fh: u32| -> (f32, f32) {
            let (dx, dy, dw, dh) = aspect_fit_rect(cw, ch, fw, fh);
            let nx = ((mx - dx) as f32 / dw.max(1) as f32).clamp(0.0, 1.0);
            let ny = ((my - dy) as f32 / dh.max(1) as f32).clamp(0.0, 1.0);
            (nx, ny)
        };

        let mut running = true;
        while running {
            if let Some(secs) = bench_secs {
                if bench_start.elapsed() >= Duration::from_secs(secs.max(1)) {
                    break;
                }
            }

            let mut need_paint = false;
            while unsafe { (x11.pending)(dpy) } > 0 {
                let mut ev = XEventRaw {
                    event_type: 0,
                    pad: [0; 24],
                };
                unsafe { (x11.next_event)(dpy, &mut ev) };
                match ev.event_type {
                    CLIENT_MESSAGE => {
                        let cm = unsafe { &*(&ev as *const XEventRaw as *const XClientMessageEvent) };
                        if cm.format == 32 && cm.data_l[0] == wm_del {
                            running = false;
                        }
                    }
                    CONFIGURE_NOTIFY => {
                        let cfg = unsafe { &*(&ev as *const XEventRaw as *const XConfigureEvent) };
                        let nw = (cfg.width.max(1) as u32).min(MAX_FRAME_DIM);
                        let nh = (cfg.height.max(1) as u32).min(MAX_FRAME_DIM);
                        if nw != cw || nh != ch {
                            cw = nw;
                            ch = nh;
                            canvas.resize((cw as usize) * (ch as usize) * 4, 0);
                            need_paint = true;
                        }
                    }
                    EXPOSE => {
                        need_paint = true;
                    }
                    BUTTON_PRESS => {
                        let b = unsafe { &*(&ev as *const XEventRaw as *const XButtonEvent) };
                        let (nx, ny) = to_norm(b.x, b.y, cw, ch, fw, fh);
                        match b.button {
                            1 => {
                                dragging = true;
                                pending_move = None;
                                let edge = hid::edge_at(nx, ny, fw, fh);
                                hid.touch("down", nx, ny, edge);
                            }
                            3 => hid.hold("home", 80),
                            4 => hid.wheel(WheelUnit::Notch, 0.0, -3.0, nx, ny),
                            5 => hid.wheel(WheelUnit::Notch, 0.0, 3.0, nx, ny),
                            _ => {}
                        }
                    }
                    BUTTON_RELEASE => {
                        let b = unsafe { &*(&ev as *const XEventRaw as *const XButtonEvent) };
                        if b.button == 1 && dragging {
                            dragging = false;
                            pending_move = None;
                            let (nx, ny) = to_norm(b.x, b.y, cw, ch, fw, fh);
                            hid.touch("up", nx, ny, None);
                        }
                    }
                    MOTION_NOTIFY => {
                        if dragging {
                            let m = unsafe { &*(&ev as *const XEventRaw as *const XMotionEvent) };
                            let (nx, ny) = to_norm(m.x, m.y, cw, ch, fw, fh);
                            // Coalesce high-rate X11 pointer motion (latest-position-wins, <= 120 Hz).
                            pending_move = Some((nx, ny));
                        }
                    }
                    KEY_PRESS | KEY_RELEASE => {
                        let down = ev.event_type == KEY_PRESS;
                        let ke = unsafe { &mut *(&mut ev as *mut XEventRaw as *mut XKeyEvent) };
                        let ks = unsafe { (x11.lookup_keysym)(ke, 0) };
                        let ctrl = (ke.state & 0x04) != 0;
                        let shift = (ke.state & 0x01) != 0;
                        if ctrl && (ks == 0x6B || ks == 0x4B) {
                            // Ctrl+K: toggle software keyboard; Ctrl+Shift+K: toggle hardware keyboard.
                            if down {
                                if shift {
                                    let cur = hid.hw_keyboard_connected();
                                    hid.hw_keyboard(!cur);
                                } else {
                                    hid.soft_keyboard_toggle();
                                }
                            }
                        } else if down && ks == 0xFFBE {
                            hid.hold("home", 80); // F1
                        } else if down && ks == 0xFFBF {
                            hid.hold("lock", 80); // F2
                        } else if down && ks == 0xFFC0 {
                            hid.rotate(true); // F3
                        } else if down && ks == 0xFFC1 {
                            hid.rotate(false); // F4
                        } else if down && ks == 0xFFC2 {
                            hid.shake(); // F5
                        } else if down && ks == 0xFFC3 {
                            hid.soft_keyboard_toggle(); // F6
                        } else if let Some(u) = keysym_to_hid_usage(ks) {
                            hid.key(down, u);
                        }
                    }
                    _ => {}
                }
            }

            if dragging {
                if let Some((nx, ny)) = pending_move {
                    if last_move_sent.is_none_or(|t| t.elapsed() >= MOVE_MIN_INTERVAL) {
                        pending_move = None;
                        last_move_sent = Some(Instant::now());
                        hid.touch("move", nx, ny, None);
                    }
                }
            }

            if !running {
                break;
            }

            let cur_seq = ring.seq();
            let cur_gen = ring.generation();
            if cur_gen != last_gen {
                last_gen = cur_gen;
                last_seq = 0;
            }
            if cur_seq > last_seq {
                let updated = ring.latest_with(|fr, pixels| {
                    if fr.seq <= last_seq {
                        return None;
                    }
                    staging_frame.clear();
                    staging_frame.extend_from_slice(pixels);
                    Some((fr.seq, fr.w, fr.h, fr.stride as usize))
                });
                if let Some(Some((seq, w, h, stride))) = updated {
                    std::mem::swap(&mut last_frame, &mut staging_frame);
                    if bench_secs.is_some() {
                        let now = Instant::now();
                        if let Some(p) = prev_frame_t {
                            bench_gaps_ms.push(now.duration_since(p).as_secs_f64() * 1000.0);
                        }
                        prev_frame_t = Some(now);
                        bench_frames += 1;
                    }
                    last_seq = seq;
                    fw = w;
                    fh = h;
                    last_stride = stride;
                    need_paint = true;
                    fps_frames += 1;
                }
            }

            if need_paint && !last_frame.is_empty() {
                blit_scaled_bgra(
                    &mut canvas,
                    cw as usize,
                    ch as usize,
                    &last_frame,
                    fw as usize,
                    fh as usize,
                    last_stride,
                    &mut x_src_cache,
                );
                let img = unsafe {
                    (x11.create_image)(
                        dpy,
                        visual,
                        depth as c_uint,
                        ZPIXMAP,
                        0,
                        canvas.as_mut_ptr() as *mut c_char,
                        cw,
                        ch,
                        32,
                        (cw as c_int) * 4,
                    )
                };
                if !img.is_null() {
                    unsafe {
                        (x11.put_image)(dpy, win, gc, img, 0, 0, 0, 0, cw, ch);
                        // XCreateImage does not own `canvas`; free only the XImage struct itself.
                        (x11.free)(img);
                        (x11.flush)(dpy);
                    }
                }
            }

            if fps_t0.elapsed() >= Duration::from_millis(500) {
                let fps = fps_frames as f64 / fps_t0.elapsed().as_secs_f64().max(0.001);
                if let Ok(t) = CString::new(format!(
                    "DarwinKit — {} ({}) · {}x{} · {:.1} FPS · direct simfb",
                    inst.name, inst.model, fw, fh, fps
                )) {
                    unsafe { (x11.store_name)(dpy, win, t.as_ptr()) };
                }
                fps_frames = 0;
                fps_t0 = Instant::now();
            }

            // Wait up to 12ms for a new frame so X11 input events stay snappy even on static screens.
            ring.wait(last_seq, Duration::from_millis(12));
        }

        unsafe {
            (x11.free_gc)(dpy, gc);
            (x11.close_display)(dpy);
        }

        if bench_secs.is_some() {
            bench_gaps_ms.sort_by(|a, b| a.total_cmp(b));
            let pct = |p: f64| -> f64 {
                if bench_gaps_ms.is_empty() {
                    0.0
                } else {
                    let idx = ((bench_gaps_ms.len() - 1) as f64 * p).round() as usize;
                    bench_gaps_ms[idx]
                }
            };
            let elapsed = bench_start.elapsed().as_secs_f64().max(0.001);
            let report = serde_json::json!({
                "viewer": "linux-x11-native",
                "device": inst.name,
                "width": fw,
                "height": fh,
                "elapsed_s": (elapsed * 100.0).round() / 100.0,
                "frames": bench_frames,
                "fps": ((bench_frames as f64 / elapsed) * 100.0).round() / 100.0,
                "p50_ms": (pct(0.50) * 100.0).round() / 100.0,
                "p95_ms": (pct(0.95) * 100.0).round() / 100.0,
                "p99_ms": (pct(0.99) * 100.0).round() / 100.0,
                "max_gap_ms": (bench_gaps_ms.last().copied().unwrap_or(0.0) * 100.0).round() / 100.0,
            });
            println!("{}", serde_json::to_string_pretty(&report)?);
        }

        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;

    #[test]
    fn frm1_header_roundtrips_and_rejects_bad_headers() {
        let hdr = encode_frm1_header(393, 852, 393 * 4, 42, 123_456_789);
        assert_eq!(
            decode_frm1_header(&hdr),
            Some((393, 852, 393 * 4, 42, 123_456_789))
        );
        let mut bad_magic = hdr;
        bad_magic[0] = b'X';
        assert_eq!(decode_frm1_header(&bad_magic), None);
        let bad_stride = encode_frm1_header(393, 852, 100, 1, 0);
        assert_eq!(decode_frm1_header(&bad_stride), None);
        let huge = encode_frm1_header(10_000, 852, 40_000, 1, 0);
        assert_eq!(decode_frm1_header(&huge), None);
    }

    #[test]
    fn ct_eq_checks_exact_match() {
        assert!(ct_eq(b"abcdef0123", b"abcdef0123"));
        assert!(!ct_eq(b"abcdef0123", b"abcdef0124"));
        assert!(!ct_eq(b"short", b"longer"));
    }

    #[test]
    fn aspect_fit_preserves_ratio_and_centers() {
        // 393x852 inside 800x852 -> centered horizontally with width 393
        assert_eq!(aspect_fit_rect(800, 852, 393, 852), (203, 0, 393, 852));
        // 393x852 inside 393x1000 -> centered vertically with height 852
        assert_eq!(aspect_fit_rect(393, 1000, 393, 852), (0, 74, 393, 852));
    }

    #[test]
    fn apply_hid_command_translates_viewer_events_and_edges() {
        let t = std::env::temp_dir().join(format!("x86sim-rawview-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        std::fs::create_dir_all(&t).unwrap();
        let sock = t.join("hid.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        {
            let mut hid = Hid::new(&sock);
            assert!(apply_hid_command(&mut hid, "touch down 0.5 0.99", 393, 852));
            assert!(apply_hid_command(&mut hid, "touch move 0.5 0.5", 393, 852));
            assert!(apply_hid_command(&mut hid, "touch up 0.5 0.5", 393, 852));
            assert!(apply_hid_command(&mut hid, "wheel notch 0.0 2.0 0.5 0.5", 393, 852));
            assert!(apply_hid_command(&mut hid, "key down 40", 393, 852));
            assert!(apply_hid_command(&mut hid, "button home down", 393, 852));
            assert!(apply_hid_command(&mut hid, "softkb", 393, 852));
            assert!(apply_hid_command(&mut hid, "hwkb off", 393, 852));
            assert!(apply_hid_command(&mut hid, "hwkb on", 393, 852));
            assert!(!apply_hid_command(&mut hid, "hwkb bogus", 393, 852));
            assert!(!apply_hid_command(&mut hid, "touch down NaN 0.5", 393, 852));
            assert!(!apply_hid_command(&mut hid, "button bad;cmd down", 393, 852));
        }
        let (conn, _) = listener.accept().unwrap();
        let lines: Vec<String> = BufReader::new(conn).lines().map(|l| l.unwrap()).collect();
        assert_eq!(
            lines,
            vec![
                "touch down 0.50000 0.99000 bottom",
                "touch move 0.50000 0.50000",
                "touch up 0.50000 0.50000",
                "wheel notch 0.000 2.000 0.50000 0.50000",
                "key down 40",
                "button home down",
                "key down 0x1ae 0x0c",
                "key up 0x1ae 0x0c",
                "hwkb disconnect",
                "hwkb connect",
            ]
        );
        let _ = std::fs::remove_dir_all(&t);
    }
}
