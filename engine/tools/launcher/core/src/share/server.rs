//! Share: the HTTP + WebSocket server behind `x86sim serve`. A thread a connection (a handful of viewers), no TLS of its
//! own: remote access goes through tailscale / cloudflared (tunnel.rs), which bring HTTPS.
//!
//! Access contract:
//! - Every loopback and remote client must present an explicit credential: the main control/view token or a scoped
//!   share/agent link via `?t=`, `Authorization: Bearer`, or the `x86sim_t` (`HttpOnly; SameSite=Strict`) cookie set
//!   from `?t=` (except `/mcp`, which ignores browser cookies and requires `Authorization: Bearer` / `?t=` or a
//!   verified tunnel owner identity).
//! - Unauthenticated loopback TCP connections are NEVER implicitly granted `owner: true` (or any role), because
//!   Darling simulator guest processes share the host network namespace and user UID. Local CLI tools (`share::api`)
//!   read `control_token` from the 0600 `$XDG_RUNTIME_DIR/x86sim-serve.json` state file, and `x86sim open` /
//!   `x86sim serve --open` pass `?t=<control_token>` so the Web Hub establishes its session cookie immediately.
//! - Unless `--require-token` is set, verified Tailscale Serve (`tailnet_owner`) and Cloudflare Access RS256 JWT
//!   (`cf_access_owner`) owner identities may sign in without a token, gated by `not_cross_site`.
//! - `local_trusted()` is used only as an additional locality restriction (e.g. restricting Darling install / Apple
//!   Account setup in `share/hub` to an authenticated local browser) and enforces `not_cross_site` (`Sec-Fetch-Site`).
//! Limits before any token is checked: request head 32 KiB / 100 headers, 20 s to send it, 128 connections at a time
//! (24 from one address other than loopback).
use super::audio;
use super::tunnel::{self, Kind, Tunnel};
use super::video::{self, Codec, Out, Screen, StreamKey};
use super::ws;
use super::{now_s, random_token, Options, Role, State, TokenRec};
use crate::hid::{self, Hid};
use crate::instance::{self, Instance};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

// The page (tools/launcher/web: Rust, Dioxus, compiled to WebAssembly; built by build/web.sh into dist/): every file of
// it embedded (build.rs makes the table), no Node at build or run time, nothing from a CDN.
mod web_files {
    include!(concat!(env!("OUT_DIR"), "/web_files.rs"));
}
use web_files::WEB_FILES;

fn web_file(path: &str) -> Option<(&'static str, &'static [u8])> {
    WEB_FILES.iter().find(|(p, _)| *p == path).copied()
}

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "wasm" => "application/wasm",
        "html" => "text/html; charset=utf-8",
        "png" => "image/png",
        _ => "application/octet-stream",
    }
}

/// A static file gzip-compressed once (a tunnel's visitors get the 0.8 MB script as 0.25 MB)
fn gz(data: &'static [u8]) -> &'static [u8] {
    use std::io::Write as _;
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    let _ = e.write_all(data);
    Box::leak(e.finish().unwrap_or_default().into_boxed_slice())
}

/// The page's build: a hash of every embedded page file. A page loaded from another build reloads itself when its
/// socket reconnects to this one (a server restarted on new code; an open tab otherwise keeps running the old scripts)
fn web_build() -> String {
    use std::sync::OnceLock;
    static B: OnceLock<String> = OnceLock::new();
    B.get_or_init(|| {
        let mut h: u64 = 1469598103934665603;
        for (_, part) in WEB_FILES.iter() {
            for b in part.iter() {
                h = (h ^ *b as u64).wrapping_mul(1099511628211);
            }
        }
        format!("{h:016x}")
    })
    .clone()
}

/// Dashboard thumbnails: (device, width) -> (made at, JPEG)
type Thumbs = HashMap<(String, u32), (Instant, Vec<u8>)>;

pub struct Server {
    pub opts: Options,
    pub port: u16,
    tokens: Mutex<Vec<TokenRec>>,
    tunnels: Mutex<Vec<Tunnel>>,
    phones_cache: Mutex<(Option<Instant>, Value)>,
    thumbs: Mutex<Thumbs>,
    /// the device page's panels (device.rs)
    pub(crate) devices: super::device::Devices,
    /// what the page manages on this machine (hub/mod.rs)
    pub hub: super::hub::Hub,
    /// MCP sessions over HTTP (/mcp, mcphttp.rs)
    pub mcp: super::mcphttp::Sessions,
    /// Multiplexed SSE state broker (/api/hub/events, share/sse.rs)
    pub sse_hub: Arc<crate::share_sse::SseHub>,
    started: u64,
    pub stop: AtomicBool,
}

/// RAII guard for a streamed temporary upload file (and its parent `<scratch>/upload-<rand>` directory).
/// Any rejected, 404, or errored request automatically removes the up-to-8 GiB upload on drop unless explicitly disarmed.
pub struct TempFileGuard {
    path: Option<std::path::PathBuf>,
    remove_parent: bool,
}

impl TempFileGuard {
    pub fn new(path: std::path::PathBuf, remove_parent: bool) -> Self {
        Self { path: Some(path), remove_parent }
    }

    pub fn path(&self) -> &std::path::Path {
        self.path.as_deref().expect("TempFileGuard already consumed")
    }

    pub fn into_path(mut self) -> std::path::PathBuf {
        self.path.take().expect("TempFileGuard already consumed")
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = std::fs::remove_file(&p);
            if self.remove_parent {
                if let Some(d) = p.parent() {
                    let _ = std::fs::remove_dir_all(d);
                }
            }
        }
    }
}

/// Removes orphaned `<scratch>/upload-*` directories left behind by a previous crashed server.
fn cleanup_stale_uploads(max_age: Duration) {
    let Ok(rd) = std::fs::read_dir(crate::aot::scratch()) else { return };
    for entry in rd.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("upload-") {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let stale = meta.modified().ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > max_age);
        if stale {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

pub struct Req {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    pub peer: SocketAddr,
    /// our end of the connection (to find the peer's socket in /proc/net/tcp)
    pub local: SocketAddr,
    /// a body too big to hold (an app to install, `stream_upload`): its whole length; `body` has what came with the head
    pub big: usize,
    /// where `stream_upload` put that body (RAII-cleaned on drop unless consumed)
    pub upload: Option<TempFileGuard>,
}

#[derive(Clone, Debug)]
pub struct Grant {
    pub role: Role,
    pub phone: Option<String>,
    pub token: Option<String>,
    pub expires: Option<u64>,
    /// the server's owner (the main control token, or the user's own local browser): tunnels, links, status
    pub owner: bool,
    /// an agent link (`x86sim serve link --agent [--devices]`, an OAuth client): MCP at /mcp (mcphttp/)
    pub agent: Option<super::AgentKind>,
}

/// An uploaded app (the hub's Install): at most this many bytes, streamed to the scratch dir
pub(super) const MAX_UPLOAD: u64 = 8 << 30;

/// Request head limits (before any token is checked)
const MAX_HEAD: u64 = 32 * 1024;
const MAX_HEADERS: usize = 100;
const HEAD_DEADLINE: Duration = Duration::from_secs(20);
/// Connections at a time: in all, and from one address other than loopback (a tunnel's all come from loopback)
const MAX_CONNS: usize = 128;
const MAX_CONNS_PEER: usize = 24;

/// A reader that gives up at a deadline (a socket read timeout alone is per read: a byte every 14 s kept a thread)
pub(super) struct Deadline<'a> {
    pub(super) s: &'a TcpStream,
    pub(super) end: Instant,
}

impl Read for Deadline<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = self.end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "request too slow"));
        }
        self.s.set_read_timeout(Some(left))?;
        let mut s = self.s;
        s.read(buf)
    }
}

/// A URL's or a form field's text (application/x-www-form-urlencoded: '+' is a space)
pub(super) fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() && hex(b[i + 1]).is_some() && hex(b[i + 2]).is_some() => {
                out.push(hex(b[i + 1]).unwrap() * 16 + hex(b[i + 2]).unwrap());
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn pct_encode(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn read_req(s: &mut TcpStream, peer: SocketAddr) -> Option<Req> {
    let local = s.local_addr().ok()?;
    let r = read_head(Deadline { s, end: Instant::now() + HEAD_DEADLINE }, peer, local);
    // what follows (a WebSocket session) sets its own timeouts; a plain request is answered at once
    let _ = s.set_read_timeout(Some(Duration::from_secs(15)));
    r
}

/// Parses a request head and body from `src`: at most MAX_HEAD bytes of head, MAX_HEADERS headers, a 256 KiB body
fn read_head(src: impl Read, peer: SocketAddr, local: SocketAddr) -> Option<Req> {
    let mut r = BufReader::new(src.take(MAX_HEAD));
    let mut line = String::new();
    r.read_line(&mut line).ok()?;
    if !line.ends_with('\n') {
        return None;
    }
    let mut it = line.split_whitespace();
    let method = it.next()?.to_string();
    let target = it.next()?.to_string();
    let mut headers = HashMap::new();
    loop {
        let mut l = String::new();
        let n = r.read_line(&mut l).ok()?;
        // n == 0: the end, or the head limit reached; a line without its newline: cut off by the limit
        if n == 0 || !l.ends_with('\n') || headers.len() >= MAX_HEADERS {
            return None;
        }
        let l = l.trim_end();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    // an app to install (POST …/install?name=…) may be big: its body is streamed to a file once the request's token is
    // checked (stream_upload); any other body stays under 256 KiB
    // (and a file an MCP agent sends, PUT or POST /mcp/upload/<capability>: mcphttp.rs)
    let upload = (method == "POST" && target.split('?').next().is_some_and(|p| p.ends_with("/install"))) || (matches!(method.as_str(), "PUT" | "POST") && target.starts_with("/mcp/upload/"));
    let big = len > 256 * 1024;
    if big && !(upload && len as u64 <= MAX_UPLOAD) {
        return None;
    }
    let (path, q) = target.split_once('?').unwrap_or((&target, ""));
    let query = q
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (pct_decode(k), pct_decode(v))
        })
        .collect();
    let path = pct_decode(path);
    // the body is read past the head's limit (bytes the BufReader holds already, then the rest); a big one only so far
    let have = r.buffer().len().min(len);
    let mut body = r.buffer()[..have].to_vec();
    if big {
        return Some(Req { method, path, query, headers, body, peer, local, big: len, upload: None });
    }
    r.consume(have);
    let mut tail = vec![0u8; len - have];
    r.into_inner().into_inner().read_exact(&mut tail).ok()?;
    body.extend(tail);
    // the BufReader may hold bytes past the request only for a pipelining client; we answer one request a connection
    Some(Req { method, path, query, headers, body, peer, local, big: 0, upload: None })
}

pub(super) fn respond(s: &mut TcpStream, code: u16, ctype: &str, extra: &[(&str, String)], body: &[u8]) {
    let reason = match code {
        200 => "OK",
        204 => "No Content",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        _ => "Error",
    };
    let mut h = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\n",
        body.len()
    );
    for (k, v) in extra {
        h.push_str(&format!("{k}: {v}\r\n"));
    }
    h.push_str("\r\n");
    let _ = s.write_all(h.as_bytes());
    let _ = s.write_all(body);
}

pub(super) fn json_resp(s: &mut TcpStream, code: u16, v: &Value) {
    respond(s, code, "application/json", &[], v.to_string().as_bytes());
}

pub(super) fn error(s: &mut TcpStream, code: u16, e: impl std::fmt::Display) {
    json_resp(s, code, &json!({"error": e.to_string()}));
}

/// `{"error": …}` with `code` when `r` failed
fn result(s: &mut TcpStream, r: anyhow::Result<Value>, code: u16) {
    match r {
        Ok(v) => json_resp(s, 200, &v),
        Err(e) => error(s, code, format!("{e:#}")),
    }
}

/// The device `id`, or a 404 sent
fn device(s: &mut TcpStream, id: &str) -> Option<Instance> {
    let i = instance::find(id);
    if i.is_none() {
        error(s, 404, "no such device");
    }
    i
}

/// The cookie that keeps a link's token for the page's later requests (SameSite=Strict, HttpOnly; Secure behind a
/// tunnel's HTTPS)
pub(super) fn token_cookie(req: &Req, t: &str) -> (&'static str, String) {
    let secure = req.headers.contains_key("x-forwarded-proto") || req.headers.contains_key("cf-ray") || req.headers.contains_key("tailscale-user-login");
    ("Set-Cookie", format!("x86sim_t={t}; Path=/; HttpOnly; SameSite=Strict{}", if secure { "; Secure" } else { "" }))
}

/// Extracts the authority (`host[:port]`) of an `http://` or `https://` Origin header, rejecting `null`, `file://`,
/// empty hosts, userinfo (`@`), path/query/fragment suffixes, whitespace, and control characters.
pub(super) fn origin_host(o: &str) -> Option<&str> {
    let oh = o.strip_prefix("https://").or_else(|| o.strip_prefix("http://"))?;
    if oh.is_empty() || oh.contains(['/', '?', '#', '@', '\\']) || oh.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    Some(oh)
}

fn socket_origin_ok_with_forwarded(req: &Req, trust_forwarded: bool) -> bool {
    if !req.headers.get("sec-fetch-site").is_none_or(|v| v == "same-origin" || v == "none") {
        return false;
    }
    let Some(o) = req.headers.get("origin") else { return true };
    let Some(oh) = origin_host(o) else { return false };
    let host = req.headers.get("host").map(String::as_str).unwrap_or("");
    if !host.is_empty() && oh.eq_ignore_ascii_case(host) {
        return true;
    }
    // Never trust X-Forwarded-Host unless explicitly enabled for a loopback reverse proxy.
    if trust_forwarded && req.peer.ip().is_loopback() {
        let fwd = req.headers.get("x-forwarded-host").map(String::as_str).unwrap_or("");
        if !fwd.is_empty() && oh.eq_ignore_ascii_case(fwd) {
            return true;
        }
    }
    false
}

/// A WebSocket's Origin, if any, is this page's own `Host` (and never `Origin: null`, `file://`, or untrusted
/// `X-Forwarded-Host` spoofing).
pub(super) fn socket_origin_ok(req: &Req) -> bool {
    let trust_fwd = std::env::var("X86SIM_TRUST_FORWARDED_HOST").as_deref() == Ok("1");
    socket_origin_ok_with_forwarded(req, trust_fwd)
}

fn clamp_profile_secs(raw: Option<&str>) -> f64 {
    match raw.and_then(|v| v.parse::<f64>().ok()) {
        Some(v) if v.is_finite() => v.clamp(1.0, 60.0),
        _ => 5.0,
    }
}

fn sanitize_disposition_filename(name: &str) -> String {
    let clean: String = name
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| if matches!(c, '"' | '\\' | '/' | ';') { '_' } else { c })
        .collect();
    let clean = clean.trim_matches(['.', ' ']);
    if clean.is_empty() { "profile.json".into() } else { clean.to_string() }
}

