//! Persistent host-side `AF_UNIX` control daemon (`simctld`) eliminating per-command cold-spawn
//! overhead for `x86sim ctl` / `ui` / `screenshot` / `status` / `openurl` operations (Wave P / E8).
//!
//! Security & Reliability:
//! - Socket lives strictly inside the private `0o700` runtime dir (`rundir::run_dir()`) with
//!   `0o600` permissions and `sun_path <= 103` bytes (never inside guest-writable `/tmp`).
//! - Every accepted peer is verified via `SO_PEERCRED` (`uid == geteuid()`).
//! - Every accepted stream enforces read/write timeouts and a strict 1 MiB line cap.
//! - Connections are dispatched concurrently (up to `MAX_CLIENTS`) so slow `install`/`launch`
//!   operations never head-of-line block fast `ping`/`status`/`screenshot`/`ui` calls.
//! - Clients reuse a single persistent keep-alive `UnixStream` across multiple JSON-RPC calls.
use anyhow::{bail, Context, Result};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Maximum line-delimited JSON-RPC request size accepted by the server (1 MiB).
pub const MAX_LINE_BYTES: usize = 1024 * 1024;
/// Maximum line-delimited JSON-RPC response size accepted by clients (16 MiB — accommodates
/// full 3x Retina PNG screenshots base64-encoded in JSON responses; HIGH-3).
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum concurrent connected clients served simultaneously.
pub const MAX_CLIENTS: usize = 64;
/// Default socket I/O timeout per request.
pub const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(30);

thread_local! {
    /// Re-entrancy guard preventing `device_handler`'s in-process calls (`devctl::run`,
    /// `simctl::request`) from recursing back into `simctld::try_call` on the same thread.
    static IN_SIMCTLD_HANDLER: Cell<bool> = const { Cell::new(false) };
}

struct HandlerScopeGuard(bool);
impl HandlerScopeGuard {
    fn enter() -> Self {
        let prev = IN_SIMCTLD_HANDLER.with(|c| {
            let p = c.get();
            c.set(true);
            p
        });
        Self(prev)
    }
}
impl Drop for HandlerScopeGuard {
    fn drop(&mut self) {
        IN_SIMCTLD_HANDLER.with(|c| c.set(self.0));
    }
}

/// Line-delimited JSON-RPC request over `simctld.sock`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub id: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

/// Line-delimited JSON-RPC response over `simctld.sock`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub id: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub latency_us: u64,
}

impl Response {
    pub fn ok(id: impl Into<String>, result: Value, latency_us: u64) -> Self {
        Self { id: id.into(), ok: true, result: Some(result), error: None, latency_us }
    }

    pub fn err(id: impl Into<String>, error: impl Into<String>, latency_us: u64) -> Self {
        Self { id: id.into(), ok: false, result: None, error: Some(error.into()), latency_us }
    }
}

/// Computes a collision-free, private `0o700` host-side socket path for `dev` inside
/// `rundir::run_dir()`. Appends an 8-hex-char SHA-256 hash of `realpath(dev)` so devices sharing
/// a basename across worktrees/UUID prefixes never collide while staying well under `sun_path <= 103`.
pub fn socket_path_for(dev: &Path) -> PathBuf {
    let canon = crate::devlife::realpath(dev);
    let raw = canon.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "a64".into());
    let tag: String = raw
        .strip_prefix("device-")
        .unwrap_or(&raw)
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(14)
        .collect();
    let tag = if tag.is_empty() { "a64".to_string() } else { tag };
    let digest = Sha256::digest(canon.as_os_str().as_bytes());
    let suffix = crate::hex(&digest[..4]);
    crate::rundir::run_dir().join(format!("x86sim-ctld-{tag}-{suffix}.sock"))
}

