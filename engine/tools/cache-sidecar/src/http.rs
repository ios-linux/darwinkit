//! Multi-protocol std HTTP/1.1 build cache server speaking:
//! - REAPI v2 / HTTP CAS (`GET|HEAD|PUT|DELETE /cas/{sha256}`, `/blobs/{sha256}`, `/ac/{key}`)
//! - `sccache` WebDAV/HTTP (`MKCOL|GET|HEAD|PUT|DELETE /sccache/{path...}`)
//! - Gradle Remote Build Cache (`GET|HEAD|PUT|DELETE /{hash}` and `/cache/{hash}`)
//! - Health & metrics (`GET /healthz`, `GET /stats`)

use crate::store::{CacheStore, Namespace, StoreError};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

const MAX_HEADER_BYTES: usize = 64 * 1024;
const DEFAULT_MAX_OBJECT_BYTES: usize = 256 * 1024 * 1024;
const MAX_CONCURRENT_CONNS: usize = 64;

#[derive(Clone)]
pub struct ServerConfig {
    pub auth_token: Option<String>,
    pub max_object_bytes: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            auth_token: None,
            max_object_bytes: DEFAULT_MAX_OBJECT_BYTES,
        }
    }
}

pub struct CacheServer {
    listener: TcpListener,
    addr: SocketAddr,
    store: CacheStore,
    config: ServerConfig,
    shutdown: Arc<AtomicBool>,
    active_conns: Arc<AtomicUsize>,
}