/// The rest of a big body into `<scratch>/upload-<random>/<name>` (the name from `?name=`, a plain file name): the
/// RAII-guarded path, or why not. 10 minutes at most.
fn stream_upload(s: &mut TcpStream, req: &mut Req) -> anyhow::Result<TempFileGuard> {
    let name = req.query.get("name").map(|n| n.rsplit('/').next().unwrap_or("").to_string()).unwrap_or_default();
    anyhow::ensure!(!name.is_empty() && !name.starts_with('.') && !name.contains('\0'), "name: the file's name");
    let dir = crate::aot::scratch().join(format!("upload-{}", &random_token()[..12]));
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(&name);
    let guard = TempFileGuard::new(path.clone(), true);
    let mut f = std::fs::File::create(&path)?;
    f.write_all(&req.body)?;
    let mut left = req.big.saturating_sub(req.body.len());
    let end = Instant::now() + Duration::from_secs(600);
    let mut buf = vec![0u8; 1 << 20];
    while left > 0 {
        let n = Deadline { s, end }.read(&mut buf[..left.min(1 << 20)])?;
        anyhow::ensure!(n > 0, "the upload ended early");
        f.write_all(&buf[..n])?;
        left -= n;
    }
    req.body.clear();
    Ok(guard)
}

fn answer(s: &mut TcpStream, r: super::device::Answer) {
    match r {
        Ok(v) => json_resp(s, 200, &v),
        Err((code, e)) => error(s, code, e),
    }
}

/// A file: URL's path decoded ('+' stays a '+')
pub(super) fn pct_decode_path(s: &str) -> String {
    pct_decode(&s.replace('+', "%2B"))
}

/// A Tailscale name (served over HTTPS by tailscale serve / funnel)
pub(super) fn host_is_ts_net(h: &str) -> bool {
    host_only(h).to_ascii_lowercase().ends_with(".ts.net")
}

fn host_only(h: &str) -> &str {
    // "[::1]:7380" -> "[::1]", "localhost:7380" -> "localhost"
    if h.starts_with('[') {
        return h.split_inclusive(']').next().unwrap_or(h);
    }
    h.rsplit_once(':').map(|(a, _)| a).unwrap_or(h)
}

fn is_loopback_name(h: &str) -> bool {
    let h = host_only(h).to_ascii_lowercase();
    h == "localhost" || h == "127.0.0.1" || h == "[::1]" || h.ends_with(".localhost")
}

/// The uid owning the socket at `peer` connected to `local` (Linux: /proc/net/tcp and tcp6, both ends on this machine)
pub fn peer_uid(peer: SocketAddr, local: SocketAddr) -> Option<u32> {
    fn norm(a: SocketAddr) -> SocketAddr {
        match a {
            SocketAddr::V6(v) => match v.ip().to_ipv4_mapped() {
                Some(v4) => SocketAddr::new(v4.into(), v.port()),
                None => a,
            },
            a => a,
        }
    }
    fn parse(s: &str) -> Option<SocketAddr> {
        let (ip, port) = s.split_once(':')?;
        let port = u16::from_str_radix(port, 16).ok()?;
        let ip: std::net::IpAddr = match ip.len() {
            8 => std::net::Ipv4Addr::from(u32::from_str_radix(ip, 16).ok()?.to_ne_bytes()).into(),
            32 => {
                let mut b = [0u8; 16];
                for i in 0..4 {
                    b[i * 4..i * 4 + 4].copy_from_slice(&u32::from_str_radix(&ip[i * 8..i * 8 + 8], 16).ok()?.to_ne_bytes());
                }
                std::net::Ipv6Addr::from(b).into()
            }
            _ => return None,
        };
        Some(norm(SocketAddr::new(ip, port)))
    }
    let (peer, local) = (norm(peer), norm(local));
    for f in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(t) = std::fs::read_to_string(f) else { continue };
        for l in t.lines().skip(1) {
            let c: Vec<&str> = l.split_whitespace().collect();
            if c.len() > 7 && parse(c[1]) == Some(peer) && parse(c[2]) == Some(local) {
                return c[7].parse().ok();
            }
        }
    }
    None
}

/// A browser on the owner's own tailnet, through this machine's `tailscale serve` (not Funnel, not cloudflared): the
/// connection is tailscaled's (its uid, which no browser on this machine has unless it runs as tailscaled's user),
/// tailscaled's identity header names this machine's own Tailscale user (tailscaled replaces any copy a client sends),
/// and Funnel didn't bring it (Funnel requests carry no identity and are marked)
pub fn tailnet_owner(req: &Req) -> bool {
    if !req.peer.ip().is_loopback() || req.headers.contains_key("tailscale-funnel-request") {
        return false;
    }
    let Some(login) = req.headers.get("tailscale-user-login").filter(|l| !l.is_empty()) else { return false };
    let Some(uid) = peer_uid(req.peer, req.local) else { return false };
    if uid == unsafe { libc::getuid() } || !tailscaled_uids().contains(&uid) {
        return false;
    }
    super::tunnel::ts_owner_login().is_some_and(|o| o.eq_ignore_ascii_case(login))
}

/// The uids tailscaled runs as (/proc)
fn tailscaled_uids() -> Vec<u32> {
    let Ok(dir) = std::fs::read_dir("/proc") else { return vec![] };
    dir.flatten()
        .filter(|e| e.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_digit()))
        .filter_map(|e| std::fs::read_to_string(e.path().join("status")).ok())
        .filter(|s| s.lines().next().is_some_and(|l| l.trim_start_matches("Name:").trim() == "tailscaled"))
        .filter_map(|s| s.lines().find(|l| l.starts_with("Uid:")).and_then(|l| l.split_whitespace().nth(1)).and_then(|u| u.parse().ok()))
        .collect()
}

/// A direct, non-proxied, same-origin loopback request (`Sec-Fetch-Site` + `Origin` enforced via `not_cross_site`).
/// Used only as a locality check alongside explicit token authentication; never grants unauthenticated access.
pub fn local_trusted(req: &Req) -> bool {
    if !req.peer.ip().is_loopback() {
        return false;
    }
    const PROXY: [&str; 7] = ["x-forwarded-for", "forwarded", "x-real-ip", "cf-connecting-ip", "cf-ray", "tailscale-user-login", "x-forwarded-host"];
    if PROXY.iter().any(|h| req.headers.contains_key(*h)) {
        return false;
    }
    let host = req.headers.get("host").map(String::as_str).unwrap_or("");
    if !is_loopback_name(host) {
        return false;
    }
    not_cross_site(req)
}

/// An agent link's whole label starts so (mint adds "link:"): full, devices-only
const AGENT_LINK: &str = "link:agent:";
const AGENT_DEVICES_LINK: &str = "link:agent-devices:";

/// What a link's label makes it: an agent link of a kind, or none
fn agent_kind(label: &str) -> Option<super::AgentKind> {
    if label.starts_with(AGENT_LINK) {
        Some(super::AgentKind::Full)
    } else if label.starts_with(AGENT_DEVICES_LINK) {
        Some(super::AgentKind::Devices)
    } else {
        None
    }
}

/// A request a browser didn't send from another site: Sec-Fetch-Site same-origin or none (typed, bookmarked) or
/// absent (not a browser), and an Origin, if any, of its own Host
pub fn not_cross_site(req: &Req) -> bool {
    let site_ok = req.headers.get("sec-fetch-site").is_none_or(|v| v == "same-origin" || v == "none");
    site_ok && super::mcphttp::origin_ok(req)
}

fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn cookie(req: &Req, name: &str) -> Option<String> {
    req.headers.get("cookie")?.split(';').find_map(|c| c.trim().strip_prefix(&format!("{name}=")).map(String::from))
}

impl Server {
    pub fn new(opts: Options, port: u16) -> Arc<Server> {
        let exp = opts.ttl_s.map(|t| now_s().saturating_add(t));
        // the tokens of the last run (links people hold keep working across restarts), unless the main tokens were to
        // expire (--ttl) or none were kept (x86sim serve --new-tokens removes them)
        let kept = if opts.ttl_s.is_none() { super::load_tokens() } else { vec![] };
        let main = |label: &str, role: Role| {
            kept.iter().find(|r| r.label == label && r.expires.is_none()).cloned().unwrap_or(TokenRec { token: random_token(), role, phone: None, expires: exp, label: label.into() })
        };
        let now = now_s();
        if port != 0 {
            cleanup_stale_uploads(Duration::from_secs(3600));
        }
        let mut tokens = vec![main("control", Role::Control), main("view", Role::View)];
        tokens.extend(kept.iter().filter(|r| r.label.starts_with("link:") && r.expires.is_none_or(|e| e > now)).cloned());
        Arc::new(Server {
            opts,
            port,
            tokens: Mutex::new(tokens),
            tunnels: Mutex::new(vec![]),
            phones_cache: Mutex::new((None, Value::Null)),
            thumbs: Mutex::new(HashMap::new()),
            devices: Default::default(),
            hub: Default::default(),
            mcp: Default::default(),
            sse_hub: Arc::new(crate::share_sse::SseHub::default()),
            started: now_s(),
            stop: AtomicBool::new(false),
        })
    }

    pub fn grant(&self, req: &Req) -> Option<Grant> {
        let given = req.query.get("t").cloned().or_else(|| req.headers.get("authorization").and_then(|a| a.strip_prefix("Bearer ").map(|s| s.trim().to_string())));
        // a cookie left by an earlier server is no reason to turn a local browser away
        let from_cookie = given.is_none();
        if let Some(t) = given.or_else(|| cookie(req, "x86sim_t")) {
            let now = now_s();
            let mut toks = self.tokens.lock().unwrap();
            toks.retain(|r| r.expires.is_none_or(|e| e > now) || r.label == "control" || r.label == "view");
            match toks.iter().find(|r| ct_eq(&r.token, &t)) {
                Some(r) if r.expires.is_none_or(|e| e > now) => {
                    return Some(Grant { role: r.role, phone: r.phone.clone(), token: Some(t), expires: r.expires, owner: r.label == "control", agent: agent_kind(&r.label) })
                }
                _ if !from_cookie => return None,
                _ => {}
            }
        }
        // Note: unauthenticated loopback TCP is NEVER implicitly granted access (Darling guests share the host
        // network namespace and UID). Local clients authenticate via Bearer token, `?t=`, or the HttpOnly cookie.
        // The owner on their own tailnet (tailscale serve brings who it is), from a client that is not a web page
        // elsewhere: a browser says where a request comes from (Sec-Fetch-Site, Origin), other clients send neither.
        if !self.opts.require_token && tailnet_owner(req) && not_cross_site(req) {
            return Some(Grant { role: Role::Control, phone: None, token: None, expires: None, owner: true, agent: None });
        }
        // the owner signed in through Cloudflare Access in front of a named tunnel (identity.rs)
        if !self.opts.require_token && not_cross_site(req) && super::identity::cf_access_owner(&self.opts, req) {
            return Some(Grant { role: Role::Control, phone: None, token: None, expires: None, owner: true, agent: None });
        }
        None
    }

    /// The grant's token still works (not revoked, not expired): an open WebSocket ends when it doesn't
    pub fn still_valid(&self, g: &Grant) -> bool {
        if g.expires.is_some_and(|e| e <= now_s()) {
            return false;
        }
        match &g.token {
            None => true,
            Some(t) => self.tokens.lock().unwrap().iter().any(|r| ct_eq(&r.token, t) && r.expires.is_none_or(|e| e > now_s())),
        }
    }

    pub fn state(&self) -> State {
        let toks = self.tokens.lock().unwrap();
        let tok = |l: &str| toks.iter().find(|r| r.label == l).map(|r| r.token.clone()).unwrap_or_default();
        State {
            pid: std::process::id(),
            port: self.port,
            listen: self.opts.listen.clone(),
            started: self.started,
            local_url: format!("http://127.0.0.1:{}/", self.port),
            control_token: tok("control"),
            view_token: tok("view"),
            expires: toks.iter().find(|r| r.label == "control").and_then(|r| r.expires),
            tunnels: self.tunnels.lock().unwrap().iter().map(|t| t.info.lock().unwrap().clone()).collect(),
            require_token: self.opts.require_token,
            links: toks.iter().filter(|r| r.label != "control" && r.label != "view").count(),
        }
    }

    pub fn write_state(&self) -> std::io::Result<()> {
        if self.port == 0 {
            return Ok(());
        }
        let state_json = serde_json::to_string_pretty(&self.state())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        super::write_private(&super::state_path(), state_json.as_bytes())?;
        // the tokens for the next run (not --ttl ones: they expire with this server)
        if self.opts.ttl_s.is_none() {
            let toks = self.tokens.lock().unwrap().clone();
            super::save_tokens(&toks)?;
        }
        Ok(())
    }

