//! WSL2 -> native Windows `mtlvk.exe stdio-mux` GPU bridge (Issue #25).
//!
//! On Windows 11 with a hardware Vulkan GPU (NVIDIA/AMD/Intel), WSL2 Linux guests only see CPU
//! `llvmpipe` (or Mesa `dzn` Vulkan 1.2, below metal2vulkan-runtime's Vulkan 1.3 floor).
//! Rather than routing over TCP (which triggers Windows Firewall popups and WSL2 NAT/loopback
//! quirks), this bridge spawns the native Windows `mtlvk.exe stdio-mux` binary directly via WSL2
//! Hyper-V vmbus interop (`DARWINKIT_HOST_MTLVK_EXE=/mnt/<drive>/.../mtlvk.exe`).
//!
//! Wire framing over stdin/stdout (both directions):
//!   `[conn_id: u32 LE][kind: u32 LE][len: u32 LE][payload: len bytes]`
//!   - `kind = 1` (`MUX_OPEN`): open logical VKMTL connection `conn_id` (payload = peer label)
//!   - `kind = 2` (`MUX_DATA`): one complete VKMTL message `[op:u32][size:u32][seq:u64][body]`
//!   - `kind = 3` (`MUX_CLOSE`): close logical connection `conn_id`
//!
//! Because `SCM_RIGHTS` file descriptors cannot cross the VM boundary, this bridge drains any
//! memfd attached to `VKMTL_BUF_NEW` and clears `has_fd = 0`; Windows `mtlvk.exe` returns
//! `caps = 0` in `HELLO` and `copied = 1` in `BUF_NEW` for non-private buffers, activating
//! `metalhostd`'s built-in selective `VKMTL_BUF_WRITE` / `VKMTL_BUF_READ` synchronization.

use crate::conn::{frame_expects_fd, peer_of, RecvBuf};
use crate::proto::BUF_NEW;
use std::collections::HashMap;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const MUX_OPEN: u32 = 1;
const MUX_DATA: u32 = 2;
const MUX_CLOSE: u32 = 3;
const MAX_MUX_FRAME: usize = 256 * 1024 * 1024;
const PIPE_BUF_CAP: usize = 1024 * 1024;
const SOCK_BUF_BYTES: i32 = 4 * 1024 * 1024;
const HOST_TX_QUEUE_CAP: usize = 512;
const CLIENT_TX_QUEUE_CAP: usize = 512;
const BANNER_TIMEOUT_MS: i32 = 15_000;
const TCP_HANDSHAKE_TIMEOUT_MS: u64 = 5_000;
const MAX_BANNER_BYTES: usize = 16 * 1024;
const POOL_MIN_BYTES: usize = 4 * 1024;
const POOL_LARGE_BYTES: usize = 8 * 1024 * 1024;
const POOL_MAX_BYTES: usize = 24 * 1024 * 1024;
const POOL_MAX_SLOTS: usize = 16;
const POOL_MAX_LARGE_SLOTS: usize = 4;

/// Bounded pool of warm `Vec<u8>` allocations (4 KiB..=24 MiB, with at most 4 large >8 MiB slots)
/// so both 1.4-4 MiB sub-frames and full 12.6-22.3 MiB 2x/3x/4K `BUF_WRITE` / `EV_BUF_DATA` frames
/// reuse already-faulted pages instead of triggering `mmap`/`munmap` + TLB-shootdown cycles.
#[derive(Clone, Default)]
struct BufPool(Arc<Mutex<Vec<Vec<u8>>>>);

struct PooledBuf {
    buf: Vec<u8>,
    len: usize,
    pool: Option<BufPool>,
}

impl PooledBuf {
    fn from_vec(buf: Vec<u8>) -> Self {
        let len = buf.len();
        Self { buf, len, pool: None }
    }
}

impl std::ops::Deref for PooledBuf {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl std::ops::DerefMut for PooledBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.buf[..self.len]
    }
}

impl Drop for PooledBuf {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            let buf = std::mem::take(&mut self.buf);
            pool.recycle(buf);
        }
    }
}

impl BufPool {
    /// Returns a buffer slice of length `len`, reusing a warm pooled allocation without re-zeroing
    /// already-initialized pages. Callers MUST overwrite all `len` bytes before reading.
    fn take_sized(&self, len: usize) -> PooledBuf {
        if len < POOL_MIN_BYTES || len > POOL_MAX_BYTES {
            return PooledBuf {
                buf: vec![0u8; len],
                len,
                pool: None,
            };
        }
        let is_large_req = len > POOL_LARGE_BYTES;
        let recycled = self.0.lock().ok().and_then(|mut guard| {
            let best = guard
                .iter()
                .enumerate()
                .filter(|(_, v)| {
                    v.capacity() >= len && (is_large_req || v.capacity() <= POOL_LARGE_BYTES)
                })
                .min_by_key(|(_, v)| v.capacity())
                .map(|(i, _)| i);
            best.map(|idx| guard.swap_remove(idx))
        });
        let mut buf = match recycled {
            Some(v) => v,
            None => {
                return PooledBuf {
                    buf: vec![0u8; len],
                    len,
                    pool: Some(self.clone()),
                };
            }
        };
        if buf.len() < len {
            buf.resize(len, 0);
        }
        PooledBuf {
            buf,
            len,
            pool: Some(self.clone()),
        }
    }