pub struct RunningServer {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl RunningServer {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn stop(mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl CacheServer {
    pub fn bind(addr: &str, store: CacheStore, config: ServerConfig) -> std::io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        let local = listener.local_addr()?;
        Ok(Self {
            listener,
            addr: local,
            store,
            config,
            shutdown: Arc::new(AtomicBool::new(false)),
            active_conns: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn serve_blocking(self) {
        for incoming in self.listener.incoming() {
            if self.shutdown.load(Ordering::SeqCst) {
                break;
            }
            let Ok(stream) = incoming else {
                continue;
            };
            if self.shutdown.load(Ordering::SeqCst) {
                break;
            }
            if self.active_conns.load(Ordering::Relaxed) >= MAX_CONCURRENT_CONNS {
                let mut s = stream;
                let _ = write_response(&mut s, 503, "Service Unavailable", "text/plain", b"busy");
                continue;
            }
            self.active_conns.fetch_add(1, Ordering::Relaxed);
            let store = self.store.clone();
            let config = self.config.clone();
            let counter = self.active_conns.clone();
            thread::spawn(move || {
                handle_connection(stream, &store, &config);
                counter.fetch_sub(1, Ordering::Relaxed);
            });
        }
    }

    pub fn serve_background(self) -> RunningServer {
        let addr = self.addr;
        let shutdown = self.shutdown.clone();
        let handle = thread::spawn(move || self.serve_blocking());
        RunningServer {
            addr,
            shutdown,
            handle: Some(handle),
        }
    }
}

fn handle_connection(mut stream: TcpStream, store: &CacheStore, config: &ServerConfig) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let Ok(read_clone) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_clone);

    let mut req_line = String::new();
    match reader.read_line(&mut req_line) {
        Ok(0) | Err(_) => return,
        Ok(_) => {}
    }
    let parts: Vec<&str> = req_line.trim_end_matches(['\r', '\n']).split_whitespace().collect();
    if parts.len() < 2 {
        let _ = write_response(&mut stream, 400, "Bad Request", "text/plain", b"malformed request line");
        return;
    }
    let method = parts[0];
    let raw_target = parts[1];
    let path_only = raw_target.split('?').next().unwrap_or(raw_target);

    let mut headers = HashMap::new();
    let mut header_bytes = req_line.len();
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                header_bytes += n;
                if header_bytes > MAX_HEADER_BYTES {
                    let _ = write_response(
                        &mut stream,
                        431,
                        "Request Header Fields Too Large",
                        "text/plain",
                        b"headers too large",
                    );
                    return;
                }
            }
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    if let Some(expected_token) = &config.auth_token {
        if path_only != "/healthz" {
            let supplied = headers
                .get("authorization")
                .and_then(|v| v.strip_prefix("Bearer "))
                .unwrap_or("");
            if !constant_time_eq(supplied.as_bytes(), expected_token.as_bytes()) {
                let _ = write_response(&mut stream, 401, "Unauthorized", "text/plain", b"unauthorized");
                return;
            }
        }
    }

    // Handle Expect: 100-continue before reading PUT body (used by Gradle HttpBuildCache & curl).
    if headers
        .get("expect")
        .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"))
    {
        let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
        let _ = stream.flush();
    }

    if method == "OPTIONS" {
        let resp = "HTTP/1.1 204 No Content\r\nAllow: GET, HEAD, PUT, DELETE, MKCOL, OPTIONS\r\nDAV: 1\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
        let _ = stream.write_all(resp.as_bytes());
        return;
    }

    if path_only == "/healthz" && matches!(method, "GET" | "HEAD") {
        let st = store.stats();
        let body = format!(
            "{{\"status\":\"ok\",\"service\":\"darwinkit-cache\",\"entries\":{},\"bytes_used\":{},\"max_bytes\":{}}}",
            st.entry_count, st.bytes_used, st.max_bytes
        );
        let payload = if method == "HEAD" { b"".as_slice() } else { body.as_bytes() };
        let _ = write_response_with_len(&mut stream, 200, "OK", "application/json", payload, body.len());
        return;
    }

    if path_only == "/stats" && matches!(method, "GET" | "HEAD") {
        let st = store.stats();
        let body = format!(
            "{{\"hits\":{},\"misses\":{},\"puts\":{},\"evictions\":{},\"bytes_used\":{},\"max_bytes\":{},\"entry_count\":{}}}",
            st.hits, st.misses, st.puts, st.evictions, st.bytes_used, st.max_bytes, st.entry_count
        );
        let payload = if method == "HEAD" { b"".as_slice() } else { body.as_bytes() };
        let _ = write_response_with_len(&mut stream, 200, "OK", "application/json", payload, body.len());
        return;
    }

    let Some((ns, key)) = route_path(path_only) else {
        let _ = write_response(&mut stream, 404, "Not Found", "text/plain", b"not found");
        return;
    };

    match method {
        "MKCOL" => {
            if ns == Namespace::Sccache {
                let _ = write_response(&mut stream, 201, "Created", "text/plain", b"created");
            } else {
                let _ = write_response(&mut stream, 405, "Method Not Allowed", "text/plain", b"method not allowed");
            }
        }
        "GET" => match store.get(ns, key) {
            Ok(Some(bytes)) => {
                let _ = write_response(&mut stream, 200, "OK", "application/octet-stream", &bytes);
            }
            Ok(None) => {
                let _ = write_response(&mut stream, 404, "Not Found", "text/plain", b"miss");
            }
            Err(StoreError::InvalidKey(msg)) => {
                let _ = write_response(&mut stream, 400, "Bad Request", "text/plain", msg.as_bytes());
            }
            Err(err) => {
                let _ = write_response(&mut stream, 500, "Internal Server Error", "text/plain", err.to_string().as_bytes());
            }
        },
        "HEAD" => match store.head(ns, key) {
            Ok(Some(len)) => {
                let _ = write_response_with_len(&mut stream, 200, "OK", "application/octet-stream", b"", len as usize);
            }
            Ok(None) => {
                let _ = write_response(&mut stream, 404, "Not Found", "text/plain", b"");
            }
            Err(StoreError::InvalidKey(msg)) => {
                let _ = write_response(&mut stream, 400, "Bad Request", "text/plain", msg.as_bytes());
            }
            Err(_) => {
                let _ = write_response(&mut stream, 500, "Internal Server Error", "text/plain", b"");
            }
        },
        "PUT" => {
            let body = match read_body(&mut reader, &headers, config.max_object_bytes) {
                Ok(b) => b,
                Err((code, reason, msg)) => {
                    let _ = write_response(&mut stream, code, reason, "text/plain", msg.as_bytes());
                    return;
                }
            };
            match store.put(ns, key, &body) {
                Ok(()) => {
                    let _ = write_response(&mut stream, 200, "OK", "text/plain", b"stored");
                }
                Err(StoreError::InvalidKey(msg)) => {
                    let _ = write_response(&mut stream, 400, "Bad Request", "text/plain", msg.as_bytes());
                }
                Err(StoreError::DigestMismatch { expected, actual }) => {
                    let msg = format!("SHA-256 mismatch: expected {expected}, actual {actual}");
                    let _ = write_response(&mut stream, 400, "Bad Request", "text/plain", msg.as_bytes());
                }
                Err(StoreError::TooLarge { size, limit }) => {
                    let msg = format!("payload {size} exceeds cache limit {limit}");
                    let _ = write_response(&mut stream, 413, "Payload Too Large", "text/plain", msg.as_bytes());
                }
                Err(err) => {
                    let _ = write_response(&mut stream, 500, "Internal Server Error", "text/plain", err.to_string().as_bytes());
                }
            }
        }
        "DELETE" => match store.delete(ns, key) {
            Ok(true) => {
                let _ = write_response(&mut stream, 204, "No Content", "text/plain", b"");
            }
            Ok(false) => {
                let _ = write_response(&mut stream, 404, "Not Found", "text/plain", b"not found");
            }
            Err(StoreError::InvalidKey(msg)) => {
                let _ = write_response(&mut stream, 400, "Bad Request", "text/plain", msg.as_bytes());
            }
            Err(err) => {
                let _ = write_response(&mut stream, 500, "Internal Server Error", "text/plain", err.to_string().as_bytes());
            }
        },
        _ => {
            let _ = write_response(&mut stream, 405, "Method Not Allowed", "text/plain", b"method not allowed");
        }
    }
}

/// Maps HTTP request paths onto the 3 supported cache protocols:
/// - `/cas/{sha256}` and `/blobs/{sha256}` -> REAPI v2 / HTTP CAS
/// - `/ac/{key}` -> REAPI v2 Action Cache
/// - `/sccache/{path...}` -> sccache WebDAV/HTTP backend
/// - `/cache/{hash}` and `/{hash}` -> Gradle Remote Build Cache HTTP protocol
pub fn route_path(path: &str) -> Option<(Namespace, &str)> {
    let trimmed = path.trim_start_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("cas/") {
        return Some((Namespace::Cas, rest));
    }
    if let Some(rest) = trimmed.strip_prefix("blobs/") {
        return Some((Namespace::Cas, rest));
    }
    if let Some(rest) = trimmed.strip_prefix("ac/") {
        return Some((Namespace::Ac, rest));
    }
    if let Some(rest) = trimmed.strip_prefix("sccache/") {
        return Some((Namespace::Sccache, rest));
    }
    if trimmed == "sccache" {
        return Some((Namespace::Sccache, ""));
    }
    if let Some(rest) = trimmed.strip_prefix("cache/") {
        return Some((Namespace::Gradle, rest));
    }
    // Top-level `/{hash}` -> Gradle Remote Build Cache key.
    Some((Namespace::Gradle, trimmed))
}

fn read_body<R: BufRead>(
    reader: &mut R,
    headers: &HashMap<String, String>,
    max_bytes: usize,
) -> Result<Vec<u8>, (u16, &'static str, String)> {
    let is_chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    if is_chunked {
        let mut out = Vec::new();
        loop {
            let mut size_line = String::new();
            reader
                .read_line(&mut size_line)
                .map_err(|e| (400, "Bad Request", format!("chunked read error: {e}")))?;
            let hex_part = size_line.split(';').next().unwrap_or("").trim();
            let chunk_len = usize::from_str_radix(hex_part, 16)
                .map_err(|_| (400, "Bad Request", format!("invalid chunk length: {hex_part}")))?;
            if chunk_len == 0 {
                let mut trailer = String::new();
                let _ = reader.read_line(&mut trailer);
                break;
            }
            if out.len().saturating_add(chunk_len) > max_bytes {
                return Err((413, "Payload Too Large", "chunked body exceeds limit".into()));
            }
            let start = out.len();
            out.resize(start + chunk_len, 0);
            reader
                .read_exact(&mut out[start..])
                .map_err(|e| (400, "Bad Request", format!("truncated chunk: {e}")))?;
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf);
        }
        return Ok(out);
    }

    let len = headers
        .get("content-length")
        .ok_or_else(|| (411, "Length Required", "missing Content-Length header".into()))?
        .parse::<usize>()
        .map_err(|_| (400, "Bad Request", "invalid Content-Length".into()))?;
    if len > max_bytes {
        return Err((413, "Payload Too Large", format!("body {len} exceeds limit {max_bytes}")));
    }
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .map_err(|e| (400, "Bad Request", format!("incomplete request body: {e}")))?;
    Ok(buf)
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    write_response_with_len(stream, status, reason, content_type, body, body.len())
}

fn write_response_with_len(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    content_len: usize,
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {content_len}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(head.as_bytes())?;
    if !body.is_empty() {
        stream.write_all(body)?;
    }
    stream.flush()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