    /// Takes on the tailscale serve / funnel mappings tailscaled already has for this server (ts_existing): they show as
    /// on, and turning one off removes it. Read at most every 5 s.
    pub fn adopt_tailscale(&self) {
        static LAST: Mutex<Option<Instant>> = Mutex::new(None);
        {
            let mut l = LAST.lock().unwrap();
            if l.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) {
                return;
            }
            *l = Some(Instant::now());
        }
        let found = tunnel::ts_existing(self.port);
        let mut ts = self.tunnels.lock().unwrap();
        let mut changed = false;
        for (kind, port, url) in found {
            if !ts.iter().any(|t| {
                let i = t.info.lock().unwrap();
                i.kind == kind && i.state != "failed"
            }) {
                ts.push(Tunnel::adopt(kind, port, url));
                changed = true;
            }
        }
        drop(ts);
        if changed {
            if let Err(e) = self.write_state() {
                tracing::warn!("writing serve state: {e}");
            }
        }
    }

    pub fn add_tunnel(self: &Arc<Self>, kind: Kind) -> Value {
        // one tailscaled already has for this server: that one
        if matches!(kind, Kind::Tailscale | Kind::Funnel) {
            self.adopt_tailscale();
        }
        let to_stop = {
            let mut ts = self.tunnels.lock().unwrap();
            // tailscale serve and funnel share the port mapping: one of them at a time
            let same = |k: &Kind| *k == kind || (matches!(kind, Kind::Tailscale | Kind::Funnel) && matches!(k, Kind::Tailscale | Kind::Funnel));
            let mut stop_list = Vec::new();
            let mut i = 0;
            while i < ts.len() {
                let info = ts[i].info.lock().unwrap().clone();
                if same(&info.kind) && (info.state == "failed" || info.kind != kind) {
                    stop_list.push(ts.remove(i));
                } else {
                    i += 1;
                }
            }
            if let Some(t) = ts.iter().find(|t| t.info.lock().unwrap().kind == kind) {
                let val = serde_json::to_value(t.info.lock().unwrap().clone()).unwrap_or_default();
                drop(ts);
                for mut dead in stop_list {
                    dead.stop();
                }
                return val;
            }
            stop_list
        };
        for mut dead in to_stop {
            dead.stop();
        }
        let named = if kind == Kind::Cloudflared { self.opts.cf_named.clone() } else { None };
        let t = Tunnel::start(kind, self.port, self.opts.ts_port, named);
        t.wait(Duration::from_secs(25));
        let info = t.info.lock().unwrap().clone();
        self.tunnels.lock().unwrap().push(t);
        if let Err(e) = self.write_state() {
            tracing::warn!("writing serve state: {e}");
        }
        // cloudflared may print its URL after we stop waiting: keep the state file current
        let me = self.clone();
        std::thread::spawn(move || {
            for _ in 0..60 {
                std::thread::sleep(Duration::from_secs(1));
                if me.stop.load(Ordering::Relaxed) {
                    break;
                }
                if let Err(e) = me.write_state() {
                    tracing::warn!("writing serve state: {e}");
                }
            }
        });
        serde_json::to_value(info).unwrap_or_default()
    }

    pub fn remove_tunnel(&self, kind: &Kind) {
        let to_stop = {
            let mut ts = self.tunnels.lock().unwrap();
            let mut stop_list = Vec::new();
            let mut i = 0;
            while i < ts.len() {
                if ts[i].info.lock().unwrap().kind == *kind {
                    stop_list.push(ts.remove(i));
                } else {
                    i += 1;
                }
            }
            stop_list
        };
        for mut t in to_stop {
            t.stop();
        }
        // every other port tailscaled maps to this server for that kind too (two made by hand, say)
        if matches!(kind, Kind::Tailscale | Kind::Funnel) {
            for (k, port, _) in tunnel::ts_existing(self.port) {
                if k == *kind {
                    tunnel::ts_off(k == Kind::Funnel, port);
                }
            }
        }
        if let Err(e) = self.write_state() {
            tracing::warn!("writing serve state: {e}");
        }
    }

    pub fn shutdown(&self) {
        self.mcp.end_all();
        for mut t in self.tunnels.lock().unwrap().drain(..) {
            // one tailscaled had before us stays for the next server
            t.detach();
            t.stop();
        }
        let p = super::state_path();
        if super::read_state().is_some_and(|s| s.pid == std::process::id()) {
            let _ = std::fs::remove_file(p);
        }
    }

    /// The device list changed (added, renamed, removed): the next request reads it again
    pub fn forget_phones(&self) {
        self.phones_cache.lock().unwrap().0 = None;
    }

    /// Every phone for the page: the hub's summary plus what the page needs to draw controls
    fn phones(&self) -> Value {
        {
            let c = self.phones_cache.lock().unwrap();
            if c.0.is_some_and(|t| t.elapsed() < Duration::from_millis(1500)) {
                return c.1.clone();
            }
        }
        let insts = instance::list();
        let pairs = crate::pairs::list();
        let sts = self.devices.statuses();
        let fetches = crate::host::fetches();
        let holds = crate::queue::with(|q| q.holds.clone()).unwrap_or_default();
        let now = crate::limits::now();
        let v: Vec<Value> = insts
            .iter()
            .map(|i| {
                let st = sts.iter().find(|s| s.id == i.id);
                let mut o = 0;
                let t = video::target(i, &mut o);
                // its pairs (a phone: any number, one active; a watch: one), the partner shown beside it (the active
                // pair's), and whether its pairing changed since it booted
                let side = |u: &str| insts.iter().find(|x| x.udid == u);
                let mine: Vec<Value> = pairs
                    .iter()
                    .filter_map(|p| {
                        let peer = side(p.peer_of(&i.udid)?);
                        Some(json!({"id": p.id, "peer": peer.map(|x| x.id.clone()), "peer_name": peer.map(|x| x.name.clone()).unwrap_or_else(|| "(deleted)".into()),
                                    "role": if p.phone == i.udid { "phone" } else { "watch" }, "active": p.active, "together": p.together}))
                    })
                    .collect();
                let mine: Vec<x86sim_hubapi::Pair> = mine.into_iter().filter_map(|p| serde_json::from_value(p).ok()).collect();
                let active = mine.iter().find(|p| p.active).cloned();
                let on = st.is_some_and(|s| s.phase != instance::Phase::Off);
                let p = x86sim_hubapi::Phone {
                    id: i.id.clone(),
                    name: i.name.clone(),
                    model: i.model.clone(),
                    os: i.ios.clone(),
                    platform: i.platform.clone(),
                    installed: i.runtime_present,
                    state: st.map(|s| format!("{:?}", s.phase).to_lowercase()).unwrap_or_else(|| "off".into()),
                    home: st.is_some_and(|s| s.home),
                    memory_mb: st.map(|s| (s.pss_mb * 10.0).round() / 10.0),
                    cpu_pct: st.map(|s| s.cpu_pct.round()),
                    uptime_ms: st.and_then(|s| s.uptime_s.map(|u| (u * 1000.0) as u64)),
                    // the GPU it renders on (its GPU helper's)
                    gpu: st.and_then(|s| {
                        s.gpu
                            .as_ref()
                            .and_then(|g| g.device.as_ref())
                            .map(|d| x86sim_hubapi::Gpu { name: d.label(), short: d.compact() })
                    }),
                    screen: vec![t.size.0 as f64, t.size.1 as f64],
                    corner: Some(i.corner as f64),
                    two_screens: i.inner.is_some(),
                    inner_active: i.inner_active(),
                    orientation: i.orientation(),
                    hinge: i.hinge(),
                    ipad: i.model.contains("iPad"),
                    pairable: crate::pairs::can_pair(i) && !crate::pool::is_template(&i.id),
                    // its screen in points (a pair is drawn at one scale: the page's pairview.js)
                    pt: vec![(i.screen.0 as f32 / i.scale.max(1.0)).round() as f64, (i.screen.1 as f32 / i.scale.max(1.0)).round() as f64],
                    pair: active,
                    pairs: mine,
                    pair_pending: crate::pairs::pending(&pairs, i, on),
                    // the hub's card: the main device can't be removed; settings changed since the boot; a version
                    // still downloading
                    default: i.is_default,
                    build: i.build.clone(),
                    created: i.created,
                    needs_restart: on && instance::needs_restart(i, st),
                    fetch: fetches.iter().find(|f| f.build == i.build).map(|f| x86sim_hubapi::Fetch {
                        build: f.build.clone(),
                        phase: f.phase.clone(),
                        pct: f.pct.map(|p| p as f64),
                        ..Default::default()
                    }),
                    hold: holds
                        .get(&crate::devlife::realpath(&i.dir).display().to_string())
                        .filter(|h| on || h.slot(now))
                        .map(|h| x86sim_hubapi::Hold { holder: h.who.holder.clone(), state: h.state(now).into() }),
                };
                serde_json::to_value(p).unwrap_or_default()
            })
            .collect();
        let mut c = self.phones_cache.lock().unwrap();
        *c = (Some(Instant::now()), Value::Array(v));
        c.1.clone()
    }

    /// A link for one device also shows its partner in its phone's active pair (a watch beside its iPhone)
    fn visible(&self, g: &Grant, id: &str) -> bool {
        g.phone.as_deref().is_none_or(|p| p == id || self.partner(p).as_deref() == Some(id))
    }

    /// The folder of a device's partner in its phone's active pair (from the cached device list)
    fn partner(&self, id: &str) -> Option<String> {
        let all = self.phones();
        let me = all.as_array()?.iter().find(|p| p["id"] == id)?;
        me["pair"]["peer"].as_str().map(String::from)
    }

    /// A link's label without "link:" (who an MCP session is)
    pub fn link_label(&self, token: &str) -> Option<String> {
        self.tokens.lock().unwrap().iter().find(|r| ct_eq(&r.token, token)).map(|r| r.label.trim_start_matches("link:").to_string())
    }

    pub(crate) fn try_mint(&self, role: Role, phone: Option<String>, ttl_s: Option<u64>, label: &str) -> std::io::Result<TokenRec> {
        let r = TokenRec { token: random_token(), role, phone, expires: ttl_s.map(|t| now_s().saturating_add(t)), label: format!("link:{label}") };
        self.tokens.lock().unwrap().push(r.clone());
        if let Err(e) = self.write_state() {
            self.tokens.lock().unwrap().retain(|x| !ct_eq(&x.token, &r.token));
            return Err(e);
        }
        Ok(r)
    }

    #[cfg(test)]
    pub(crate) fn mint(&self, role: Role, phone: Option<String>, ttl_s: Option<u64>, label: &str) -> TokenRec {
        self.try_mint(role, phone, ttl_s, label).expect("test mint")
    }

    fn urls_for(&self, token: &str, phone: Option<&str>) -> Vec<Value> {
        super::urls_json(super::urls(&self.state(), token, phone))
    }
}

/// Open connections: in all and per address (MAX_CONNS, MAX_CONNS_PEER)
#[derive(Default)]
pub struct Conns {
    total: AtomicUsize,
    peers: Mutex<HashMap<std::net::IpAddr, usize>>,
}

/// One connection's slot, given back when dropped
pub struct Slot<'a>(&'a Conns, std::net::IpAddr);

impl Conns {
    pub fn enter(&self, ip: std::net::IpAddr) -> Option<Slot<'_>> {
        let mut p = self.peers.lock().unwrap();
        let n = p.get(&ip).copied().unwrap_or(0);
        if self.total.load(Ordering::Relaxed) >= MAX_CONNS || (!ip.is_loopback() && n >= MAX_CONNS_PEER) {
            return None;
        }
        self.total.fetch_add(1, Ordering::Relaxed);
        p.insert(ip, n + 1);
        Some(Slot(self, ip))
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let mut p = self.0.peers.lock().unwrap();
        if let Some(n) = p.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                p.remove(&self.1);
            }
        }
        self.0.total.fetch_sub(1, Ordering::Relaxed);
    }
}

pub fn run(srv: Arc<Server>, listener: TcpListener) {
    let conns: &'static Conns = Box::leak(Box::default());
    for c in listener.incoming() {
        if srv.stop.load(Ordering::Relaxed) {
            break;
        }
        let Ok(s) = c else { continue };
        let peer = s.peer_addr().unwrap_or_else(|_| "0.0.0.0:0".parse().unwrap());
        // over the limit: closed at once (dropped), no thread
        let Some(slot) = conns.enter(peer.ip()) else { continue };
        let srv = srv.clone();
        std::thread::spawn(move || {
            let _slot = slot;
            handle(&srv, s, peer);
        });
    }
}