    fn recycle(&self, buf: Vec<u8>) {
        let cap = buf.capacity();
        if cap < POOL_MIN_BYTES || cap > POOL_MAX_BYTES {
            return;
        }
        let is_large = cap > POOL_LARGE_BYTES;
        let evicted = if let Ok(mut guard) = self.0.lock() {
            let large_count = guard.iter().filter(|v| v.capacity() > POOL_LARGE_BYTES).count();
            if is_large && large_count >= POOL_MAX_LARGE_SLOTS {
                if let Some((min_idx, min_cap)) = guard
                    .iter()
                    .enumerate()
                    .filter(|(_, v)| v.capacity() > POOL_LARGE_BYTES)
                    .map(|(i, v)| (i, v.capacity()))
                    .min_by_key(|&(_, c)| c)
                {
                    if cap > min_cap {
                        Some(std::mem::replace(&mut guard[min_idx], buf))
                    } else {
                        Some(buf)
                    }
                } else {
                    Some(buf)
                }
            } else if guard.len() < POOL_MAX_SLOTS {
                guard.push(buf);
                None
            } else if let Some((min_idx, min_cap)) = guard
                .iter()
                .enumerate()
                .filter(|(_, v)| is_large || v.capacity() <= POOL_LARGE_BYTES)
                .map(|(i, v)| (i, v.capacity()))
                .min_by_key(|&(_, c)| c)
            {
                if cap > min_cap {
                    Some(std::mem::replace(&mut guard[min_idx], buf))
                } else {
                    Some(buf)
                }
            } else {
                Some(buf)
            }
        } else {
            Some(buf)
        };
        // Drop any evicted allocation outside the mutex so `munmap` never runs under lock.
        drop(evicted);
    }
}

struct MuxMsg {
    conn_id: u32,
    kind: u32,
    payload: PooledBuf,
}

struct HostBanner {
    name: String,
    kind: String,
    driver: String,
    id: String,
    uuid: String,
    pci: String,
}

/// Ensures the spawned Windows `mtlvk.exe` child is killed and reaped on any early setup error
/// before ownership transfers to the `wsl-mux-rx` thread.
struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn take(mut self) -> Option<Child> {
        self.0.take()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn json_extract_str(line: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = line.find(&needle)? + needle.len();
    let bytes = line.as_bytes();
    let mut raw: Vec<u8> = Vec::new();
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            return Some(String::from_utf8_lossy(&raw).into_owned());
        }
        if b == b'\\' && i + 1 < bytes.len() {
            i += 1;
            match bytes[i] {
                b'"' => raw.push(b'"'),
                b'\\' => raw.push(b'\\'),
                b'/' => raw.push(b'/'),
                b'n' => raw.push(b'\n'),
                b'r' => raw.push(b'\r'),
                b't' => raw.push(b'\t'),
                b'b' => raw.push(0x08),
                b'f' => raw.push(0x0c),
                b'u' if i + 4 < bytes.len() => {
                    if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 5]) {
                        if let Ok(cp) = u16::from_str_radix(hex, 16) {
                            let mut buf = [0u8; 4];
                            if let Some(ch) = char::from_u32(cp as u32) {
                                raw.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                                i += 5;
                                continue;
                            }
                        }
                    }
                    raw.push(b'u');
                }
                other => raw.push(other),
            }
        } else {
            raw.push(b);
        }
        i += 1;
    }
    None
}

fn parse_banner(line: &str) -> Option<HostBanner> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return None;
    }
    Some(HostBanner {
        name: json_extract_str(trimmed, "name")?,
        kind: json_extract_str(trimmed, "type")?,
        driver: json_extract_str(trimmed, "driver").unwrap_or_default(),
        id: json_extract_str(trimmed, "id").unwrap_or_default(),
        uuid: json_extract_str(trimmed, "uuid").unwrap_or_default(),
        pci: json_extract_str(trimmed, "pci").unwrap_or_default(),
    })
}

fn write_mux_msg(w: &mut impl Write, msg: &MuxMsg) -> io::Result<()> {
    if msg.payload.len() > MAX_MUX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("mux frame exceeds limit ({} > {MAX_MUX_FRAME})", msg.payload.len()),
        ));
    }
    let mut hdr = [0u8; 12];
    hdr[0..4].copy_from_slice(&msg.conn_id.to_le_bytes());
    hdr[4..8].copy_from_slice(&msg.kind.to_le_bytes());
    hdr[8..12].copy_from_slice(&(msg.payload.len() as u32).to_le_bytes());
    w.write_all(&hdr)?;
    if !msg.payload.is_empty() {
        w.write_all(&msg.payload)?;
    }
    Ok(())
}