/// Verifies that the connected `UnixStream` peer has the exact same effective UID as this daemon.
#[cfg(target_os = "linux")]
pub fn verify_peer_same_uid(stream: &UnixStream) -> Result<u32> {
    let mut cred = libc::ucred { pid: 0, uid: u32::MAX, gid: u32::MAX };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: valid open socket fd and properly sized output ucred struct.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("SO_PEERCRED failed");
    }
    // SAFETY: geteuid has no preconditions.
    let my_uid = unsafe { libc::geteuid() };
    anyhow::ensure!(cred.uid == my_uid, "rejecting simctld peer uid {} != daemon uid {my_uid}", cred.uid);
    Ok(cred.pid.max(0) as u32)
}

#[cfg(not(target_os = "linux"))]
pub fn verify_peer_same_uid(stream: &UnixStream) -> Result<u32> {
    let mut euid: libc::uid_t = u32::MAX;
    let mut egid: libc::gid_t = u32::MAX;
    // SAFETY: valid open socket fd and output uid/gid pointers.
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("getpeereid failed");
    }
    // SAFETY: geteuid has no preconditions.
    let my_uid = unsafe { libc::geteuid() };
    anyhow::ensure!(euid == my_uid, "rejecting simctld peer uid {euid} != daemon uid {my_uid}");
    Ok(0)
}

/// Request handler callback invoked concurrently by `SimctldServer`.
pub type HandlerFn = Arc<dyn Fn(Request) -> Result<Value> + Send + Sync + 'static>;

struct ActiveClientGuard(Arc<AtomicUsize>);
impl Drop for ActiveClientGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Persistent `AF_UNIX` control daemon server.
pub struct SimctldServer {
    sock_path: PathBuf,
    listener: UnixListener,
    handler: HandlerFn,
    io_timeout: Duration,
    idle_ttl: Option<Duration>,
}

/// Running handle to a background `SimctldServer`. Dropping or calling `stop()` unlinks the socket
/// and joins the accept thread cleanly.
pub struct SimctldHandle {
    sock_path: PathBuf,
    stop: Arc<AtomicBool>,
    served: Arc<AtomicU64>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl SimctldHandle {
    pub fn socket_path(&self) -> &Path {
        &self.sock_path
    }

    pub fn served_count(&self) -> u64 {
        self.served.load(Ordering::Relaxed)
    }

    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
        let _ = std::fs::remove_file(&self.sock_path);
    }
}