fn handle(srv: &Arc<Server>, mut s: TcpStream, peer: SocketAddr) {
    let _ = s.set_nodelay(true);
    let Some(mut req) = read_req(&mut s, peer) else { return };
    let p = req.path.clone();
    tracing::debug!(%peer, "{} {p}", req.method);
    // static files: the page itself carries no data, the token check comes with the API / socket
    match p.as_str() {
        "/" | "/index.html" => {
            // no inline script or style at all; 'wasm-unsafe-eval' lets the page compile its WebAssembly (and nothing else)
            let mut extra = vec![("Content-Security-Policy", "default-src 'self'; img-src 'self' blob: data:; media-src 'self' blob:; connect-src 'self' ws: wss:; style-src 'self'; script-src 'self' 'wasm-unsafe-eval'; worker-src 'self' blob:; frame-ancestors 'none'; base-uri 'none'; form-action 'self'".to_string())];
            // the token moves into a cookie (SameSite=Strict, HttpOnly) so the page's later requests carry it
            if let (Some(t), Some(_)) = (req.query.get("t"), srv.grant(&req)) {
                extra.push(token_cookie(&req, t));
            }
            return respond(&mut s, 200, "text/html; charset=utf-8", &extra, web_file("/index.html").map(|f| f.1).unwrap_or_default());
        }
        "/favicon.ico" => return respond(&mut s, 204, "image/x-icon", &[], b""),
        _ => {}
    }
    // the page's other files (no data in them: the token check comes with the API / socket); the big ones gzip-
    // compressed once for browsers that take it
    if let Some((key, data)) = web_file(&p) {
        static PACKED: Mutex<Vec<(&'static str, &'static [u8])>> = Mutex::new(Vec::new());
        let accepts = req.headers.get("accept-encoding").is_some_and(|a| a.split(',').any(|e| e.trim().starts_with("gzip")));
        if accepts && data.len() > 4096 {
            let z = {
                let mut g = PACKED.lock().unwrap();
                match g.iter().find(|(k, _)| *k == key) {
                    Some((_, z)) => *z,
                    None => {
                        let z = gz(data);
                        g.push((key, z));
                        z
                    }
                }
            };
            return respond(&mut s, 200, content_type(&p), &[("Content-Encoding", "gzip".to_string()), ("Vary", "Accept-Encoding".to_string())], z);
        }
        return respond(&mut s, 200, content_type(&p), &[], data);
    }
    // MCP for agents elsewhere (mcphttp/): its own token rules, no X-X86sim header (an MCP client sends none)
    if p == "/mcp" || p.starts_with("/mcp/") {
        return super::mcphttp::handle(srv, s, req);
    }
    // OAuth for MCP clients that sign in (claude.ai, ChatGPT ...): discovery, registration, consent, tokens
    if p.starts_with("/.well-known/oauth-") || p.starts_with("/oauth/") {
        return super::mcphttp::oauth::handle(srv, s, req);
    }
    let Some(g) = srv.grant(&req) else {
        return error(&mut s, 401, "a token is needed: open the link x86sim serve printed (…?t=…)");
    };
    // Web Inspector (inspect.rs): its pages, frontend files and sockets, control role only
    if super::inspect::wants(&p) {
        return super::inspect::handle(s, req, g);
    }
    // a page elsewhere can't post here: state changes need our header (a cross-origin request with it is preflighted
    // and refused) or a WebSocket from our own origin
    if req.method == "POST" && !req.headers.contains_key("x-x86sim") {
        return error(&mut s, 403, "missing X-X86sim header");
    }
    let seg: Vec<&str> = p.trim_matches('/').split('/').collect();
    let control = g.role == Role::Control;
    // server-wide: tunnels, the main tokens, links. A link (however broad) never manages the server or other links
    let owner = control && g.owner;
    // a big body (an app to install) only for the owner, streamed to a file
    if req.big > 0 {
        if !owner {
            return error(&mut s, 403, "the server's owner only");
        }
        match stream_upload(&mut s, &mut req) {
            Ok(p) => req.upload = Some(p),
            Err(e) => return error(&mut s, 400, format!("upload: {e:#}")),
        }
    }
    // the hub: what the page manages on this machine (hub/mod.rs)
    if let Some((code, v)) = super::hub::handle(srv, &mut req, &g, &seg) {
        return json_resp(&mut s, code, &v);
    }
    match (req.method.as_str(), seg.as_slice()) {
        // Apple's iPhone Duo model for the 3D phone (duo3d.js), when this machine has it (devicemodel.rs): for the token's
        // holders only, never public (it is Apple's, from the user's own Xcode)
        ("GET", ["devicemodel", "duo"]) => match crate::devicemodel::duo_web() {
            Some(b) => respond(&mut s, 200, "application/octet-stream", &[], &b),
            None => respond(&mut s, 404, "text/plain", &[], b"no device model: x86sim account download-xcode"),
        },
        ("GET", ["api", "hub", "events"]) => {
            // Single multiplexed SSE state stream (Wave P / FEAT-P-BOOT).
            // Enforce strict phone/owner scoping matching `/api/phones` & MCP `Scope::Devices`.
            let mut parts: Vec<String> = Vec::new();
            if let Some(allowed_phone) = g.phone.as_deref() {
                parts.push(format!("phone={allowed_phone}"));
                let allowed = ["device.state", "device.logs", "device.net"];
                let requested = req.query.get("channels").map(String::as_str).unwrap_or("");
                let filtered: Vec<&str> = if requested.is_empty() {
                    allowed.to_vec()
                } else {
                    requested.split(',').map(str::trim).filter(|c| allowed.contains(c)).collect()
                };
                if filtered.is_empty() {
                    return error(&mut s, 403, "this link is scoped to device channels only");
                }
                parts.push(format!("channels={}", filtered.join(",")));
            } else {
                if let Some(phone) = req.query.get("phone").filter(|v| !v.is_empty()) {
                    parts.push(format!("phone={phone}"));
                }
                if let Some(ch) = req.query.get("channels").filter(|v| !v.is_empty()) {
                    if owner {
                        parts.push(format!("channels={ch}"));
                    } else {
                        let non_owner = ["phones", "device.state", "device.logs", "device.net"];
                        let filtered: Vec<&str> = ch.split(',').map(str::trim).filter(|c| non_owner.contains(c)).collect();
                        if filtered.is_empty() {
                            return error(&mut s, 403, "owner token required for hub state channels");
                        }
                        parts.push(format!("channels={}", filtered.join(",")));
                    }
                } else if !owner {
                    parts.push("channels=phones,device.state,device.logs,device.net".to_string());
                }
            }
            let query_str = (!parts.is_empty()).then(|| parts.join("&"));
            let last_id = req.headers.get("last-event-id").map(String::as_str);
            let _ = crate::share_sse::handle_sse_upgrade(
                &srv.sse_hub,
                &mut s,
                query_str.as_deref(),
                last_id,
                crate::share_sse::DEFAULT_KEEPALIVE,
                &srv.stop,
                &[],
            );
        }
        ("GET", ["api", "me"]) => {
            let server = json!({"started": srv.started, "version": env!("CARGO_PKG_VERSION")});
            let is_local = local_trusted(&req) && peer_uid(req.peer, req.local) == Some(unsafe { libc::getuid() });
            let me = x86sim_hubapi::Me {
                role: if control { "control".into() } else { "view".into() },
                phone: g.phone.clone(),
                expires: g.expires,
                local: is_local,
                owner,
                server,
                ..Default::default()
            };
            json_resp(&mut s, 200, &serde_json::to_value(me).unwrap_or_default())
        }
        ("GET", ["api", "phones"]) => {
            let all = srv.phones();
            let v: Vec<Value> = all.as_array().into_iter().flatten().filter(|p| srv.visible(&g, p["id"].as_str().unwrap_or(""))).cloned().collect();
            // (x86sim_hubapi::PhoneList)
            json_resp(&mut s, 200, &json!({"schema": 1, "phones": v}))
        }
        ("GET", ["api", "status"]) if owner => {
            let streams: Vec<Value> = video::streams()
                .into_iter()
                .map(|(k, st)| json!({"phone": k.phone, "codec": format!("{:?}", k.codec), "width": k.width, "quality": k.quality, "fps": k.fps, "screen": format!("{:?}", k.screen), "stats": st}))
                .collect();
            let mut st = serde_json::to_value(srv.state()).unwrap_or_default();
            st["control_token"] = Value::Null;
            st["view_token"] = Value::Null;
            json_resp(&mut s, 200, &json!({"server": st, "streams": streams, "available": tunnel::available()}))
        }
        // the host limits (crate::limits): their use for control links; the settings file, and changing it, the owner's
        ("GET", ["api", "limits"]) if control => match crate::limits::status() {
            Ok(st) => {
                let defaults: serde_json::Map<String, Value> = crate::limits::GLOBAL.iter().map(|(k, d, t)| (k.to_string(), json!({"default": d, "tip": t}))).collect();
                json_resp(&mut s, 200, &json!({"status": st, "config": if owner { Some(crate::limits::load_config()) } else { None }, "settings": defaults, "owner": owner}))
            }
            Err(e) => error(&mut s, 500, format!("{e:#}")),
        },
        ("POST", ["api", "limits"]) if owner => {
            let b: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let ch: std::collections::BTreeMap<String, Option<String>> = b.as_object().into_iter().flatten().map(|(k, v)| (k.clone(), v.as_str().map(|v| v.trim().to_string()))).collect();
            match crate::limits::save_config(&ch).and_then(|_| crate::limits::status()) {
                Ok(st) => json_resp(&mut s, 200, &json!({"status": st, "config": crate::limits::load_config()})),
                Err(e) => error(&mut s, 400, format!("{e:#}")),
            }
        }
        // a device's own caps (its launcher.json; "" = the host-wide default): read by control links, set by the owner
        ("GET", ["api", "phones", id, "limits"]) if control && srv.visible(&g, id) => {
            let Some(inst) = device(&mut s, id) else { return };
            json_resp(&mut s, 200, &device_limits(&inst, owner))
        }
        ("POST", ["api", "phones", id, "limits"]) if owner => {
            let Some(inst) = device(&mut s, id) else { return };
            let b: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let mut set = instance::load_settings(&inst.dir);
            for (k, f) in [("mem_max", &mut set.mem_max), ("cpu_quota", &mut set.cpu_quota), ("cpu_weight", &mut set.cpu_weight), ("io_max", &mut set.io_max), ("io_iops", &mut set.io_iops)] {
                if let Some(v) = b[k].as_str() {
                    let v = v.trim();
                    if !crate::limits::valid_value(v) {
                        return error(&mut s, 400, format!("{k}: {v:?} is not a size, number or percentage"));
                    }
                    *f = v.to_string();
                }
            }
            match instance::save_settings(&inst.dir, &set) {
                Ok(()) => json_resp(&mut s, 200, &device_limits(&inst, owner)),
                Err(e) => error(&mut s, 500, format!("{e:#}")),
            }
        }
        ("GET", ["api", "phones", id, what]) if srv.visible(&g, id) => {
            let Some(inst) = device(&mut s, id) else { return };
            match *what {
                "thumb.jpg" => {
                    let w: u32 = req.query.get("w").and_then(|v| v.parse().ok()).unwrap_or(240).clamp(64, 720);
                    let key = (inst.id.clone(), w);
                    let cached = srv.thumbs.lock().unwrap().get(&key).filter(|(t, _)| t.elapsed() < Duration::from_millis(900)).map(|(_, b)| b.clone());
                    let jpg = cached.or_else(|| {
                        let j = video::snapshot_jpeg(&inst, w, 70)?;
                        let mut t = srv.thumbs.lock().unwrap();
                        // stale ones go (a widths sweep otherwise kept hundreds of JPEGs a phone)
                        t.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(10));
                        t.insert(key, (Instant::now(), j.clone()));
                        Some(j)
                    });
                    match jpg {
                        Some(j) => respond(&mut s, 200, "image/jpeg", &[], &j),
                        None => respond(&mut s, 204, "image/jpeg", &[], b""),
                    }
                }
                // ?marks=all|actionable: every element outlined with its @ref (marks.rs), in points
                "screenshot.png" if req.query.get("marks").and_then(|m| crate::marks::Marks::parse(m)).is_some() => {
                    let m = req.query.get("marks").and_then(|m| crate::marks::Marks::parse(m)).unwrap_or(crate::marks::Marks::All);
                    match crate::marks::marked(&inst, m, inst.scale.round().max(1.0) as u32, false) {
                        Ok((png, ..)) => {
                            let name = format!("{}-{}-marks.png", inst.name.replace(|c: char| !c.is_ascii_alphanumeric(), "-"), now_s());
                            respond(&mut s, 200, "image/png", &[("Content-Disposition", format!("attachment; filename=\"{name}\""))], &png)
                        }
                        Err(e) => error(&mut s, 409, format!("{e:#}")),
                    }
                }
                "screenshot.png" => match video::snapshot_png(&inst) {
                    Some(png) => {
                        let name = format!("{}-{}.png", inst.name.replace(|c: char| !c.is_ascii_alphanumeric(), "-"), now_s());
                        respond(&mut s, 200, "image/png", &[("Content-Disposition", format!("attachment; filename=\"{name}\""))], &png)
                    }
                    None => error(&mut s, 409, "no frame: is the device running?"),
                },
                // x86sim profile of the front app (or ?app=BUNDLEID) for ?secs (default 5, clamped 1..=60), as a download
                "profile.json" if control => {
                    let secs = clamp_profile_secs(req.query.get("secs").map(String::as_str));
                    let fmt = req.query.get("format").and_then(|f| crate::profile::Format::parse(f)).unwrap_or(crate::profile::Format::Speedscope);
                    match crate::profile::take(&inst, req.query.get("app").map(String::as_str), secs, fmt) {
                        Ok((name, body)) => {
                            let safe_name = sanitize_disposition_filename(&name);
                            respond(&mut s, 200, "application/json", &[("Content-Disposition", format!("attachment; filename=\"{safe_name}\""))], &body)
                        }
                        Err(e) => error(&mut s, 409, format!("{e:#}")),
                    }
                }
                // the device page's panels (device.rs): the overview and Performance for anyone who sees the device,
                // logs and settings for control links
                "detail" => answer(&mut s, srv.devices.detail(&inst)),
                "logs" if control => {
                    let after = req.query.get("after").and_then(|v| v.parse().ok()).unwrap_or(0);
                    let q = |k: &str| req.query.get(k).cloned().unwrap_or_default();
                    answer(&mut s, srv.devices.logs(&inst, after, &q("group"), &q("q")))
                }
                "features" if control => answer(&mut s, srv.devices.features(&inst)),
                "simulate" if control => answer(&mut s, srv.devices.simulate(&inst)),
                "gpu" if control => answer(&mut s, srv.devices.gpu(&inst)),
                _ => error(&mut s, 404, "not found"),
            }
        }
        ("POST", ["api", "phones", id, "features" | "simulate" | "gpu" | "restart"]) if control && srv.visible(&g, id) => {
            let Some(inst) = device(&mut s, id) else { return };
            let b: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let r = match seg[3] {
                "features" => srv.devices.set_feature(&inst, &b),
                "simulate" => srv.devices.set_simulate(&inst, &b),
                "gpu" => srv.devices.set_gpu(&inst, &b),
                _ => srv.devices.restart(&inst),
            };
            srv.forget_phones();
            answer(&mut s, r)
        }
        // pairing (crate::pairs, as x86sim pair / MCP sim_pair): links that drive every device. Booted devices whose
        // pairing changed restart in the background (pairs::apply)
        ("POST", ["api", "phones", id, act @ ("pair" | "unpair" | "pair_activate" | "pair_set" | "pair_apply")]) if control && g.phone.is_none() => {
            let Some(inst) = device(&mut s, id) else { return };
            let b: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let r = pair_action(&inst, act, &b);
            srv.forget_phones();
            result(&mut s, r, 400)
        }
        // its holder and the queue (crate::queue): the owner parks a device or takes it back, keeps one from ever
        // being given to a waiter, and moves a waiter to the front or out
        ("POST", ["api", "phones", id, act @ ("park" | "unpark" | "keep" | "unkeep")]) if owner => {
            let Some(inst) = device(&mut s, id) else { return };
            let r = match *act {
                "park" | "unpark" => crate::queue::park(&inst.dir, None, *act == "park"),
                _ => crate::queue::keep(&inst.dir, *act == "keep"),
            };
            srv.forget_phones();
            result(&mut s, r.map(|h| json!({"holder": h.who.holder, "state": h.state(crate::limits::now())})), 400)
        }
        ("POST", ["api", "queue", ticket, act @ ("front" | "cancel")]) if owner => result(&mut s, crate::queue::steer(ticket, *act == "front").map(|_| json!({"ok": true})), 400),
        ("POST", ["api", "phones", id, act]) if control && srv.visible(&g, id) => {
            let Some(inst) = device(&mut s, id) else { return };
            let r = match *act {
                // a device started here is the hub's: its lease runs while its screen is watched (hub tick)
                "start" => {
                    let off = !crate::limits::running_devices().contains_key(&crate::devlife::realpath(&inst.dir).display().to_string());
                    crate::sim::start_as(&inst.dir, 0, &crate::queue::Who::hub()).and_then(|pid| {
                        if off {
                            crate::queue::started(&inst.dir, crate::queue::Who::hub())?;
                        }
                        Ok(json!({"starting": true, "pid": pid}))
                    })
                }
                "stop" => {
                    // a stop waits for the phone to go down: answer at once
                    let dir = inst.dir.clone();
                    std::thread::spawn(move || {
                        let _ = crate::sim::stop(&dir);
                    });
                    Ok(json!({"stopping": true}))
                }
                _ => Err(anyhow::anyhow!("unknown action")),
            };
            srv.forget_phones();
            result(&mut s, r, 400)
        }
        // MCP over HTTP: the sessions now and the audit log's tail (mcphttp/)
        ("GET", ["api", "mcp", "sessions"]) if owner => json_resp(&mut s, 200, &Value::Array(srv.mcp.list())),
        ("GET", ["api", "mcp", "audit"]) if owner => {
            let n = req.query.get("n").and_then(|n| n.parse().ok()).unwrap_or(200usize).min(2000);
            json_resp(&mut s, 200, &json!({"entries": super::mcphttp::audit::tail(n), "path": super::mcphttp::audit::path()}))
        }
        // new main tokens (links stay): what the old ones opened ends
        ("POST", ["api", "tokens", "rotate"]) if owner => {
            let (prev, old): (Vec<TokenRec>, Vec<String>) = {
                let mut toks = srv.tokens.lock().unwrap();
                let prev = toks.clone();
                let mut old = vec![];
                for r in toks.iter_mut().filter(|r| r.label == "control" || r.label == "view") {
                    old.push(std::mem::replace(&mut r.token, random_token()));
                }
                (prev, old)
            };
            if let Err(e) = srv.write_state() {
                *srv.tokens.lock().unwrap() = prev;
                return error(&mut s, 500, format!("failed to persist rotated tokens: {e}"));
            }
            for t in &old {
                srv.mcp.end_token(t);
            }
            json_resp(&mut s, 200, &json!({"rotated": old.len()}))
        }
        ("GET", ["api", "links"]) if owner => {
            let toks = srv.tokens.lock().unwrap();
            // an agent link (MCP) shows as one
            let v: Vec<Value> = toks
                .iter()
                .filter(|r| r.label.starts_with("link:"))
                .map(|r| {
                    let role = match agent_kind(&r.label) {
                        Some(super::AgentKind::Full) => json!("agent"),
                        Some(super::AgentKind::Devices) => json!("agent-devices"),
                        None => json!(r.role),
                    };
                    let id_short: String = r.token.chars().take(6).collect();
                    json!({"id": id_short, "role": role, "phone": r.phone, "expires": r.expires, "label": r.label})
                })
                .collect();
            json_resp(&mut s, 200, &Value::Array(v))
        }
        ("POST", ["api", "links"]) if owner => {
            let b: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let role = if matches!(b["role"].as_str(), Some("control" | "agent" | "agent-devices")) { Role::Control } else { Role::View };
            // an agent link: MCP at /mcp. Full: every device and tool, as the owner (never limited to a device, which
            // its tools could not keep to); devices-only (mcphttp/scope.rs): the device tools, optionally one device
            let agent = match b["role"].as_str() {
                Some("agent") => Some(super::AgentKind::Full),
                Some("agent-devices") => Some(super::AgentKind::Devices),
                _ => None,
            };
            if agent == Some(super::AgentKind::Full) && (g.phone.is_some() || b["phone"].as_str().is_some_and(|p| !p.is_empty())) {
                return error(&mut s, 400, "a full agent link is for every device: no phone (a devices-only link can be limited to one)");
            }
            // a phone named by its name or folder is stored as its id (what visible() compares with)
            let phone = match g.phone.clone().or_else(|| b["phone"].as_str().filter(|p| !p.is_empty()).map(String::from)) {
                Some(p) => match instance::find(&p) {
                    Some(i) => Some(i.id),
                    None => return error(&mut s, 404, "no such device"),
                },
                None => None,
            };
            let mut ttl = b["ttl_s"].as_u64().filter(|t| *t > 0).unwrap_or(3600).min(30 * 86400);
            // a link never outlives the token that made it
            if let Some(e) = g.expires {
                ttl = ttl.min(e.saturating_sub(now_s()));
            }
            let ttl = Some(ttl);
            let label = b["label"].as_str().unwrap_or("");
            if let Some(k) = agent {
                let (pre, name) = match k {
                    super::AgentKind::Full => (super::mcphttp::AGENT_LABEL, "agent"),
                    super::AgentKind::Devices => (super::mcphttp::AGENT_DEVICES_LABEL, "agent-devices"),
                };
                let r = match srv.try_mint(role, phone.clone(), ttl, &format!("{pre}{label}")) {
                    Ok(r) => r,
                    Err(e) => return error(&mut s, 500, format!("failed to persist link token: {e}")),
                };
                let urls = super::urls_json(super::mcp_urls(&srv.state()));
                return json_resp(&mut s, 200, &json!({"role": name, "phone": r.phone, "expires": r.expires, "token": r.token, "urls": urls}));
            }
            let r = match srv.try_mint(role, phone.clone(), ttl, label) {
                Ok(r) => r,
                Err(e) => return error(&mut s, 500, format!("failed to persist link token: {e}")),
            };
            json_resp(&mut s, 200, &json!({"role": r.role, "phone": r.phone, "expires": r.expires, "token": r.token, "urls": srv.urls_for(&r.token, phone.as_deref())}))
        }
        ("POST", ["api", "links", "revoke"]) if owner => {
            let b: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let id = b["id"].as_str().unwrap_or("");
            // a link's id (its token's first 6 characters, as GET /api/links lists it) or "all": "" matched every link
            if id != "all" && !(id.len() >= 6 && id.bytes().all(|c| c.is_ascii_hexdigit())) {
                return error(&mut s, 400, "id: a link id (6+ hex characters) or \"all\"");
            }
            let (prev, gone, n) = {
                let mut toks = srv.tokens.lock().unwrap();
                let prev = toks.clone();
                let before = toks.len();
                let gone: Vec<String> = toks.iter().filter(|r| r.label.starts_with("link:") && (r.token.starts_with(id) || id == "all")).map(|r| r.token.clone()).collect();
                toks.retain(|r| !gone.contains(&r.token));
                let n = before - toks.len();
                (prev, gone, n)
            };
            if let Err(e) = srv.write_state() {
                *srv.tokens.lock().unwrap() = prev;
                return error(&mut s, 500, format!("failed to persist token revocation: {e}"));
            }
            // an agent link's MCP sessions end now, not at the next sweep
            for t in &gone {
                srv.mcp.end_token(t);
            }
            super::mcphttp::oauth::forget_tokens(&gone);
            json_resp(&mut s, 200, &json!({"revoked": n}))
        }
        ("GET", ["api", "urls"]) if owner => {
            srv.adopt_tailscale();
            let st = srv.state();
            let tok = match req.query.get("role").map(String::as_str) {
                Some("view") => st.view_token,
                _ => st.control_token,
            };
            json_resp(&mut s, 200, &json!({"urls": srv.urls_for(&tok, req.query.get("phone").map(String::as_str)), "tunnels": st.tunnels, "available": tunnel::available()}))
        }
        ("POST", ["api", "tunnel"]) if owner => {
            let b: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let Some(kind) = b["kind"].as_str().and_then(Kind::parse) else { return error(&mut s, 400, "kind: tailscale, funnel or cloudflared") };
            if b["on"].as_bool() == Some(false) {
                srv.remove_tunnel(&kind);
                json_resp(&mut s, 200, &json!({"kind": kind, "state": "stopped"}))
            } else {
                let info = srv.add_tunnel(kind);
                json_resp(&mut s, 200, &info)
            }
        }
        ("GET", ["api", "qr.svg"]) => match super::qr_svg(req.query.get("text").map(String::as_str).unwrap_or("")) {
            Some(svg) => respond(&mut s, 200, "image/svg+xml", &[], svg.as_bytes()),
            None => error(&mut s, 400, "too long for a QR code"),
        },
        ("GET", ["ws", id]) if srv.visible(&g, id) => {
            let Some(inst) = device(&mut s, id) else { return };
            // the socket must come from this page's own origin (a token in the URL could be replayed by another site's
            // script otherwise, a local browser has no token at all)
            if !socket_origin_ok(&req) {
                return error(&mut s, 403, "cross-origin socket");
            }
            let Some(key) = req.headers.get("sec-websocket-key") else { return error(&mut s, 400, "not a websocket") };
            let resp = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n", ws::accept_key(key));
            if s.write_all(resp.as_bytes()).is_err() {
                return;
            }
            session(srv, s, inst, g, &req.query);
        }
        // the Accessibility Inspector (axapi.rs)
        (_, ["api", "phones", id, "ax", what]) if srv.visible(&g, id) => {
            let Some(inst) = device(&mut s, id) else { return };
            let (code, v) = super::axapi::handle(&req, &inst, what, control);
            json_resp(&mut s, code, &v)
        }
        // the Network section (netapi.rs)
        (_, ["api", "phones", id, "net", what]) if srv.visible(&g, id) => {
            let Some(inst) = device(&mut s, id) else { return };
            let (code, v) = super::netapi::handle(&req, &inst, what, control);
            json_resp(&mut s, code, &v)
        }
        _ => json_resp(&mut s, if owner { 404 } else { 403 }, &json!({"error": "not found or not allowed"})),
    }
}