/// Read a single `\n`-terminated GPU banner line from `fd` within a strict monotonic deadline
/// (never resetting the timeout on EINTR or blocking forever on a partial line without `\n`,
/// darwinkit#30). Reads 1 byte at a time until `\n` so no bytes past the banner are consumed.
fn read_banner_line_timeout(fd: i32, timeout_ms: i32) -> Result<String, &'static str> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms.max(1) as u64);
    let mut buf = Vec::with_capacity(256);
    loop {
        let now = std::time::Instant::now();
        if now >= deadline {
            return Err("timeout");
        }
        let rem_ms = deadline.duration_since(now).as_millis().min(i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: valid single-element pollfd struct.
        let r = unsafe { libc::poll(&mut pfd, 1, rem_ms.max(1)) };
        if r < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err("poll");
        }
        if r == 0 {
            return Err("timeout");
        }
        let mut b = 0u8;
        // SAFETY: reading 1 byte into stack variable from valid readable fd.
        let n = unsafe { libc::read(fd, (&mut b as *mut u8).cast(), 1) };
        if n < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err("read");
        }
        if n == 0 {
            return Err("eof");
        }
        buf.push(b);
        if b == b'\n' {
            return Ok(String::from_utf8_lossy(&buf).into_owned());
        }
        if buf.len() >= MAX_BANNER_BYTES {
            return Err("oversized");
        }
    }
}

/// Builds a `WSLENV` value that forwards Linux-side `MTLVK_*` overrides into `mtlvk.exe`
/// across WSL2 interop while preserving any existing `WSLENV` entries.
fn build_wslenv() -> String {
    let mut entries: Vec<String> = std::env::var("WSLENV")
        .unwrap_or_default()
        .split(':')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    for (k, _) in std::env::vars() {
        if k.starts_with("MTLVK_")
            && !entries
                .iter()
                .any(|e| e == &k || e.starts_with(&format!("{k}/")))
        {
            entries.push(k);
        }
    }
    entries.join(":")
}

/// Attempts to serve `sock_path` by bridging VKMTL requests to the Windows host `mtlvk.exe stdio-mux`
/// over WSL2 Hyper-V vmbus interop.
///
/// Returns `Ok(false)` when bridging is disabled, `MTLVK_DEVICE_ID=cpu` is requested, or the host
/// binary is unavailable / times out / reports a CPU-only adapter — allowing seamless fallback to
/// local Linux Lavapipe. Only returns `Ok(true)` if the bridge ran until shutdown.
pub fn try_serve(sock_path: &str) -> Result<bool, String> {
    let Ok(host_exe) = std::env::var("DARWINKIT_HOST_MTLVK_EXE") else {
        return Ok(false);
    };
    let host_exe = host_exe.trim();
    if host_exe.is_empty() || host_exe == "0" {
        return Ok(false);
    }
    let want = crate::gpus::want();
    if want == "cpu" {
        eprintln!("mtlvk: MTLVK_DEVICE_ID=cpu requested; bypassing Windows host GPU bridge");
        return Ok(false);
    }
    if !Path::new(host_exe).exists() {
        eprintln!("mtlvk: DARWINKIT_HOST_MTLVK_EXE not found at {host_exe}; falling back to local Linux Vulkan");
        return Ok(false);
    }

    eprintln!("mtlvk: probing Windows host GPU bridge via {host_exe} stdio-mux");
    let mut cmd = Command::new(host_exe);
    cmd.arg("stdio-mux")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let wslenv = build_wslenv();
    if !wslenv.is_empty() {
        cmd.env("WSLENV", wslenv);
    }
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("mtlvk: failed to spawn Windows host bridge ({host_exe}): {e}; falling back to local Linux Vulkan");
            return Ok(false);
        }
    };
    let mut child_guard = ChildGuard(Some(child));

    let Some(child_stdin) = child_guard.0.as_mut().and_then(|c| c.stdin.take()) else {
        return Ok(false);
    };
    let Some(child_stdout) = child_guard.0.as_mut().and_then(|c| c.stdout.take()) else {
        return Ok(false);
    };

    let banner_line = match read_banner_line_timeout(child_stdout.as_raw_fd(), BANNER_TIMEOUT_MS) {
        Ok(l) => l,
        Err("timeout") => {
            eprintln!("mtlvk: Windows host bridge timed out waiting for GPU banner ({BANNER_TIMEOUT_MS}ms); falling back to local Linux Vulkan");
            return Ok(false);
        }
        Err(why) => {
            eprintln!("mtlvk: Windows host bridge failed before GPU banner ({why}); falling back to local Linux Vulkan");
            return Ok(false);
        }
    };
    let stdout_reader = BufReader::with_capacity(PIPE_BUF_CAP, child_stdout);
    let Some(banner) = parse_banner(&banner_line) else {
        eprintln!(
            "mtlvk: invalid GPU banner from Windows host bridge ({}); falling back to local Linux Vulkan",
            banner_line.trim()
        );
        return Ok(false);
    };
    if banner.kind == "cpu" {
        eprintln!(
            "mtlvk: Windows host bridge reported CPU adapter ({}); falling back to local Linux Lavapipe",
            banner.name
        );
        return Ok(false);
    }

    eprintln!(
        "mtlvk: Windows host hardware GPU bridge active: {} ({}, {}, {})",
        banner.name, banner.kind, banner.driver, banner.pci
    );
    serve_bridge_io(sock_path, banner, stdout_reader, child_stdin, child_guard.take())
}