impl Drop for SimctldHandle {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

impl SimctldServer {
    pub fn bind(sock_path: &Path, handler: HandlerFn) -> Result<Self> {
        let raw_len = sock_path.as_os_str().as_bytes().len();
        anyhow::ensure!(raw_len > 0 && raw_len <= 103, "simctld socket path exceeds 103-byte sun_path limit ({raw_len} bytes): {}", sock_path.display());
        if let Some(parent) = sock_path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(parent);
            }
        }
        let _ = std::fs::remove_file(sock_path);
        let listener = UnixListener::bind(sock_path).with_context(|| format!("binding simctld socket {}", sock_path.display()))?;
        std::fs::set_permissions(sock_path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("chmod 0600 {}", sock_path.display()))?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            sock_path: sock_path.to_path_buf(),
            listener,
            handler,
            io_timeout: DEFAULT_IO_TIMEOUT,
            idle_ttl: None,
        })
    }

    pub fn with_io_timeout(mut self, timeout: Duration) -> Self {
        self.io_timeout = timeout;
        self
    }

    pub fn with_idle_ttl(mut self, ttl: Duration) -> Self {
        self.idle_ttl = Some(ttl);
        self
    }

    /// Starts the accept loop on a dedicated thread and returns a RAII `SimctldHandle`.
    pub fn spawn(self) -> SimctldHandle {
        let sock_path = self.sock_path.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let served = Arc::new(AtomicU64::new(0));
        let stop_bg = stop.clone();
        let served_bg = served.clone();
        let thread = std::thread::spawn(move || {
            self.run_loop(stop_bg, served_bg);
        });
        SimctldHandle { sock_path, stop, served, thread: Some(thread) }
    }

    /// Runs the accept loop synchronously until `shutdown` is requested or `idle_ttl` expires.
    pub fn run_blocking(self) -> u64 {
        let stop = Arc::new(AtomicBool::new(false));
        let served = Arc::new(AtomicU64::new(0));
        self.run_loop(stop, served.clone());
        served.load(Ordering::Relaxed)
    }

    fn run_loop(self, stop: Arc<AtomicBool>, served: Arc<AtomicU64>) {
        let active = Arc::new(AtomicUsize::new(0));
        let last_activity = Arc::new(AtomicU64::new(0));
        let started = Instant::now();
        let mut pfd = libc::pollfd { fd: self.listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };

        while !stop.load(Ordering::Acquire) {
            if let Some(ttl) = self.idle_ttl {
                let last_ms = last_activity.load(Ordering::Relaxed);
                let idle_ms = started.elapsed().as_millis() as u64;
                if active.load(Ordering::Acquire) == 0 && idle_ms.saturating_sub(last_ms) >= ttl.as_millis() as u64 {
                    break;
                }
            }
            pfd.revents = 0;
            // SAFETY: valid pollfd on listener fd with bounded 50 ms timeout.
            let pr = unsafe { libc::poll(&mut pfd, 1, 50) };
            if pr <= 0 {
                continue;
            }
            loop {
                match self.listener.accept() {
                    Ok((stream, _)) => {
                        if active.load(Ordering::Acquire) >= MAX_CLIENTS {
                            drop(stream);
                            continue;
                        }
                        if verify_peer_same_uid(&stream).is_err() {
                            drop(stream);
                            continue;
                        }
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(self.io_timeout));
                        let _ = stream.set_write_timeout(Some(self.io_timeout));
                        active.fetch_add(1, Ordering::AcqRel);
                        let guard = ActiveClientGuard(active.clone());
                        let handler = self.handler.clone();
                        let stop_c = stop.clone();
                        let served_c = served.clone();
                        let last_c = last_activity.clone();
                        std::thread::spawn(move || {
                            let _guard = guard;
                            serve_connection(stream, handler, stop_c, served_c, last_c, started);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }
        let _ = std::fs::remove_file(&self.sock_path);
    }
}

fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> Result<Option<String>> {
    let mut buf = Vec::new();
    let n = reader.by_ref().take(max_bytes as u64 + 1).read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > max_bytes {
        bail!("request line exceeds {max_bytes}-byte limit");
    }
    let line = String::from_utf8(buf).context("request is not valid UTF-8")?;
    Ok(Some(line))
}

fn serve_connection(
    stream: UnixStream,
    handler: HandlerFn,
    stop: Arc<AtomicBool>,
    served: Arc<AtomicU64>,
    last_activity: Arc<AtomicU64>,
    started: Instant,
) {
    let Ok(mut writer) = stream.try_clone() else { return };
    let mut reader = BufReader::new(stream);
    while !stop.load(Ordering::Acquire) {
        let t0 = Instant::now();
        let line = match read_bounded_line(&mut reader, MAX_LINE_BYTES) {
            Ok(Some(l)) => l,
            Ok(None) => break,
            Err(e) => {
                let resp = Response::err("", format!("framing error: {e:#}"), t0.elapsed().as_micros() as u64);
                let _ = write_response(&mut writer, &resp);
                break;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        last_activity.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
        let req: Request = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(e) => {
                let resp = Response::err("", format!("invalid JSON request: {e}"), t0.elapsed().as_micros() as u64);
                if write_response(&mut writer, &resp).is_err() {
                    break;
                }
                continue;
            }
        };
        let req_id = req.id.clone();
        let is_shutdown = req.method == "shutdown";
        let resp = if is_shutdown {
            stop.store(true, Ordering::SeqCst);
            served.fetch_add(1, Ordering::Relaxed);
            Response::ok(req_id, json!({"shutting_down": true}), t0.elapsed().as_micros() as u64)
        } else {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (handler)(req)));
            served.fetch_add(1, Ordering::Relaxed);
            let elapsed = t0.elapsed().as_micros() as u64;
            match outcome {
                Ok(Ok(val)) => Response::ok(req_id, val, elapsed),
                Ok(Err(e)) => Response::err(req_id, format!("{e:#}"), elapsed),
                Err(_) => Response::err(req_id, "simctld handler panicked", elapsed),
            }
        };
        if write_response(&mut writer, &resp).is_err() || is_shutdown {
            break;
        }
    }
}

fn write_response(writer: &mut UnixStream, resp: &Response) -> std::io::Result<()> {
    let mut bytes = serde_json::to_vec(resp).map_err(std::io::Error::other)?;
    bytes.push(b'\n');
    writer.write_all(&bytes)?;
    writer.flush()
}

/// Persistent keep-alive client for `simctld.sock`.
pub struct SimctldClient {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
}

impl SimctldClient {
    pub fn connect(sock_path: &Path, timeout: Duration) -> Result<Self> {
        let stream = UnixStream::connect(sock_path)
            .with_context(|| format!("connecting to simctld socket {}", sock_path.display()))?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        let writer = stream.try_clone()?;
        Ok(Self { reader: BufReader::new(stream), writer, next_id: 1 })
    }

    /// Sends one JSON-RPC request over the persistent connection and returns its `result` payload.
    pub fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.to_string();
        self.next_id += 1;
        let req = Request { id: id.clone(), method: method.to_string(), params };
        let mut line = serde_json::to_vec(&req)?;
        line.push(b'\n');
        self.writer.write_all(&line)?;
        self.writer.flush()?;
        let raw = read_bounded_line(&mut self.reader, MAX_RESPONSE_BYTES)?
            .context("simctld closed connection before replying")?;
        let resp: Response = serde_json::from_str(raw.trim()).context("parsing simctld response")?;
        anyhow::ensure!(resp.id == id, "simctld response id mismatch: got {:?}, expected {id:?}", resp.id);
        if resp.ok {
            Ok(resp.result.unwrap_or(Value::Null))
        } else {
            bail!("{}", resp.error.unwrap_or_else(|| "simctld request failed".into()))
        }
    }
}

/// Convenience helper: tries calling a running `simctld` for `dev`; returns `Ok(None)` cleanly
/// when no daemon socket is present (or when called re-entrantly inside a `simctld` handler thread)
/// so callers fall back to the direct path.
pub fn try_call(dev: &Path, method: &str, params: Value, timeout: Duration) -> Result<Option<Value>> {
    if IN_SIMCTLD_HANDLER.with(Cell::get) {
        return Ok(None);
    }
    let sock = socket_path_for(dev);
    if !sock.exists() {
        return Ok(None);
    }
    let mut client = match SimctldClient::connect(&sock, timeout) {
        Ok(c) => c,
        Err(_) => return Ok(None),
    };
    client.call(method, params).map(Some)
}

/// Built-in in-process handler dispatching `ping`, `status`, `screenshot`, `ui`, and `openurl`
/// directly inside `simctld` without spawning per-command `x86sim` child processes.
pub fn device_handler(dev: PathBuf) -> HandlerFn {
    let started = Instant::now();
    let served = Arc::new(AtomicU64::new(0));
    Arc::new(move |req: Request| -> Result<Value> {
        let _reentry = HandlerScopeGuard::enter();
        let count = served.fetch_add(1, Ordering::Relaxed) + 1;
        match req.method.as_str() {
            "ping" => Ok(json!({
                "pong": true,
                "pid": std::process::id(),
                "device": dev.display().to_string(),
                "uptime_ms": started.elapsed().as_millis() as u64,
                "served": count,
            })),
            "status" => {
                let launchd = crate::devlife::launchd_pid(&dev);
                let inst = crate::instance::load(&dev);
                Ok(json!({
                    "device": dev.display().to_string(),
                    "name": inst.name,
                    "running": launchd.is_some(),
                    "launchd_pid": launchd,
                    "ring": inst.ring.display().to_string(),
                    "ring_exists": inst.ring.is_file(),
                }))
            }
            "screenshot" => {
                let out_path = req.params.get("out").and_then(Value::as_str).filter(|s| !s.is_empty());
                if let Some(p) = out_path {
                    anyhow::ensure!(Path::new(p).is_absolute(), "screenshot params.out must be an absolute path: {p:?}");
                }
                let inst = crate::instance::load(&dev);
                let rot = req.params.get("rot").and_then(Value::as_u64).unwrap_or(0) as u32;
                let div = req.params.get("div").and_then(Value::as_u64).unwrap_or(1).max(1) as u32;
                let frame = crate::ring::Ring::new(&inst.ring)
                    .latest()
                    .context("no framebuffer frame available in ring")?;
                let png = frame.png_reduced(rot, div)?;
                if let Some(out_path) = out_path {
                    crate::devlife::atomic_write(Path::new(out_path), &png)?;
                    return Ok(json!({
                        "out": out_path,
                        "bytes": png.len(),
                        "width": frame.w,
                        "height": frame.h,
                        "seq": frame.seq,
                    }));
                }
                let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
                Ok(json!({
                    "png_base64": b64,
                    "bytes": png.len(),
                    "width": frame.w,
                    "height": frame.h,
                    "seq": frame.seq,
                }))
            }
            "ui" => {
                let mut args: Vec<String> = Vec::new();
                if let Some(what) = req.params.get("what").and_then(Value::as_str) {
                    args.push(what.to_string());
                }
                if let Some(value) = req.params.get("value").and_then(Value::as_str) {
                    args.push(value.to_string());
                }
                if req.params.get("json").and_then(Value::as_bool).unwrap_or(false) {
                    args.push("--json".to_string());
                }
                let mut out = Vec::new();
                let mut err = Vec::new();
                let mut empty = std::io::empty();
                let never = || false;
                let mut io = crate::devctl::Io { out: &mut out, err: &mut err, stdin: &mut empty, stop: &never };
                let rc = crate::devctl::run(&dev, "ui", &args, &mut io);
                let stdout = String::from_utf8_lossy(&out).trim().to_string();
                let stderr = String::from_utf8_lossy(&err).trim().to_string();
                if rc != 0 {
                    bail!("ui exited {rc}: {stderr}");
                }
                Ok(json!({"rc": rc, "stdout": stdout, "stderr": stderr}))
            }
            "openurl" => {
                let cmd = req.params.get("cmd").and_then(Value::as_str).context("openurl requires params.cmd")?;
                let timeout_ms = req.params.get("timeout_ms").and_then(Value::as_u64).unwrap_or(15_000).clamp(100, 120_000);
                let kw = req.params.get("args").cloned().unwrap_or_else(|| json!({}));
                let ans = crate::openurl::request(&dev.join("data"), cmd, &kw, Duration::from_millis(timeout_ms))?
                    .context("openurl timed out")?;
                Ok(ans)
            }
            other => bail!("unknown simctld method: {other:?}"),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_sock(tag: &str) -> (PathBuf, PathBuf) {
        let dir = PathBuf::from(format!("/tmp/dk-ctld-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("s.sock");
        (dir, sock)
    }

    #[test]
    fn persistent_keepalive_and_concurrent_non_blocking_requests() {
        let (dir, sock) = temp_sock("conc");
        let handler: HandlerFn = Arc::new(|req: Request| match req.method.as_str() {
            "ping" => Ok(json!({"pong": true, "echo": req.params})),
            "slow" => {
                std::thread::sleep(Duration::from_millis(250));
                Ok(json!({"slow_done": true}))
            }
            other => bail!("unknown {other}"),
        });
        let handle = SimctldServer::bind(&sock, handler).unwrap().spawn();

        // Socket permissions must be strictly 0600 (owner only).
        let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Start a slow request on client 1 and verify fast ping on client 2 finishes without HOL block.
        let sock_slow = sock.clone();
        let slow_thr = std::thread::spawn(move || {
            let mut c = SimctldClient::connect(&sock_slow, Duration::from_secs(5)).unwrap();
            c.call("slow", json!({})).unwrap()
        });
        std::thread::sleep(Duration::from_millis(30));

        let t0 = Instant::now();
        let mut fast = SimctldClient::connect(&sock, Duration::from_secs(5)).unwrap();
        let r1 = fast.call("ping", json!({"seq": 1})).unwrap();
        let r2 = fast.call("ping", json!({"seq": 2})).unwrap();
        let fast_elapsed = t0.elapsed();

        assert_eq!(r1["pong"], true);
        assert_eq!(r1["echo"]["seq"], 1);
        assert_eq!(r2["echo"]["seq"], 2);
        assert!(fast_elapsed < Duration::from_millis(180), "fast pings were HOL-blocked ({fast_elapsed:?})");

        let slow_res = slow_thr.join().unwrap();
        assert_eq!(slow_res["slow_done"], true);

        // Unknown method returns an error without tearing down the persistent connection.
        assert!(fast.call("nope", json!({})).is_err());
        assert_eq!(fast.call("ping", json!({"after_err": true})).unwrap()["pong"], true);

        // Graceful shutdown closes daemon and unlinks socket.
        let shut = fast.call("shutdown", json!({})).unwrap();
        assert_eq!(shut["shutting_down"], true);
        handle.stop();
        assert!(!sock.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_request_rejected_and_missing_socket_falls_back_cleanly() {
        let (dir, sock) = temp_sock("limit");
        let handler: HandlerFn = Arc::new(|_| Ok(json!({})));
        let handle = SimctldServer::bind(&sock, handler).unwrap().spawn();

        let mut stream = UnixStream::connect(&sock).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let huge = vec![b'a'; MAX_LINE_BYTES + 128];
        let _ = stream.write_all(&huge);
        let _ = stream.write_all(b"\n");
        let mut resp_line = String::new();
        let mut br = BufReader::new(stream);
        br.read_line(&mut resp_line).unwrap();
        let resp: Response = serde_json::from_str(resp_line.trim()).unwrap();
        assert!(!resp.ok);
        assert!(resp.error.unwrap().contains("exceeds"));

        handle.stop();
        assert!(try_call(Path::new("/nonexistent-dev-ctld-test"), "ping", json!({}), Duration::from_secs(1)).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn device_handler_ping_and_status_work_in_process() {
        let (dir, sock) = temp_sock("dev");
        let dev = dir.join("device-a64-unit");
        std::fs::create_dir_all(&dev).unwrap();
        let handle = SimctldServer::bind(&sock, device_handler(dev.clone())).unwrap().spawn();

        let mut c = SimctldClient::connect(&sock, Duration::from_secs(5)).unwrap();
        let p = c.call("ping", json!({})).unwrap();
        assert_eq!(p["pong"], true);
        assert_eq!(p["served"], 1);
        let st = c.call("status", json!({})).unwrap();
        assert_eq!(st["running"], false);
        assert_eq!(st["ring_exists"], false);

        // HIGH-1: relative `out` paths must be rejected so screenshots never land in daemon CWD.
        let rel_err = c.call("screenshot", json!({"out": "relative.png"})).unwrap_err();
        assert!(rel_err.to_string().contains("absolute"), "expected absolute path error: {rel_err:#}");

        handle.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn large_retina_png_response_over_1mib_succeeds_and_socket_paths_avoid_collisions() {
        let (dir, sock) = temp_sock("bigresp");
        let payload = "A".repeat(1_500_000);
        let expected_len = payload.len();
        let handler: HandlerFn = Arc::new(move |_| Ok(json!({"png_base64": payload})));
        let handle = SimctldServer::bind(&sock, handler).unwrap().spawn();

        let mut c = SimctldClient::connect(&sock, Duration::from_secs(5)).unwrap();
        let res = c.call("screenshot", json!({})).unwrap();
        assert_eq!(res["png_base64"].as_str().unwrap().len(), expected_len);
        handle.stop();
        let _ = std::fs::remove_dir_all(&dir);

        // Distinct directories sharing a basename or long UUID prefix must get distinct sockets <= 103 B.
        let s1 = socket_path_for(Path::new("/tmp/worktree-a/device-a64-shared"));
        let s2 = socket_path_for(Path::new("/tmp/worktree-b/device-a64-shared"));
        assert_ne!(s1, s2);
        assert!(s1.as_os_str().as_bytes().len() <= 103);
        assert!(s2.as_os_str().as_bytes().len() <= 103);
    }
}