/// A pairing action from the page on device `inst`: pair {watch: folder | "new", together?}, unpair {pair?},
/// pair_activate {pair?}, pair_set {pair?, together}, pair_apply. `pair` defaults to the device's own (a watch's, a
/// phone's active one). Then the booted devices whose pairing changed restart, in the background.
fn pair_action(inst: &Instance, act: &str, b: &Value) -> anyhow::Result<Value> {
    use crate::pairs;
    let pick = || -> anyhow::Result<pairs::Pair> {
        match b["pair"].as_str().filter(|p| !p.is_empty()) {
            Some(p) => pairs::find(p).ok_or_else(|| anyhow::anyhow!("no pair {p}")),
            None => pairs::resolve(&inst.id),
        }
    };
    let mut touched: Vec<String> = vec![inst.udid.clone()];
    let mut out = match act {
        "pair" => {
            let (phone, watch_key) = if inst.platform == "watchos" {
                (instance::find(b["phone"].as_str().unwrap_or("")).ok_or_else(|| anyhow::anyhow!("phone: no such device"))?, Some(inst.id.clone()))
            } else {
                (inst.clone(), b["watch"].as_str().filter(|w| !w.is_empty() && *w != "new").map(String::from))
            };
            let (w, id) = match watch_key {
                Some(k) => {
                    let w = instance::find(&k).ok_or_else(|| anyhow::anyhow!("watch: no such device"))?;
                    let id = pairs::pair(&w, &phone)?;
                    (w, id)
                }
                None => pairs::create_watch_for(&phone, b["name"].as_str())?,
            };
            if b["together"].as_bool() == Some(false) {
                pairs::set_together(&id, false)?;
            }
            touched = vec![w.udid.clone(), phone.udid.clone()];
            json!({"pair": id, "watch": w.id, "phone": phone.id})
        }
        "unpair" | "pair_activate" => {
            let p = pick()?;
            if act == "unpair" {
                pairs::unpair(&p.id)?;
            } else {
                pairs::activate(&p.id)?;
            }
            touched = vec![p.watch.clone(), p.phone.clone()];
            touched.extend(pairs::list().into_iter().filter(|o| o.phone == p.phone).map(|o| o.watch));
            json!({"pair": p.id})
        }
        "pair_set" => {
            let p = pick()?;
            let on = b["together"].as_bool().ok_or_else(|| anyhow::anyhow!("together: boolean required"))?;
            pairs::set_together(&p.id, on)?;
            return Ok(json!({"pair": p.id, "together": on}));
        }
        _ => {
            if let Ok(p) = pairs::resolve(&inst.id) {
                touched.extend([p.watch, p.phone]);
            }
            json!({})
        }
    };
    let pending: Vec<String> = pairs::pending_devices(&touched.iter().map(String::as_str).collect::<Vec<_>>()).into_iter().map(|i| i.name).collect();
    let apply = b["apply"].as_bool() != Some(false);
    if apply && !pending.is_empty() {
        std::thread::spawn(move || {
            let t: Vec<&str> = touched.iter().map(String::as_str).collect();
            if let Err(e) = pairs::apply(&t) {
                tracing::warn!("restarting for the pairing: {e:#}");
            }
        });
    }
    out["restarting"] = json!(if apply { pending } else { vec![] });
    Ok(out)
}

/// A device's own caps and the host-wide defaults they fall back to
fn device_limits(inst: &instance::Instance, owner: bool) -> Value {
    let set = instance::load_settings(&inst.dir);
    let cfg = crate::limits::load_config();
    let dflt = |k: &str| cfg.get(k).cloned().or_else(|| crate::limits::GLOBAL.iter().find(|g| g.0 == k).map(|g| g.1.to_string())).unwrap_or_default();
    json!({"mem_max": set.mem_max, "cpu_quota": set.cpu_quota, "cpu_weight": set.cpu_weight, "io_max": set.io_max, "io_iops": set.io_iops,
           "defaults": {"mem_max": dflt("X86SIM_MEM_MAX"), "cpu_quota": dflt("X86SIM_CPU_QUOTA"), "cpu_weight": dflt("X86SIM_CPU_WEIGHT"), "io_max": dflt("X86SIM_IO_MAX"), "io_iops": "4000"},
           "owner": owner})
}