fn tune_sock_buffers(fd: i32) {
    let sz = SOCK_BUF_BYTES;
    unsafe {
        let _ = libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&sz as *const i32).cast(),
            std::mem::size_of::<i32>() as libc::socklen_t,
        );
        let _ = libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&sz as *const i32).cast(),
            std::mem::size_of::<i32>() as libc::socklen_t,
        );
    }
}

fn collect_local_ipv4_candidates_once() -> (Vec<Ipv4Addr>, Vec<Ipv4Addr>) {
    let mut eth0 = Vec::new();
    let mut other_priv = Vec::new();
    let mut addrs: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs allocates a linked list freed by freeifaddrs below.
    if unsafe { libc::getifaddrs(&mut addrs) } == 0 && !addrs.is_null() {
        let mut cur = addrs;
        while !cur.is_null() {
            let ifa = unsafe { &*cur };
            if !ifa.ifa_addr.is_null() && (ifa.ifa_flags & libc::IFF_UP as u32) != 0 {
                let sa = unsafe { &*ifa.ifa_addr };
                if sa.sa_family as i32 == libc::AF_INET {
                    let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                    let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                    if !ip.is_loopback() && (ip.is_private() || ip.is_link_local()) {
                        let name = if ifa.ifa_name.is_null() {
                            ""
                        } else {
                            unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }
                                .to_str()
                                .unwrap_or("")
                        };
                        if name == "eth0" {
                            if !eth0.contains(&ip) {
                                eth0.push(ip);
                            }
                        } else if !other_priv.contains(&ip) {
                            other_priv.push(ip);
                        }
                    }
                }
            }
            cur = ifa.ifa_next;
        }
        unsafe { libc::freeifaddrs(addrs) };
    }
    (eth0, other_priv)
}

fn collect_local_ipv4_candidates() -> Vec<Ipv4Addr> {
    // On a cold WSL2 VM boot, Hyper-V HNS / `hv_netvsc` frequently takes 1.0–2.5 s to assign
    // `eth0`'s 172.x IPv4 address. Poll up to 3,000 ms (exiting on the first 50 ms tick once
    // `eth0` is up — zero overhead on warm boots) so the offer carries `eth0` instead of forcing
    // Windows onto 127.0.0.1 (`wslrelay`), which can stall under >3 MB bursts.
    let wait_deadline = Instant::now() + Duration::from_millis(3_000);
    let (mut eth0, mut other_priv) = collect_local_ipv4_candidates_once();
    while eth0.is_empty() && Instant::now() < wait_deadline {
        std::thread::sleep(Duration::from_millis(50));
        let (e, o) = collect_local_ipv4_candidates_once();
        eth0 = e;
        other_priv = o;
    }
    eth0.truncate(7);
    let mut out = Vec::new();
    out.extend(eth0);
    let lo = Ipv4Addr::LOCALHOST;
    if !out.contains(&lo) {
        out.push(lo);
    }
    for ip in other_priv {
        if out.len() >= 8 {
            break;
        }
        if !out.contains(&ip) {
            out.push(ip);
        }
    }
    out.truncate(8);
    out
}

fn read_random_token() -> io::Result<[u8; 32]> {
    let mut tok = [0u8; 32];
    let mut f = std::fs::File::open("/dev/urandom")?;
    f.read_exact(&mut tok)?;
    Ok(tok)
}

fn hex_encode_32(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn constant_time_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    std::hint::black_box(diff) == 0
}

fn wait_stdio_fallback_line() -> Result<(), String> {
    read_banner_line_timeout(0, 5_000)
        .map(|_| ())
        .map_err(|why| format!("failed reading host stdio fallback ack on stdin ({why})"))
}