/// One viewer's socket: video out (from the shared stream), input in (control role only), phone state changes out
fn session(srv: &Arc<Server>, s: TcpStream, inst: Instance, g: Grant, q: &HashMap<String, String>) {
    let codec = if q.get("codec").map(String::as_str) == Some("jpeg") { Codec::Jpeg } else { Codec::H264 };
    let mut width = q.get("w").and_then(|v| v.parse::<u32>().ok()).unwrap_or(720).clamp(160, 2048) / 16 * 16;
    let quality = q.get("q").and_then(|v| v.parse::<u8>().ok()).unwrap_or(1).min(2);
    let fps = q.get("fps").and_then(|v| v.parse::<u32>().ok()).unwrap_or(60).clamp(5, 120);
    // a two-screen phone drawn in 3D (duo3d.js): both screens, the inner one as kind 1 / 2, the outer one as
    // video::OUTER + 1 / 2, each at its own width (`w`, `w2`)
    let both = q.get("duo").map(String::as_str) == Some("1") && inst.inner.is_some();
    let mut width2 = q.get("w2").and_then(|v| v.parse::<u32>().ok()).unwrap_or(width / 2).clamp(160, 2048) / 16 * 16;
    // Disable Nagle's algorithm so interactive frames, pongs, and small control messages leave immediately.
    let _ = s.set_nodelay(true);
    // 200ms headroom at 60 FPS so brief browser GC/tab jitter does not trigger H.264 IDR keyframe storms.
    let (tx, rx) = mpsc::sync_channel::<Out>(if both { 20 } else { 12 });
    // Control messages (hello/state/pong/error/close) travel on their own bounded channel and never
    // block the input-reader loop even if a backgrounded browser tab stalls video writes (darwinkit#48).
    let (ctrl_tx, ctrl_rx) = mpsc::sync_channel::<Out>(32);
    let Ok(w) = s.try_clone() else { return };
    let shutdown_sock = s.try_clone().ok();
    let _ = w.set_write_timeout(Some(Duration::from_secs(10)));
    // sound has its own queue (100 ms of 10 ms packets) and writer: it goes out between video frames, never behind a
    // queue of them, and a slow socket loses sound packets on their own
    let w = Arc::new(Mutex::new(w));
    let (atx, arx) = mpsc::sync_channel::<Out>(10);
    let aw = w.clone();
    let audio_writer = std::thread::spawn(move || {
        for m in arx {
            if let Out::Bin(b) = m {
                if ws::write(&mut *aw.lock().unwrap(), 2, &b).is_err() {
                    break;
                }
            }
        }
    });
    let cw = w.clone();
    let ctrl_writer = std::thread::spawn(move || {
        for m in ctrl_rx {
            let mut g = cw.lock().unwrap();
            let mut w: &mut TcpStream = &mut g;
            let r = match m {
                Out::Text(t) => ws::write(&mut w, 1, t.as_bytes()),
                Out::Pong(p) => ws::write(&mut w, 0xa, &p),
                Out::Bin(b) => ws::write(&mut w, 2, &b),
                Out::Close => {
                    let _ = ws::write(&mut w, 8, &[]);
                    break;
                }
                Out::Video(p, _) => ws::write(&mut w, 2, &p),
            };
            if r.is_err() {
                let _ = w.shutdown(std::net::Shutdown::Both);
                break;
            }
        }
    });
    let writer = std::thread::spawn(move || {
        for m in rx {
            let mut g = w.lock().unwrap();
            let mut w: &mut TcpStream = &mut g;
            let r = match m {
                Out::Video(p, _) => ws::write(&mut w, 2, &p),
                Out::Bin(b) => ws::write(&mut w, 2, &b),
                Out::Text(t) => ws::write(&mut w, 1, t.as_bytes()),
                Out::Pong(p) => ws::write(&mut w, 0xa, &p),
                Out::Close => {
                    let _ = ws::write(&mut w, 8, &[]);
                    break;
                }
            };
            if r.is_err() {
                let _ = w.shutdown(std::net::Shutdown::Both);
                break;
            }
        }
    });
    let send_ctrl = |msg: Out| -> bool {
        !matches!(ctrl_tx.try_send(msg), Err(mpsc::TrySendError::Disconnected(_)))
    };
    let control = g.role == Role::Control;
    // running: the phone's launchd_sim is up and its ring holds a frame of this boot. A ring outlives its phone (a phone
    // that stopped, crashed or is rebooting leaves its last frame there), so frames alone said "running" for an off phone.
    let running = |inst: &Instance| {
        let Some(boot) = srv.devices.statuses().into_iter().find(|s| s.id == inst.id).filter(|s| s.phase != instance::Phase::Off).and_then(|s| s.boot_time) else { return false };
        let fresh = |r: &std::path::Path| crate::ring::Ring::new(r).slots().iter().any(|s| s.1 as f64 / 1e9 >= boot - 2.0);
        fresh(&inst.ring) || inst.inner.as_ref().is_some_and(|d| fresh(&d.ring))
    };
    let state = |inst: &Instance| json!({"t": "state", "orientation": inst.orientation(), "hinge": inst.hinge(), "inner_active": inst.inner_active(), "running": running(inst)});
    let _ = send_ctrl(Out::Text(
        json!({"t": "hello", "role": g.role, "phone": inst.id, "name": inst.name, "model": inst.model, "platform": inst.platform, "corner": inst.corner, "two_screens": inst.inner.is_some(),
               "codec": if codec == Codec::H264 { "h264" } else { "jpeg" }, "expires": g.expires, "audio": true, "build": web_build(), "poses": hid::HINGE_POSES.iter().map(|p| json!({"key": p.key, "label": p.label, "angle": p.angle, "orientation": p.orientation})).collect::<Vec<_>>()})
        .to_string(),
    ));
    let key = |screen, width| StreamKey { phone: inst.id.clone(), codec, width, quality, fps, screen };
    let (mut streamer, mut sub) = video::join(&inst, key(if both { Screen::Inner } else { Screen::Auto }, width), tx.clone());
    let mut outer = both.then(|| video::join(&inst, key(Screen::Outer, width2), tx.clone()));
    let mut r = s;
    let _ = r.set_read_timeout(Some(Duration::from_millis(if inst.inner.is_some() { 250 } else { 1000 })));
    let mut input = Input::new(&inst);
    // the phone's sound once the page asks for it ({"t": "audio", "on": true, "codec": "opus" | "pcm"}), the viewer's
    // microphone once it sends one (control role)
    let mut sound: Option<(Arc<audio::Audio>, u64)> = None;
    let mut mic: Option<(Arc<audio::Audio>, u64)> = None;
    static MIC_IDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1 << 40);
    let mut last_state = Value::Null;
    let mut last_check = Instant::now() - Duration::from_secs(5);
    let mut graceful_close = false;
    loop {
        // a two-screen phone's hinge is drawn as it moves: its state is looked at more often
        if last_check.elapsed() >= Duration::from_millis(if inst.inner.is_some() { 250 } else { 900 }) {
            last_check = Instant::now();
            let st = state(&inst);
            if st != last_state {
                last_state = st.clone();
                srv.sse_hub.publish(crate::share_sse::SseChannel::DeviceState(inst.id.clone()), st.clone(), true);
                if !send_ctrl(Out::Text(st.to_string())) {
                    break;
                }
            }
            // expired, or revoked since the socket opened: the session ends
            if !srv.still_valid(&g) {
                let _ = send_ctrl(Out::Text(json!({"t": if g.expires.is_some_and(|e| e <= now_s()) { "expired" } else { "revoked" }}).to_string()));
                graceful_close = true;
                break;
            }
        }
        match ws::read(&mut r) {
            Ok(ws::Msg::Text(t)) => {
                let Ok(v) = serde_json::from_str::<Value>(&t) else { continue };
                match v["t"].as_str() {
                    Some("key-frame") => {
                        // {"s": "outer"}: the outer screen's stream of a both-screens socket
                        match (&outer, v["s"].as_str()) {
                            (Some((o, _)), Some("outer")) => o.request_key(),
                            _ => streamer.request_key(),
                        }
                    }
                    Some("ping") => {
                        let _ = send_ctrl(Out::Text(json!({"t": "pong", "c": v["c"]}).to_string()));
                    }
                    Some("resize") => {
                        // In-band WebSocket resize (Wave P / FEAT-P-BOOT): swap encoder width without reconnecting.
                        if let Some((new_w, new_w2_opt)) = crate::share_sse::parse_ws_resize_msg(&v) {
                            if new_w != width {
                                width = new_w;
                                streamer.leave(sub);
                                let (ns, nsub) = video::join(&inst, key(if both { Screen::Inner } else { Screen::Auto }, width), tx.clone());
                                streamer = ns;
                                sub = nsub;
                            }
                            if both {
                                if let Some(new_w2) = new_w2_opt.filter(|&w| w != width2) {
                                    width2 = new_w2;
                                    if let Some((o, id)) = outer.take() {
                                        o.leave(id);
                                    }
                                    outer = Some(video::join(&inst, key(Screen::Outer, width2), tx.clone()));
                                }
                            }
                        }
                    }
                    Some("audio") => {
                        if let Some((a, id)) = sound.take() {
                            a.leave(id);
                        }
                        if v["on"].as_bool() == Some(true) {
                            let c = if v["codec"].as_str() == Some("pcm") { audio::Codec::Pcm } else { audio::Codec::Opus };
                            sound = Some(audio::join(&inst, atx.clone(), c));
                        }
                    }
                    Some("mic") if control => {
                        if v["on"].as_bool() != Some(true) {
                            if let Some((a, id)) = mic.take() {
                                a.mic_off(id);
                            }
                        }
                    }
                    _ if control => {
                        if let Err(e) = input.handle(&v) {
                            let _ = send_ctrl(Out::Text(json!({"t": "error", "error": e}).to_string()));
                        }
                    }
                    _ => {
                        let _ = send_ctrl(Out::Text(json!({"t": "error", "error": "this link can only watch"}).to_string()));
                    }
                }
            }
            Ok(ws::Msg::Binary(b)) if control && b.first() == Some(&audio::KIND_MIC) => {
                let (a, id) = mic.get_or_insert_with(|| (audio::get(&inst), MIC_IDS.fetch_add(1, Ordering::Relaxed)));
                a.mic(*id, &b[1..]);
            }
            Ok(ws::Msg::Ping(p)) => {
                let _ = send_ctrl(Out::Pong(p));
            }
            Ok(ws::Msg::Close) => {
                graceful_close = true;
                break;
            }
            Ok(_) => {}
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(_) => break,
        }
    }
    input.release();
    streamer.leave(sub);
    if let Some((o, id)) = &outer {
        o.leave(*id);
    }
    if let Some((a, id)) = sound.take() {
        a.leave(id);
    }
    if let Some((a, id)) = mic.take() {
        a.mic_off(id);
    }
    drop(atx);
    drop(tx);
    if graceful_close {
        let _ = ctrl_tx.try_send(Out::Close);
    } else if let Some(ref sh) = shutdown_sock {
        let _ = sh.shutdown(std::net::Shutdown::Both);
    }
    drop(ctrl_tx);
    let _ = ctrl_writer.join();
    if let Some(sh) = shutdown_sock {
        let _ = sh.shutdown(std::net::Shutdown::Both);
    }
    let _ = audio_writer.join();
    let _ = writer.join();
}

/// Input from a browser to the phone (the launcher viewer's rules: touches upright, turned to the panel; the edge rule)
struct Input {
    inst: Instance,
    hid: Hid,
    orient: u32,
    size: (u32, u32),
    down_buttons: Vec<String>,
    down_keys: Vec<u32>,
}

const BUTTONS: [&str; 14] = ["home", "lock", "side", "volup", "voldown", "siri", "action", "wallet", "playpause", "tv", "select", "menu", "back", "mute"];

impl Input {
    fn new(inst: &Instance) -> Input {
        let mut i = Input { inst: inst.clone(), hid: Hid::new(&inst.sock), orient: 0, size: inst.screen, down_buttons: vec![], down_keys: vec![] };
        i.aim();
        i
    }

    fn aim(&mut self) {
        let t = video::target(&self.inst, &mut self.orient);
        self.hid.display = t.display;
        self.hid.main_rot = t.main_rot;
        self.size = t.size;
    }

    /// Aims at the screen a touch names ("inner" / "outer": a two-screen phone drawn in 3D, x and y on that
    /// screen's picture as streamed by video::target_of), else at the one shown
    fn aim_at(&mut self, screen: Option<&str>) {
        let which = match screen {
            Some("inner") => Screen::Inner,
            Some("outer") => Screen::Outer,
            _ => return self.aim(),
        };
        if self.inst.inner.is_none() {
            return self.aim();
        }
        let t = video::target_of(&self.inst, which, &mut self.orient);
        self.hid.display = t.display;
        self.hid.main_rot = t.main_rot;
        self.size = t.size;
    }

    /// lets go of anything held when the viewer goes away (a closed tab must not leave a button pressed)
    fn release(&mut self) {
        for b in std::mem::take(&mut self.down_buttons) {
            self.hid.button(&b, false);
        }
        for k in std::mem::take(&mut self.down_keys) {
            self.hid.key(false, k);
        }
    }