fn try_upgrade_stdio_to_tcp() -> Result<Option<TcpStream>, String> {
    if std::env::var("DARWINKIT_BRIDGE_TRANSPORT")
        .map(|v| v.trim().eq_ignore_ascii_case("stdio"))
        .unwrap_or(false)
    {
        io::stdout()
            .write_all(b"{\"tcp_port\":0,\"ips\":[],\"token\":\"\"}\n")
            .and_then(|_| io::stdout().flush())
            .map_err(|e| format!("write stdio transport decline: {e}"))?;
        wait_stdio_fallback_line()?;
        return Ok(None);
    }

    let listener = match TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("mtlvk: stdio-bridge: TCP bind failed ({e}); staying on stdio");
            io::stdout()
                .write_all(b"{\"tcp_port\":0,\"ips\":[],\"token\":\"\"}\n")
                .and_then(|_| io::stdout().flush())
                .map_err(|e| format!("write stdio transport decline: {e}"))?;
            wait_stdio_fallback_line()?;
            return Ok(None);
        }
    };
    let port = match listener.local_addr() {
        Ok(a) if a.port() >= 1024 => a.port(),
        _ => {
            drop(listener);
            io::stdout()
                .write_all(b"{\"tcp_port\":0,\"ips\":[],\"token\":\"\"}\n")
                .and_then(|_| io::stdout().flush())
                .map_err(|e| format!("write stdio transport decline: {e}"))?;
            wait_stdio_fallback_line()?;
            return Ok(None);
        }
    };
    let token = match read_random_token() {
        Ok(t) => t,
        Err(e) => {
            drop(listener);
            eprintln!("mtlvk: stdio-bridge: urandom failed ({e}); staying on stdio");
            io::stdout()
                .write_all(b"{\"tcp_port\":0,\"ips\":[],\"token\":\"\"}\n")
                .and_then(|_| io::stdout().flush())
                .map_err(|e| format!("write stdio transport decline: {e}"))?;
            wait_stdio_fallback_line()?;
            return Ok(None);
        }
    };
    let _ = listener.set_nonblocking(true);
    let ips = collect_local_ipv4_candidates();
    let ips_json: Vec<String> = ips.iter().map(|ip| format!("\"{ip}\"")).collect();
    let offer = format!(
        "{{\"tcp_port\":{port},\"ips\":[{}],\"token\":\"{}\"}}\n",
        ips_json.join(","),
        hex_encode_32(&token)
    );
    io::stdout()
        .write_all(offer.as_bytes())
        .and_then(|_| io::stdout().flush())
        .map_err(|e| format!("write TCP upgrade offer: {e}"))?;

    let deadline = Instant::now() + Duration::from_millis(TCP_HANDSHAKE_TIMEOUT_MS);
    let lfd = listener.as_raw_fd();
    let mut rejected = 0u32;
    while Instant::now() < deadline && rejected < 8 {
        let rem_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(i32::MAX as u128) as i32;
        let mut pfds = [
            libc::pollfd {
                fd: lfd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: 0,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: valid 2-element pollfd array.
        let r = unsafe { libc::poll(pfds.as_mut_ptr(), 2, rem_ms.max(1)) };
        if r < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if r == 0 {
            break;
        }
        if (pfds[0].revents & libc::POLLIN) != 0 {
            match listener.accept() {
                Ok((mut stream, peer)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_nodelay(true);
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
                    let mut got = [0u8; 32];
                    if stream.read_exact(&mut got).is_ok() && constant_time_eq_32(&got, &token) {
                        if stream.write_all(b"OK").is_ok() && stream.flush().is_ok() {
                            drop(listener);
                            let _ = stream.set_read_timeout(None);
                            let _ = stream.set_write_timeout(None);
                            tune_sock_buffers(stream.as_raw_fd());
                            eprintln!(
                                "mtlvk: stdio-bridge: upgraded data plane to direct hv_netvsc TCP (peer {peer}, port {port})"
                            );
                            return Ok(Some(stream));
                        }
                    } else {
                        rejected += 1;
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                            | io::ErrorKind::ConnectionAborted
                    ) => {}
                Err(_) => break,
            }
        }
        if (pfds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            // Host declined TCP and sent fallback decision line on stdin; close listener immediately
            // and drain through '\n' so binary mux framing starts byte-aligned on stdin.
            drop(listener);
            wait_stdio_fallback_line()?;
            eprintln!("mtlvk: stdio-bridge: host requested stdio transport fallback");
            return Ok(None);
        }
    }
    // Close listener BEFORE waiting for the host's fallback decision line so any late TCP connect
    // receives immediate ECONNREFUSED/RST and Windows sends its fallback line cleanly.
    drop(listener);
    wait_stdio_fallback_line()?;
    eprintln!("mtlvk: stdio-bridge: TCP upgrade closed; synchronized fallback to stdio");
    Ok(None)
}

/// Serves `sock_path` over `stdin` (from Windows host `mtlvk.exe wsl-serve`) and `stdout`
/// (to Windows host `mtlvk.exe wsl-serve`), upgrading the bulk data plane to a token-authenticated
/// direct `hv_netvsc` TCP socket whenever reachable (bypassing WSL2's `Relay` pipe bottleneck).
pub fn serve_stdio_bridge(sock_path: &str) -> Result<(), String> {
    let banner_line = read_banner_line_timeout(0, BANNER_TIMEOUT_MS).map_err(|why| {
        format!("failed reading GPU banner on stdin within {BANNER_TIMEOUT_MS}ms ({why})")
    })?;
    let banner = parse_banner(&banner_line)
        .ok_or_else(|| format!("invalid GPU banner on stdin: {}", banner_line.trim()))?;
    if let Some(tcp) = try_upgrade_stdio_to_tcp()? {
        let tcp_w = tcp
            .try_clone()
            .map_err(|e| format!("clone upgraded hv_netvsc TCP socket: {e}"))?;
        eprintln!(
            "mtlvk: Windows host hardware GPU bridge (hv_netvsc TCP) active: {} ({}, {}, {})",
            banner.name, banner.kind, banner.driver, banner.pci
        );
        let tcp_reader = BufReader::with_capacity(PIPE_BUF_CAP, tcp);
        let _ = serve_bridge_io(sock_path, banner, tcp_reader, tcp_w, None)?;
        return Ok(());
    }
    let stdin_reader = BufReader::with_capacity(PIPE_BUF_CAP, io::stdin());
    eprintln!(
        "mtlvk: Windows host hardware GPU bridge (stdio-bridge) active: {} ({}, {}, {})",
        banner.name, banner.kind, banner.driver, banner.pci
    );
    let _ = serve_bridge_io(sock_path, banner, stdin_reader, io::stdout(), None)?;
    Ok(())
}

fn serve_bridge_io<R: Read + Send + 'static, W: Write + Send + 'static>(
    sock_path: &str,
    banner: HostBanner,
    mut host_reader: BufReader<R>,
    host_writer: W,
    mut child: Option<Child>,
) -> Result<bool, String> {
    let _ = std::fs::remove_file(sock_path);
    if let Some(dir) = Path::new(sock_path).parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let listener = UnixListener::bind(sock_path)
        .map_err(|e| format!("bind {sock_path}: {e}"))?;
    let pid_path = Path::new(sock_path).with_extension("pid");
    let _ = std::fs::write(&pid_path, format!("{}\n", std::process::id()));
    crate::gpus::record_raw(
        sock_path,
        &banner.id,
        &banner.uuid,
        &banner.pci,
        &banner.name,
        &banner.kind,
        &banner.driver,
    );
    eprintln!("mtlvk: listening on {sock_path} (proxying to Windows host {})", banner.name);
    crate::bufstate::init(sock_path, &banner.name);
    crate::start_idle_exit(
        sock_path.to_string(),
        true,
        #[cfg(feature = "surface-diag")]
        None,
    );

    let (to_host_tx, to_host_rx) = mpsc::sync_channel::<MuxMsg>(HOST_TX_QUEUE_CAP);
    // Per-connection bounded sender so `wsl-mux-rx` never blocks on a stalled UnixStream client.
    let conns: Arc<Mutex<HashMap<u32, mpsc::SyncSender<PooledBuf>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let tx_pool = BufPool::default();
    let rx_pool = BufPool::default();

    let stats_on = std::env::var("MTLVK_BRIDGE_STATS").as_deref() == Ok("1");
    let tx_bytes_stat = Arc::new(AtomicU64::new(0));
    let rx_bytes_stat = Arc::new(AtomicU64::new(0));
    let tx_msgs_stat = Arc::new(AtomicU64::new(0));
    let rx_msgs_stat = Arc::new(AtomicU64::new(0));
    if stats_on {
        let tb = tx_bytes_stat.clone();
        let rb = rx_bytes_stat.clone();
        let tm = tx_msgs_stat.clone();
        let rm = rx_msgs_stat.clone();
        let _ = std::thread::Builder::new()
            .name("wsl-bridge-stats".into())
            .spawn(move || loop {
                std::thread::sleep(Duration::from_secs(5));
                let tx_b = tb.swap(0, Ordering::Relaxed);
                let rx_b = rb.swap(0, Ordering::Relaxed);
                let tx_m = tm.swap(0, Ordering::Relaxed);
                let rx_m = rm.swap(0, Ordering::Relaxed);
                if tx_m > 0 || rx_m > 0 {
                    eprintln!(
                        "mtlvk: bridge stats (5s): tx {:.1} MB/s ({} msgs) | rx {:.1} MB/s ({} msgs)",
                        tx_b as f64 / (5.0 * 1024.0 * 1024.0),
                        tx_m,
                        rx_b as f64 / (5.0 * 1024.0 * 1024.0),
                        rx_m
                    );
                }
            });
    }

    // Host writer thread: coalesces bursts in a 1 MiB BufWriter before flushing across transport.
    let tx_bytes_w = tx_bytes_stat.clone();
    let tx_msgs_w = tx_msgs_stat.clone();
    std::thread::Builder::new()
        .name("wsl-mux-tx".into())
        .spawn(move || {
            let mut w = BufWriter::with_capacity(PIPE_BUF_CAP, host_writer);
            while let Ok(first) = to_host_rx.recv() {
                if stats_on {
                    tx_bytes_w.fetch_add((12 + first.payload.len()) as u64, Ordering::Relaxed);
                    tx_msgs_w.fetch_add(1, Ordering::Relaxed);
                }
                if write_mux_msg(&mut w, &first).is_err() {
                    break;
                }
                let mut batched = 0usize;
                while batched < 64 {
                    match to_host_rx.try_recv() {
                        Ok(msg) => {
                            if stats_on {
                                tx_bytes_w.fetch_add((12 + msg.payload.len()) as u64, Ordering::Relaxed);
                                tx_msgs_w.fetch_add(1, Ordering::Relaxed);
                            }
                            if write_mux_msg(&mut w, &msg).is_err() {
                                return;
                            }
                            batched += 1;
                        }
                        Err(_) => break,
                    }
                }
                if w.flush().is_err() {
                    break;
                }
            }
            let _ = w.flush();
        })
        .map_err(|e| format!("spawn wsl-mux-tx: {e}"))?;

    // Host reader thread: routes VKMTL replies and async EV_CB_DONE events back to per-client writers.
    let conns_rx = conns.clone();
    let rx_bytes_r = rx_bytes_stat.clone();
    let rx_msgs_r = rx_msgs_stat.clone();
    let sock_cleanup = sock_path.to_string();
    let sock_meta = std::fs::metadata(&sock_cleanup).ok().map(|m| {
        use std::os::unix::fs::MetadataExt;
        (m.dev(), m.ino())
    });
    let cleanup_and_exit = move |child: &mut Option<Child>, code: i32| -> ! {
        let same_sock = sock_meta.is_some_and(|want| {
            std::fs::metadata(&sock_cleanup).ok().is_some_and(|m| {
                use std::os::unix::fs::MetadataExt;
                (m.dev(), m.ino()) == want
            })
        });
        if same_sock {
            let _ = std::fs::remove_file(&sock_cleanup);
            let _ = std::fs::remove_file(Path::new(&sock_cleanup).with_extension("pid"));
            let _ = std::fs::remove_file(Path::new(&sock_cleanup).with_extension("gpu"));
            let _ = std::fs::remove_file(format!("{sock_cleanup}.state"));
        }
        if let Some(c) = child.as_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
        std::process::exit(code);
    };
    let rx_pool_r = rx_pool.clone();
    let rx_spawn = std::thread::Builder::new()
        .name("wsl-mux-rx".into())
        .spawn(move || {
            let mut hdr = [0u8; 12];
            loop {
                if let Err(e) = host_reader.read_exact(&mut hdr) {
                    eprintln!("mtlvk: Windows host bridge stream closed ({e}); shutting down bridge");
                    let code = if child.is_some() { 1 } else { 0 };
                    cleanup_and_exit(&mut child, code);
                }
                let conn_id = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
                let kind = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
                let len = u32::from_le_bytes(hdr[8..12].try_into().unwrap()) as usize;
                if len > MAX_MUX_FRAME {
                    eprintln!("mtlvk: Windows host bridge oversized frame {len}; exiting");
                    cleanup_and_exit(&mut child, 1);
                }
                let mut payload = rx_pool_r.take_sized(len);
                if len > 0 && host_reader.read_exact(&mut payload).is_err() {
                    eprintln!("mtlvk: Windows host bridge truncated frame; exiting");
                    cleanup_and_exit(&mut child, 1);
                }
                if stats_on {
                    rx_bytes_r.fetch_add((12 + len) as u64, Ordering::Relaxed);
                    rx_msgs_r.fetch_add(1, Ordering::Relaxed);
                }
                match kind {
                    MUX_DATA => {
                        let sender_opt = conns_rx.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&conn_id).cloned();
                        if let Some(tx) = sender_opt {
                            match tx.try_send(payload) {
                                Ok(()) => {}
                                Err(mpsc::TrySendError::Full(_)) => {
                                    eprintln!("mtlvk: wconn{conn_id}: client stalled (reply queue full); disconnecting");
                                    conns_rx.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&conn_id);
                                }
                                Err(mpsc::TrySendError::Disconnected(_)) => {
                                    conns_rx.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&conn_id);
                                }
                            }
                        }
                    }
                    MUX_CLOSE => {
                        conns_rx.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&conn_id);
                    }
                    _ => {}
                }
            }
        });
    if let Err(e) = rx_spawn {
        return Err(format!("spawn wsl-mux-rx: {e}"));
    }

    let next_id = AtomicU32::new(1);
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                tune_sock_buffers(stream.as_raw_fd());
                let conn_id = next_id.fetch_add(1, Ordering::Relaxed);
                let mut write_stream = match stream.try_clone() {
                    Ok(w) => w,
                    Err(e) => {
                        eprintln!("mtlvk: wconn{conn_id}: clone stream: {e}");
                        continue;
                    }
                };
                let (c_out_tx, c_out_rx) = mpsc::sync_channel::<PooledBuf>(CLIENT_TX_QUEUE_CAP);
                let conns_w = conns.clone();
                if let Err(e) = std::thread::Builder::new()
                    .name(format!("wout{conn_id}"))
                    .spawn(move || {
                        while let Ok(frame) = c_out_rx.recv() {
                            if write_stream.write_all(&frame).is_err() {
                                break;
                            }
                        }
                        let _ = write_stream.shutdown(Shutdown::Both);
                        conns_w.lock().unwrap().remove(&conn_id);
                    })
                {
                    eprintln!("mtlvk: wconn{conn_id}: spawn writer: {e}");
                    continue;
                }
                conns.lock().unwrap().insert(conn_id, c_out_tx);
                let guard = crate::ConnGuard::new();
                let tx = to_host_tx.clone();
                let conns_c = conns.clone();
                let tx_pool_c = tx_pool.clone();
                if let Err(e) = std::thread::Builder::new()
                    .name(format!("wconn{conn_id}"))
                    .spawn(move || {
                        let _g = guard;
                        let fd = stream.as_raw_fd();
                        let peer = peer_of(fd);
                        let _ = tx.send(MuxMsg {
                            conn_id,
                            kind: MUX_OPEN,
                            payload: PooledBuf::from_vec(peer.into_bytes()),
                        });
                        let mut rx = RecvBuf::new(fd);
                        loop {
                            let (hdr, hdr_start) = match rx.recv_header() {
                                Ok(h) => h,
                                Err(_) => break,
                            };
                            let op = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
                            let size = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
                            if size > MAX_MUX_FRAME - 16 {
                                eprintln!("mtlvk: wconn{conn_id}: oversized VKMTL frame {size}");
                                break;
                            }
                            let mut frame = tx_pool_c.take_sized(16 + size);
                            frame[..16].copy_from_slice(&hdr);
                            if size > 0 && rx.read_exact(&mut frame[16..]).is_err() {
                                break;
                            }
                            // Drain and immediately close any SCM_RIGHTS memfd sent with BUF_NEW / TEX_BIND_SURFACE.
                            let _passed = rx.take_fd_for_frame(
                                hdr_start,
                                frame_expects_fd(op, &frame[16..]),
                            );
                            // Clear has_fd in BUF_NEW so Windows host allocates a copied buffer cleanly.
                            if op == BUF_NEW && frame.len() >= 16 + 36 {
                                frame[16 + 32..16 + 36].copy_from_slice(&0u32.to_le_bytes());
                            }
                            if tx
                                .send(MuxMsg {
                                    conn_id,
                                    kind: MUX_DATA,
                                    payload: frame,
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                        conns_c.lock().unwrap().remove(&conn_id);
                        let _ = tx.send(MuxMsg {
                            conn_id,
                            kind: MUX_CLOSE,
                            payload: PooledBuf::from_vec(Vec::new()),
                        });
                    })
                {
                    eprintln!("mtlvk: wconn{conn_id}: spawn reader: {e}");
                    conns.lock().unwrap().remove(&conn_id);
                }
            }
            Err(e) => eprintln!("mtlvk: accept: {e}"),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_host_gpu_banner_json_including_utf8_and_unicode_escapes() {
        let line = "{\"name\":\"NVIDIA GeForce RTX\\u2122 2050®\",\"type\":\"discrete\",\"driver\":\"NVIDIA 596.21\",\"id\":\"abc,10de:25ad\",\"uuid\":\"abc\",\"pci\":\"10de:25ad\",\"registry_id\":123}";
        let b = parse_banner(line).expect("banner");
        assert_eq!(b.name, "NVIDIA GeForce RTX\u{2122} 2050®");
        assert_eq!(b.kind, "discrete");
        assert_eq!(b.driver, "NVIDIA 596.21");
        assert_eq!(b.id, "abc,10de:25ad");
        assert_eq!(b.uuid, "abc");
        assert_eq!(b.pci, "10de:25ad");
    }

    #[test]
    fn tcp_token_hex_and_constant_time_compare() {
        let a = [0x5au8; 32];
        let mut b = a;
        assert!(constant_time_eq_32(&a, &b));
        b[31] ^= 1;
        assert!(!constant_time_eq_32(&a, &b));
        let h = hex_encode_32(&a);
        assert_eq!(h.len(), 64);
        assert!(h.bytes().all(|c| c == b'5' || c == b'a'));
        let ips = collect_local_ipv4_candidates();
        assert!(ips.contains(&Ipv4Addr::LOCALHOST));
        assert!(ips.len() <= 8);
    }

    #[test]
    fn buf_pool_reuses_large_allocations_and_respects_bounds() {
        let pool = BufPool::default();
        // Below threshold: not pooled.
        let small = pool.take_sized(128);
        assert_eq!(small.len(), 128);
        drop(small);
        assert_eq!(pool.0.lock().unwrap().len(), 0);

        // Large buffer: pooled and reused by pointer.
        let b1 = pool.take_sized(64 * 1024);
        let ptr1 = b1.as_ptr();
        drop(b1);
        assert_eq!(pool.0.lock().unwrap().len(), 1);

        let b2 = pool.take_sized(64 * 1024);
        assert_eq!(b2.as_ptr(), ptr1);
        assert_eq!(b2.len(), 64 * 1024);
        drop(b2);

        // Full 2x/3x display frame (>8 MiB, <=24 MiB): pooled, reused, and capped at POOL_MAX_LARGE_SLOTS.
        let frame_sz = 12 * 1024 * 1024;
        let f1 = pool.take_sized(frame_sz);
        let fptr = f1.as_ptr();
        drop(f1);
        let f2 = pool.take_sized(frame_sz);
        assert_eq!(f2.as_ptr(), fptr);
        drop(f2);

        let held: Vec<PooledBuf> = (0..(POOL_MAX_LARGE_SLOTS + 2))
            .map(|_| pool.take_sized(frame_sz))
            .collect();
        drop(held);
        let large_kept = pool
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v.capacity() > POOL_LARGE_BYTES)
            .count();
        assert_eq!(large_kept, POOL_MAX_LARGE_SLOTS);

        // Small requests must not steal >8 MiB large frame slots.
        let small_req = pool.take_sized(4096);
        assert!(small_req.buf.capacity() <= POOL_LARGE_BYTES);
        drop(small_req);
    }
}