    fn handle(&mut self, v: &Value) -> Result<(), String> {
        let f = |k: &str| v[k].as_f64().unwrap_or(0.0) as f32;
        let phase = |v: &Value| -> Result<&'static str, String> {
            match v["p"].as_str() {
                Some("down") => Ok("down"),
                Some("move") => Ok("move"),
                Some("up") => Ok("up"),
                _ => Err("p: down, move or up".into()),
            }
        };
        match v["t"].as_str().unwrap_or("") {
            "touch" => {
                let p = phase(v)?;
                if p == "down" {
                    self.aim_at(v["s"].as_str());
                }
                let (x, y) = (f("x"), f("y"));
                let edge = if p == "down" && v["edge"].as_bool() != Some(false) { hid::edge_at(x, y, self.size.0, self.size.1) } else { None };
                self.hid.touch(p, x, y, edge);
            }
            "touch2" => {
                let p = phase(v)?;
                if p == "down" {
                    self.aim_at(v["s"].as_str());
                }
                self.hid.touch2(p, f("x1"), f("y1"), f("x2"), f("y2"));
            }
            "key" => {
                let u = v["u"].as_u64().ok_or("u: HID usage")? as u32;
                if !(4..=0xe7).contains(&u) {
                    return Err("usage out of range".into());
                }
                let down = v["d"].as_bool().unwrap_or(true);
                self.down_keys.retain(|k| *k != u);
                if down {
                    self.down_keys.push(u);
                }
                self.hid.key(down, u);
            }
            "text" => {
                let s = v["s"].as_str().unwrap_or("");
                let mut skipped = 0;
                for c in s.chars().take(4000) {
                    match crate::keymap::us_stroke(c) {
                        Some(crate::keymap::Stroke { usage: u, shift: sh }) => {
                            if sh {
                                self.hid.key(true, 225);
                            }
                            self.hid.key(true, u);
                            self.hid.key(false, u);
                            if sh {
                                self.hid.key(false, 225);
                            }
                        }
                        None => skipped += 1,
                    }
                }
                if skipped > 0 {
                    return Err(format!("{skipped} characters have no key on a US keyboard and were left out"));
                }
            }
            "button" => {
                let n = v["n"].as_str().unwrap_or("");
                if !BUTTONS.contains(&n) {
                    return Err(format!("unknown button {n}"));
                }
                match v["d"].as_bool() {
                    Some(d) => {
                        self.down_buttons.retain(|b| b != n);
                        if d {
                            self.down_buttons.push(n.to_string());
                        }
                        self.hid.button(n, d);
                    }
                    None => {
                        let ms = v["ms"].as_u64().unwrap_or(100).min(10_000);
                        // Spawn bounded detached hold thread so a 10s hold never stalls the WS control loop.
                        static ACTIVE_HOLDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
                        if ACTIVE_HOLDS.fetch_add(1, std::sync::atomic::Ordering::AcqRel) < 8 {
                            let sock = self.hid.path.clone();
                            let btn = n.to_string();
                            let spawned = std::thread::Builder::new().name("ws-hid-hold".into()).spawn(move || {
                                struct Guard;
                                impl Drop for Guard {
                                    fn drop(&mut self) {
                                        ACTIVE_HOLDS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                                    }
                                }
                                let _g = Guard;
                                Hid::new(&sock).press_for(&btn, ms);
                            });
                            if spawned.is_err() {
                                ACTIVE_HOLDS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                                return Err("failed to spawn button hold".into());
                            }
                        } else {
                            ACTIVE_HOLDS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                            return Err("too many concurrent button holds".into());
                        }
                    }
                }
            }
            "crown" => self.hid.crown(f("d").clamp(-2000.0, 2000.0)),
            // the mouse wheel / touchpad over the screen (host/indigohid "wheel" makes the gesture): m 0 pixels, 1 a mouse
            // wheel's notches, 2 pages (app.js wheelOf), the deltas, the pointer (0..1) and the picture's size (w, h)
            "wheel" => {
                if v["end"].as_bool() == Some(true) {
                    self.hid.wheel_end();
                    return Ok(());
                }
                self.aim_at(v["s"].as_str());
                let (pw, ph) = (f("w").max(1.0), f("h").max(1.0));
                let (unit, dx, dy) = hid::web_wheel(v["m"].as_u64().unwrap_or(0), f("dx"), f("dy"), pw, ph);
                self.hid.wheel(unit, dx.clamp(-4000.0, 4000.0), dy.clamp(-4000.0, 4000.0), f("x"), f("y"));
            }
            // the system pointer (Vision Pro: the mouse is the pointer there, touches reach nothing; an iPad's mouse):
            // a place on the screen as shown (0..1), the button, a scroll
            "pointer" => {
                let line = match v["a"].as_str().unwrap_or("") {
                    "at" => format!("pointer at {:.5} {:.5}", f("x").clamp(0.0, 1.0), f("y").clamp(0.0, 1.0)),
                    "down" => "pointer button down".into(),
                    "up" => "pointer button up".into(),
                    "click" => "pointer click".into(),
                    // an iPad's pointer capture ends: the pointer goes away
                    "remove" => "pointer remove".into(),
                    "scroll" => format!("pointer scroll {:.2} {:.2}", f("dx").clamp(-2000.0, 2000.0), f("dy").clamp(-2000.0, 2000.0)),
                    a => return Err(format!("pointer: at, down, up, click or scroll, not {a:?}")),
                };
                self.hid.send(&line);
            }
            "rotate" => self.hid.rotate(v["dir"].as_str() == Some("left")),
            "shake" => self.hid.shake(),
            "hinge" => {
                self.inst.inner.as_ref().ok_or("this device has one screen")?;
                // an angle (the launcher's hinge slider): 0 folded .. 180 flat, moved over `ms`
                if let Some(deg) = v["deg"].as_f64() {
                    self.hid.hinge(deg.clamp(0.0, 180.0), v["ms"].as_u64().unwrap_or(300).clamp(20, 2000) as u32);
                    return Ok(());
                }
                let k = v["pose"].as_str().unwrap_or("");
                let pose = hid::HINGE_POSES.iter().find(|p| p.key == k).ok_or("unknown pose")?;
                self.hid.hinge_pose(pose);
            }
            "sys" => {
                let line = match v["a"].as_str().unwrap_or("") {
                    "app_switcher" => "appswitcher",
                    "memory_warning" => {
                        self.inst.memory_warning().map_err(|e| e.to_string())?;
                        return Ok(());
                    }
                    "soft_keyboard" => {
                        self.hid.soft_keyboard_toggle();
                        return Ok(());
                    }
                    "hw_keyboard" => {
                        let on = !self.hid.hw_keyboard_connected();
                        self.hid.hw_keyboard(on);
                        return Ok(());
                    }
                    "double_tap" => "gesture doubletap",
                    "wrist_flick" => "gesture wristflick",
                    a => return Err(format!("unknown action {a}")),
                };
                self.hid.send(line);
            }
            "usage" => {
                // consumer-page buttons the Siri Remote has (page 0x0c only)
                let u = v["u"].as_u64().unwrap_or(0) as u32;
                self.hid.usage(0x0c, u, true);
                self.hid.usage(0x0c, u, false);
            }
            t => return Err(format!("unknown input {t}")),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(peer: &str, headers: &[(&str, &str)]) -> Req {
        Req {
            method: "GET".into(),
            path: "/".into(),
            query: HashMap::new(),
            headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            body: vec![],
            peer: peer.parse().unwrap(),
            local: "127.0.0.1:7380".parse().unwrap(),
            big: 0,
            upload: None,
        }
    }

    /// A request to a running test server: (status, body)
    fn http(port: u16, method: &str, path: &str, token: Option<&str>, body: &str) -> (u16, Value) {
        let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let auth = token.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
        write!(c, "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{auth}X-X86sim: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        let mut out = String::new();
        c.read_to_string(&mut out).unwrap();
        let (head, b) = out.split_once("\r\n\r\n").unwrap_or((&out, ""));
        (head.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0), serde_json::from_str(b).unwrap_or(Value::Null))
    }

    /// A server on a free loopback port (its state file is not written: Server::new gets port 0)
    fn test_server() -> (Arc<Server>, u16) {
        let srv = Server::new(Options { require_token: false, ..Options::default() }, 0);
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let s2 = srv.clone();
        std::thread::spawn(move || run(s2, l));
        (srv, port)
    }

    /// A POST to /mcp as a tunnel's request (a forwarding header: never the local owner): its status
    fn mcp_post(port: u16, headers: &[(&str, &str)], body: &str) -> u16 {
        let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let h: String = headers.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
        write!(
            c,
            "POST /mcp HTTP/1.1\r\nHost: box.tail.ts.net\r\nX-Forwarded-For: 100.64.0.9\r\nContent-Type: application/json\r\n{h}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut out = String::new();
        c.read_to_string(&mut out).unwrap();
        out.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0)
    }

    #[test]
    fn mcp_is_the_owners_and_agent_links_only() {
        let (srv, port) = test_server();
        let main = srv.state().control_token;
        let view = srv.state().view_token;
        let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let bearer = |t: &str| format!("Bearer {t}");
        // an agent link: every device, never one
        let (code, _) = http(port, "POST", "/api/links", Some(&main), r#"{"role":"agent","phone":"x"}"#);
        assert_eq!(code, 400);
        let (code, v) = http(port, "POST", "/api/links", Some(&main), r#"{"role":"agent","ttl_s":600}"#);
        assert_eq!((code, v["role"].as_str()), (200, Some("agent")));
        assert!(v["urls"][0]["url"].as_str().is_some_and(|u| u.ends_with("/mcp")), "{v}");
        let agent = v["token"].as_str().unwrap().to_string();
        let wide = srv.mint(Role::Control, None, Some(600), "w").token;
        // no token, the cookie alone, view and control links: no
        assert_eq!(mcp_post(port, &[], ping), 401);
        assert_eq!(mcp_post(port, &[("Cookie", &format!("x86sim_t={main}"))], ping), 401);
        assert_eq!(mcp_post(port, &[("Authorization", &bearer(&view))], ping), 403);
        assert_eq!(mcp_post(port, &[("Authorization", &bearer(&wide))], ping), 403);
        // a web page elsewhere, even with the token
        assert_eq!(mcp_post(port, &[("Authorization", &bearer(&main)), ("Origin", "https://evil.example")], ping), 403);
        // the owner and the agent link get in (no session yet: 400), not as a form post
        assert_eq!(mcp_post(port, &[("Authorization", &bearer(&main))], ping), 400);
        assert_eq!(mcp_post(port, &[("Authorization", &bearer(&agent))], ping), 400);
        assert_eq!(mcp_post(port, &[("Authorization", &bearer(&agent)), ("Origin", "https://box.tail.ts.net")], ping), 400);
        assert_eq!(mcp_post(port, &[("Authorization", &bearer(&agent)), ("Mcp-Session-Id", "nope")], ping), 404);
        // a file link needs no token (its capability is the key): an unknown one is simply not there
        let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(c, "GET /mcp/files/0123/x.mp4 HTTP/1.1\r\nHost: box.tail.ts.net\r\nX-Forwarded-For: 100.64.0.9\r\nConnection: close\r\n\r\n").unwrap();
        let mut out = String::new();
        c.read_to_string(&mut out).unwrap();
        assert!(out.starts_with("HTTP/1.1 404"), "{out}");
        // revoked: out
        http(port, "POST", "/api/links/revoke", Some(&main), &json!({"id": &agent[..6]}).to_string());
        assert_eq!(mcp_post(port, &[("Authorization", &bearer(&agent))], ping), 401);
    }

    /// A raw request to a test server: (status, headers and body as text)
    fn raw(port: u16, head: &str, body: &str) -> (u16, String) {
        let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(c, "{head}\r\nHost: box.tail.ts.net\r\nX-Forwarded-For: 100.64.0.9\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        let mut out = String::new();
        c.read_to_string(&mut out).unwrap();
        (out.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0), out)
    }

    #[test]
    fn oauth_clients_get_agent_links_the_owner_approves() {
        use base64::Engine;
        use sha2::Digest;
        let (srv, port) = test_server();
        let main = srv.state().control_token;
        // discovery: /mcp says where, the metadata names the endpoints
        let (code, out) = raw(port, "POST /mcp HTTP/1.1\r\nContent-Type: application/json", "{}");
        assert_eq!(code, 401);
        assert!(out.contains("resource_metadata=\"https://box.tail.ts.net/.well-known/oauth-protected-resource\""), "{out}");
        let (_, out) = raw(port, "GET /.well-known/oauth-authorization-server HTTP/1.1", "");
        assert!(out.contains("\"token_endpoint\":\"https://box.tail.ts.net/oauth/token\""), "{out}");
        // registration: https or loopback redirects only
        assert_eq!(raw(port, "POST /oauth/register HTTP/1.1\r\nContent-Type: application/json", r#"{"redirect_uris":["http://evil.example/cb"]}"#).0, 400);
        let (code, out) = raw(port, "POST /oauth/register HTTP/1.1\r\nContent-Type: application/json", r#"{"redirect_uris":["https://client.example/cb"],"client_name":"Test client"}"#);
        assert_eq!(code, 201);
        let reg: Value = serde_json::from_str(out.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let cid = reg["client_id"].as_str().unwrap().to_string();
        // authorize: the browser goes to the hub's consent page
        let verifier = "a".repeat(50);
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(verifier.as_bytes()));
        let (code, out) = raw(port, &format!("GET /oauth/authorize?response_type=code&client_id={cid}&redirect_uri=https%3A%2F%2Fclient.example%2Fcb&code_challenge={challenge}&code_challenge_method=S256&state=xyz&scope=mcp%3Adevices HTTP/1.1"), "");
        assert_eq!(code, 302);
        let id = out.split("Location: /#/oauth/").nth(1).unwrap().split("\r\n").next().unwrap().to_string();
        // only the owner sees and answers it
        assert_eq!(raw(port, &format!("GET /oauth/request/{id} HTTP/1.1"), "").0, 403);
        let (code, v) = http(port, "GET", &format!("/oauth/request/{id}"), Some(&main), "");
        assert_eq!((code, v["client"].as_str(), v["scope"].as_str()), (200, Some("Test client"), Some("mcp:devices")));
        let (code, v) = http(port, "POST", "/oauth/approve", Some(&main), &json!({"id": id, "scope": "mcp:devices", "ttl_s": 600}).to_string());
        assert_eq!(code, 200);
        let back = v["redirect"].as_str().unwrap();
        assert!(back.starts_with("https://client.example/cb?code=") && back.contains("state=xyz"), "{back}");
        let auth_code = back.split("code=").nth(1).unwrap().split('&').next().unwrap();
        // the code: once, with the verifier
        let form = |v: &str| format!("grant_type=authorization_code&code={auth_code}&client_id={cid}&redirect_uri=https%3A%2F%2Fclient.example%2Fcb&code_verifier={v}");
        let (code, out) = raw(port, "POST /oauth/token HTTP/1.1\r\nContent-Type: application/x-www-form-urlencoded", &form(&verifier));
        assert_eq!(code, 200, "{out}");
        let tok: Value = serde_json::from_str(out.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let access = tok["access_token"].as_str().unwrap().to_string();
        assert_eq!(raw(port, "POST /oauth/token HTTP/1.1\r\nContent-Type: application/x-www-form-urlencoded", &form(&verifier)).0, 400);
        // the token is a devices-only agent link: /mcp lets it in (no session yet: 400)
        assert_eq!(mcp_post(port, &[("Authorization", &format!("Bearer {access}"))], r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#), 400);
        let (_, links) = http(port, "GET", "/api/links", Some(&main), "");
        assert!(links.as_array().unwrap().iter().any(|l| l["role"] == "agent-devices" && l["label"].as_str().is_some_and(|x| x.contains("Test client"))), "{links}");

        // SEC-12 OAuth exploit regressions: CRLF / userinfo redirect registration rejected, and /oauth/token enforces exact redirect_uri
        assert_eq!(raw(port, "POST /oauth/register HTTP/1.1\r\nContent-Type: application/json", r#"{"redirect_uris":["https://client.example/\r\nSet-Cookie: pwn=1"]}"#).0, 400);
        assert_eq!(raw(port, "POST /oauth/register HTTP/1.1\r\nContent-Type: application/json", r#"{"redirect_uris":["http://localhost:@evil.example/cb"]}"#).0, 400);

        // Mint a second authorization code and verify omitting or mismatching redirect_uri at /oauth/token is rejected
        for bad_redirect in [None, Some("https://client.example/other")] {
            let (code, out) = raw(port, &format!("GET /oauth/authorize?response_type=code&client_id={cid}&redirect_uri=https%3A%2F%2Fclient.example%2Fcb&code_challenge={challenge}&code_challenge_method=S256&scope=mcp%3Adevices HTTP/1.1"), "");
            assert_eq!(code, 302);
            let req_id = out.split("Location: /#/oauth/").nth(1).unwrap().split("\r\n").next().unwrap().to_string();
            let (code, v) = http(port, "POST", "/oauth/approve", Some(&main), &json!({"id": req_id, "scope": "mcp:devices", "ttl_s": 600}).to_string());
            assert_eq!(code, 200);
            let code2 = v["redirect"].as_str().unwrap().split("code=").nth(1).unwrap().split('&').next().unwrap();
            let body = match bad_redirect {
                None => format!("grant_type=authorization_code&code={code2}&client_id={cid}&code_verifier={verifier}"),
                Some(r) => format!("grant_type=authorization_code&code={code2}&client_id={cid}&redirect_uri={}&code_verifier={verifier}", pct_encode(r)),
            };
            assert_eq!(raw(port, "POST /oauth/token HTTP/1.1\r\nContent-Type: application/x-www-form-urlencoded", &body).0, 400);
        }
    }

    #[test]
    fn links_are_scoped_to_what_they_allow() {
        let (srv, port) = test_server();
        let main = srv.state().control_token;
        let view = srv.state().view_token;
        // a control link limited to a phone and expiring: no server-wide endpoint, no main token
        let l = srv.mint(Role::Control, Some("device-a64-x".into()), Some(600), "t");
        let other = srv.mint(Role::View, None, Some(600), "o");
        for (m, path, body) in [
            ("GET", "/api/urls", ""),
            ("GET", "/api/urls?role=view", ""),
            ("GET", "/api/status", ""),
            ("GET", "/api/links", ""),
            ("POST", "/api/tunnel", r#"{"kind":"funnel"}"#),
            ("POST", "/api/links", r#"{"role":"control"}"#),
            ("POST", "/api/links/revoke", r#"{"id":""}"#),
            ("POST", "/api/links/revoke", r#"{"id":"all"}"#),
        ] {
            let (code, v) = http(port, m, path, Some(&l.token), body);
            assert!(code == 403 || code == 404, "{m} {path} with a limited link: {code} {v}");
            assert!(!v.to_string().contains(&main), "{m} {path} handed out the main token");
        }
        // an unlimited control link is no owner either
        let wide = srv.mint(Role::Control, None, Some(600), "w");
        assert_eq!(http(port, "GET", "/api/urls", Some(&wide.token), "").0, 403);
        assert_eq!(http(port, "POST", "/api/tunnel", Some(&wide.token), r#"{"kind":"funnel"}"#).0, 403);
        // the view token neither
        assert_eq!(http(port, "GET", "/api/links", Some(&view), "").0, 403);
        let (code, me) = http(port, "GET", "/api/me", Some(&l.token), "");
        assert_eq!((code, me["owner"].as_bool()), (200, Some(false)));
        // the owner (main control token) does it all; revoke wants a real id
        let (code, me) = http(port, "GET", "/api/me", Some(&main), "");
        assert_eq!((code, me["owner"].as_bool()), (200, Some(true)));
        assert_eq!(http(port, "GET", "/api/urls", Some(&main), "").0, 200);
        assert_eq!(http(port, "GET", "/api/links", Some(&main), "").1.as_array().map(|a| a.len()), Some(3));
        assert_eq!(http(port, "POST", "/api/links/revoke", Some(&main), r#"{"id":""}"#).0, 400);
        assert_eq!(http(port, "POST", "/api/links/revoke", Some(&main), r#"{"id":"a"}"#).0, 400);
        assert!(srv.still_valid(
            &srv.grant(&{
                let mut r = req("10.0.0.2:1", &[("host", "x")]);
                r.query.insert("t".into(), other.token.clone());
                r
            })
            .unwrap()
        ));
        let g = Grant { role: Role::View, phone: None, token: Some(other.token.clone()), expires: other.expires, owner: false, agent: None };
        let (code, v) = http(port, "POST", "/api/links/revoke", Some(&main), &json!({"id": &other.token[..6]}).to_string());
        assert_eq!((code, v["revoked"].as_u64()), (200, Some(1)));
        // an open session of the revoked link ends at its next check (session() polls still_valid)
        assert!(!srv.still_valid(&g));
        assert_eq!(http(port, "GET", "/api/me", Some(&other.token), "").0, 401);
        srv.stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn the_local_owner_requires_explicit_token_over_loopback() {
        let (srv, port) = test_server();
        let main = srv.state().control_token;
        // Unauthenticated loopback TCP (such as a simulator guest app sharing the host netns and UID)
        // must NEVER receive owner:true or access /mcp, /api/urls, /api/links, or /oauth/approve.
        assert_eq!(http(port, "GET", "/api/me", None, "").0, 401);
        assert_eq!(http(port, "GET", "/api/urls", None, "").0, 401);
        assert_eq!(http(port, "GET", "/api/links", None, "").0, 401);
        assert_eq!(http(port, "POST", "/api/links", None, r#"{"role":"agent"}"#).0, 401);
        assert_eq!(http(port, "POST", "/oauth/approve", None, r#"{"id":"x"}"#).0, 403);
        let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        write!(
            c,
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ping}",
            ping.len()
        )
        .unwrap();
        let mut out = String::new();
        c.read_to_string(&mut out).unwrap();
        assert!(out.starts_with("HTTP/1.1 401"), "unauthenticated loopback /mcp must be 401: {out}");

        // Legitimate local CLI / Web Hub callers authenticating with the owner token or HttpOnly session cookie succeed.
        let (code, me) = http(port, "GET", "/api/me", Some(&main), "");
        assert_eq!((code, me["owner"].as_bool(), me["local"].as_bool()), (200, Some(true), Some(true)));
        assert_eq!(http(port, "GET", "/api/urls", Some(&main), "").0, 200);
        assert_eq!(http(port, "GET", "/api/links", Some(&main), "").0, 200);

        // Session cookie works for browser Hub API calls on loopback, while /mcp still rejects cookies.
        let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(c, "GET /api/urls HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: x86sim_t={main}\r\nX-X86sim: 1\r\nConnection: close\r\n\r\n").unwrap();
        let mut out = String::new();
        c.read_to_string(&mut out).unwrap();
        assert!(out.starts_with("HTTP/1.1 200"), "cookie-authenticated local hub /api/urls should succeed: {out}");

        // peer_uid finds our socket's uid; a pair that is no connection has none
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (a, _) = l.accept().unwrap();
        assert_eq!(peer_uid(a.peer_addr().unwrap(), a.local_addr().unwrap()), Some(unsafe { libc::getuid() }));
        assert_eq!(peer_uid("127.0.0.1:1".parse().unwrap(), a.local_addr().unwrap()), None);
        drop(c);
        srv.stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn websocket_origin_and_sec_fetch_site_block_cswsh() {
        // Origin: null and Origin: file:// MUST be rejected even when X-Forwarded-Host is absent/empty
        assert!(!socket_origin_ok_with_forwarded(&req("127.0.0.1:5000", &[("host", "127.0.0.1:7380"), ("origin", "null")]), false));
        assert!(!socket_origin_ok_with_forwarded(&req("127.0.0.1:5000", &[("host", "127.0.0.1:7380"), ("origin", "file://")]), false));
        assert!(!socket_origin_ok_with_forwarded(&req("127.0.0.1:5000", &[("host", "127.0.0.1:7380"), ("origin", "file:///tmp/x.html")]), false));
        assert!(!socket_origin_ok_with_forwarded(&req("127.0.0.1:5000", &[("host", "127.0.0.1:7380"), ("origin", "null")]), true));
        assert!(!socket_origin_ok_with_forwarded(&req("127.0.0.1:5000", &[("host", "127.0.0.1:7380"), ("origin", "file://")]), true));
        assert!(!socket_origin_ok_with_forwarded(&req("127.0.0.1:5000", &[("host", "127.0.0.1:7380"), ("origin", "http://")]), false));

        // Untrusted X-Forwarded-Host spoofing must be rejected by default
        assert!(!socket_origin_ok_with_forwarded(
            &req("127.0.0.1:5000", &[("host", "127.0.0.1:7380"), ("x-forwarded-host", "evil.example"), ("origin", "https://evil.example")]),
            false
        ));
        // Even with trust_forwarded enabled, non-loopback peers cannot spoof X-Forwarded-Host
        assert!(!socket_origin_ok_with_forwarded(
            &req("10.0.0.5:5000", &[("host", "127.0.0.1:7380"), ("x-forwarded-host", "evil.example"), ("origin", "https://evil.example")]),
            true
        ));
        // Legitimate same-origin WS succeeds; cross-site Sec-Fetch-Site is rejected
        assert!(socket_origin_ok_with_forwarded(&req("127.0.0.1:5000", &[("host", "127.0.0.1:7380"), ("origin", "http://127.0.0.1:7380"), ("sec-fetch-site", "same-origin")]), false));
        assert!(!socket_origin_ok_with_forwarded(&req("127.0.0.1:5000", &[("host", "127.0.0.1:7380"), ("origin", "http://127.0.0.1:7380"), ("sec-fetch-site", "cross-site")]), false));
        assert!(!socket_origin_ok_with_forwarded(&req("127.0.0.1:5000", &[("host", "127.0.0.1:7380"), ("sec-fetch-site", "cross-site")]), false));

        // local_trusted enforces Sec-Fetch-Site and rejects Origin: null / file://
        assert!(!local_trusted(&req("127.0.0.1:5000", &[("host", "127.0.0.1:7380"), ("sec-fetch-site", "cross-site")])));
        assert!(!local_trusted(&req("127.0.0.1:5000", &[("host", "127.0.0.1:7380"), ("sec-fetch-site", "same-site")])));
        assert!(!local_trusted(&req("127.0.0.1:5000", &[("host", "127.0.0.1:7380"), ("origin", "null")])));
        assert!(!local_trusted(&req("127.0.0.1:5000", &[("host", "127.0.0.1:7380"), ("origin", "file://")])));
        assert!(local_trusted(&req("127.0.0.1:5000", &[("host", "127.0.0.1:7380"), ("sec-fetch-site", "same-origin")])));
    }

    #[test]
    fn profile_secs_clamped_and_disposition_sanitized() {
        assert_eq!(clamp_profile_secs(Some("999999")), 60.0);
        assert_eq!(clamp_profile_secs(Some("0")), 1.0);
        assert_eq!(clamp_profile_secs(Some("-5")), 1.0);
        assert_eq!(clamp_profile_secs(Some("NaN")), 5.0);
        assert_eq!(clamp_profile_secs(Some("inf")), 5.0);
        assert_eq!(clamp_profile_secs(Some("12.5")), 12.5);
        assert_eq!(clamp_profile_secs(None), 5.0);

        let safe = sanitize_disposition_filename("evil\"\r\nX-Injected: 1; /../../a\\b.json");
        assert!(!safe.contains(['"', '\r', '\n', '/', '\\', ';']), "{safe:?}");
        assert_eq!(sanitize_disposition_filename("\r\n..."), "profile.json");
    }

    #[test]
    fn request_heads_are_bounded() {
        let peer: SocketAddr = "10.0.0.2:1".parse().unwrap();
        // an endless header line without a newline: refused at the head limit, not read to the end
        let endless = std::io::repeat(b'a');
        let t = Instant::now();
        assert!(read_head(std::io::Cursor::new(b"GET / HTTP/1.1\r\nX: ".to_vec()).chain(endless), peer, peer).is_none());
        assert!(t.elapsed() < Duration::from_secs(5));
        // too many headers
        let mut h = b"GET / HTTP/1.1\r\n".to_vec();
        for i in 0..200 {
            h.extend(format!("X-{i}: 1\r\n").as_bytes());
        }
        h.extend(b"\r\n");
        assert!(read_head(std::io::Cursor::new(h), peer, peer).is_none());
        // a normal one with a body
        let r = read_head(std::io::Cursor::new(b"POST /api/x?a=1 HTTP/1.1\r\nContent-Length: 4\r\n\r\nbody".to_vec()), peer, peer).unwrap();
        assert_eq!((r.method.as_str(), r.path.as_str(), r.body.as_slice()), ("POST", "/api/x", &b"body"[..]));
        // a slow client: the deadline ends it however it trickles
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (a, _) = l.accept().unwrap();
        c.write_all(b"GET / HT").unwrap();
        let t = Instant::now();
        assert!(read_head(Deadline { s: &a, end: Instant::now() + Duration::from_millis(400) }, peer, peer).is_none());
        assert!(t.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn connections_are_capped() {
        let c = Conns::default();
        let lan: std::net::IpAddr = "192.168.1.9".parse().unwrap();
        let held: Vec<_> = (0..MAX_CONNS_PEER).map(|_| c.enter(lan).unwrap()).collect();
        assert!(c.enter(lan).is_none(), "one address is capped");
        let lo: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        let more: Vec<_> = (0..MAX_CONNS - MAX_CONNS_PEER).map(|_| c.enter(lo).unwrap()).collect();
        assert!(c.enter(lo).is_none(), "the total is capped");
        drop(held);
        drop(more);
        assert!(c.enter(lan).is_some(), "slots come back");
    }

    #[test]
    fn only_a_plain_local_browser_goes_without_a_token() {
        assert!(local_trusted(&req("127.0.0.1:5000", &[("host", "127.0.0.1:7380")])));
        assert!(local_trusted(&req("127.0.0.1:5000", &[("host", "localhost:7380"), ("origin", "http://localhost:7380")])));
        // a LAN peer, a tunnel (loopback peer with forwarding headers), DNS rebinding (foreign Host), another origin
        assert!(!local_trusted(&req("192.168.1.9:5000", &[("host", "127.0.0.1:7380")])));
        assert!(!local_trusted(&req("127.0.0.1:5000", &[("host", "desktop.tail.ts.net"), ("x-forwarded-for", "100.1.2.3")])));
        // the tailnet's owner needs tailscaled's socket and identity: never a Funnel request, never a bare header
        assert!(!tailnet_owner(&req("127.0.0.1:5000", &[("host", "desktop.tail.ts.net"), ("tailscale-user-login", "me@example.com"), ("tailscale-funnel-request", "?1")])));
        assert!(!tailnet_owner(&req("100.1.2.3:5000", &[("host", "desktop.tail.ts.net"), ("tailscale-user-login", "me@example.com")])));
        assert!(!tailnet_owner(&req("127.0.0.1:5000", &[("host", "desktop.tail.ts.net")])));
        assert!(!local_trusted(&req("127.0.0.1:5000", &[("host", "abc.trycloudflare.com"), ("cf-connecting-ip", "1.2.3.4")])));
        assert!(!local_trusted(&req("127.0.0.1:5000", &[("host", "127.0.0.1:7380"), ("cf-ray", "x")])));
        assert!(!local_trusted(&req("127.0.0.1:5000", &[("host", "evil.example:7380")])));
        assert!(!local_trusted(&req("127.0.0.1:5000", &[("host", "127.0.0.1:7380"), ("origin", "http://evil.example")])));
        assert!(!local_trusted(&req("127.0.0.1:5000", &[])));
    }

    #[test]
    fn tokens_roles_and_expiry() {
        let srv = Server::new(Options::default(), 0);
        let st = srv.state();
        let with = |t: &str| {
            let mut r = req("10.0.0.2:1", &[("host", "x")]);
            r.query.insert("t".into(), t.into());
            r
        };
        assert_eq!(srv.grant(&with(&st.control_token)).unwrap().role, Role::Control);
        assert_eq!(srv.grant(&with(&st.view_token)).unwrap().role, Role::View);
        assert!(srv.grant(&with("nope")).is_none());
        assert!(srv.grant(&req("10.0.0.2:1", &[("host", "x")])).is_none());
        let l = srv.mint(Role::View, Some("device-a64-x".into()), Some(0), "t");
        assert!(srv.grant(&with(&l.token)).is_none(), "a link with no time left is refused");
        let l = srv.mint(Role::View, Some("device-a64-x".into()), Some(60), "t");
        let g = srv.grant(&with(&l.token)).unwrap();
        assert_eq!(g.phone.as_deref(), Some("device-a64-x"));
        assert!(!srv.visible(&g, "device-a64-y"));
    }

    #[test]
    fn typing_maps_us_keys() {
        assert_eq!(pct_decode("a%20b+c%2F"), "a b c/");
        assert_eq!(host_only("[::1]:7380"), "[::1]");
        assert!(is_loopback_name("localhost:1"));
    }

    #[test]
    fn temp_file_guard_removes_upload_on_drop_and_disarms_on_into_path() {
        let base = std::env::temp_dir().join(format!("x86sim-upload-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        // Dropping without disarming deletes both the uploaded file and its parent staging dir.
        let dir1 = base.join("upload-drop");
        std::fs::create_dir_all(&dir1).unwrap();
        let file1 = dir1.join("App.ipa");
        std::fs::write(&file1, b"payload").unwrap();
        {
            let g = TempFileGuard::new(file1.clone(), true);
            assert_eq!(g.path(), file1.as_path());
        }
        assert!(!file1.exists(), "TempFileGuard must delete uploaded file on drop");
        assert!(!dir1.exists(), "TempFileGuard must delete staging upload dir on drop");

        // Disarming via into_path leaves the file intact for ownership transfer.
        let dir2 = base.join("upload-keep");
        std::fs::create_dir_all(&dir2).unwrap();
        let file2 = dir2.join("App.ipa");
        std::fs::write(&file2, b"keep").unwrap();
        let kept = {
            let g = TempFileGuard::new(file2.clone(), true);
            g.into_path()
        };
        assert_eq!(kept, file2);
        assert!(file2.exists(), "disarmed TempFileGuard must keep file");

        let _ = std::fs::remove_dir_all(&base);
    }
}
