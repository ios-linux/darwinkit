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
const MAX_CHUNK_LINE_BYTES: usize = 1024;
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

struct ConnGuard(Arc<AtomicUsize>);

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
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
            let guard = ConnGuard(self.active_conns.clone());
            thread::spawn(move || {
                let _conn_guard = guard;
                handle_connection(stream, &store, &config);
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

enum LineRead {
    Eof,
    Line(String),
    TooLong,
    Io(std::io::Error),
}

/// Strictly bounded line reader that caps bytes BEFORE allocation so an unbounded line without
/// `\n` cannot exhaust server memory.
fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> LineRead {
    let mut buf = Vec::new();
    loop {
        let available = match reader.fill_buf() {
            Ok(slice) => slice,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return LineRead::Io(e),
        };
        if available.is_empty() {
            if buf.is_empty() {
                return LineRead::Eof;
            }
            return match String::from_utf8(buf) {
                Ok(s) => LineRead::Line(s),
                Err(_) => LineRead::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid UTF-8 in HTTP header line",
                )),
            };
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if buf.len().saturating_add(take) > max_bytes {
                reader.consume(take);
                return LineRead::TooLong;
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            return match String::from_utf8(buf) {
                Ok(s) => LineRead::Line(s),
                Err(_) => LineRead::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid UTF-8 in HTTP header line",
                )),
            };
        }
        let len = available.len();
        if buf.len().saturating_add(len) > max_bytes {
            reader.consume(len);
            return LineRead::TooLong;
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }
}

fn handle_connection(mut stream: TcpStream, store: &CacheStore, config: &ServerConfig) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let Ok(read_clone) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_clone);

    let req_line = match read_bounded_line(&mut reader, MAX_HEADER_BYTES) {
        LineRead::Line(s) => s,
        LineRead::TooLong => {
            let _ = write_response(
                &mut stream,
                431,
                "Request Header Fields Too Large",
                "text/plain",
                b"request line too large",
            );
            return;
        }
        LineRead::Eof | LineRead::Io(_) => return,
    };
    let parts: Vec<&str> = req_line.trim_end_matches(['\r', '\n']).split_whitespace().collect();
    if parts.len() < 2 {
        let _ = write_response(
            &mut stream,
            400,
            "Bad Request",
            "text/plain",
            b"malformed request line",
        );
        return;
    }
    let method = parts[0];
    let raw_target = parts[1];
    let path_only = raw_target.split('?').next().unwrap_or(raw_target);

    let mut headers = HashMap::new();
    let mut header_bytes = req_line.len();
    loop {
        let remaining = MAX_HEADER_BYTES.saturating_sub(header_bytes);
        if remaining == 0 {
            let _ = write_response(
                &mut stream,
                431,
                "Request Header Fields Too Large",
                "text/plain",
                b"headers too large",
            );
            return;
        }
        let line = match read_bounded_line(&mut reader, remaining) {
            LineRead::Line(s) => s,
            LineRead::TooLong => {
                let _ = write_response(
                    &mut stream,
                    431,
                    "Request Header Fields Too Large",
                    "text/plain",
                    b"headers too large",
                );
                return;
            }
            LineRead::Eof | LineRead::Io(_) => return,
        };
        header_bytes = header_bytes.saturating_add(line.len());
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
            if ns != Namespace::Sccache {
                let _ = write_response(&mut stream, 405, "Method Not Allowed", "text/plain", b"method not allowed");
                return;
            }
            let mkcol_key = key.strip_suffix('/').unwrap_or(key);
            if !mkcol_key.is_empty() {
                if let Err(StoreError::InvalidKey(msg)) = store.resolve_key_path(Namespace::Sccache, mkcol_key) {
                    let _ = write_response(&mut stream, 400, "Bad Request", "text/plain", msg.as_bytes());
                    return;
                }
            }
            let _ = write_response(&mut stream, 201, "Created", "text/plain", b"created");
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
                let _ = write_response(
                    &mut stream,
                    500,
                    "Internal Server Error",
                    "text/plain",
                    err.to_string().as_bytes(),
                );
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
            handle_put(&mut stream, &mut reader, store, config, ns, key, &headers);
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
                let _ = write_response(
                    &mut stream,
                    500,
                    "Internal Server Error",
                    "text/plain",
                    err.to_string().as_bytes(),
                );
            }
        },
        _ => {
            let _ = write_response(&mut stream, 405, "Method Not Allowed", "text/plain", b"method not allowed");
        }
    }
}

fn handle_put<R: BufRead>(
    stream: &mut TcpStream,
    reader: &mut R,
    store: &CacheStore,
    config: &ServerConfig,
    ns: Namespace,
    key: &str,
    headers: &HashMap<String, String>,
) {
    // Validate key and framing headers BEFORE ever sending `100 Continue` or allocating buffers.
    if let Err(StoreError::InvalidKey(msg)) = store.resolve_key_path(ns, key) {
        let _ = write_response(stream, 400, "Bad Request", "text/plain", msg.as_bytes());
        return;
    }

    let max_limit = (config.max_object_bytes as u64).min(store.max_bytes());
    let is_chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));

    let content_len = if is_chunked {
        None
    } else {
        let Some(raw_len) = headers.get("content-length") else {
            let _ = write_response(stream, 411, "Length Required", "text/plain", b"missing Content-Length header");
            return;
        };
        let Ok(len) = raw_len.parse::<u64>() else {
            let _ = write_response(stream, 400, "Bad Request", "text/plain", b"invalid Content-Length");
            return;
        };
        if len > max_limit {
            let msg = format!("body {len} exceeds limit {max_limit}");
            let _ = write_response(stream, 413, "Payload Too Large", "text/plain", msg.as_bytes());
            return;
        }
        Some(len)
    };

    // Only emit `100 Continue` AFTER route, auth, key, and Content-Length checks pass.
    if headers
        .get("expect")
        .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"))
    {
        if stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").is_err() || stream.flush().is_err() {
            return;
        }
    }

    let (store_res, client_err) = if let Some(len) = content_len {
        let mut body_reader = ExactLenReader::new(reader, len);
        let res = store.put_from_reader(ns, key, &mut body_reader, max_limit);
        (res, body_reader.client_err)
    } else {
        let mut body_reader = ChunkedReader::new(reader, max_limit);
        let res = store.put_from_reader(ns, key, &mut body_reader, max_limit);
        (res, body_reader.client_err)
    };

    if let Some((code, reason, msg)) = client_err {
        let _ = write_response(stream, code, reason, "text/plain", msg.as_bytes());
        return;
    }

    match store_res {
        Ok(_) => {
            let _ = write_response(stream, 200, "OK", "text/plain", b"stored");
        }
        Err(StoreError::InvalidKey(msg)) => {
            let _ = write_response(stream, 400, "Bad Request", "text/plain", msg.as_bytes());
        }
        Err(StoreError::DigestMismatch { expected, actual }) => {
            let msg = format!("SHA-256 mismatch: expected {expected}, actual {actual}");
            let _ = write_response(stream, 400, "Bad Request", "text/plain", msg.as_bytes());
        }
        Err(StoreError::TooLarge { size, limit }) => {
            let msg = format!("payload {size} exceeds cache limit {limit}");
            let _ = write_response(stream, 413, "Payload Too Large", "text/plain", msg.as_bytes());
        }
        Err(err) => {
            let _ = write_response(
                stream,
                500,
                "Internal Server Error",
                "text/plain",
                err.to_string().as_bytes(),
            );
        }
    }
}

/// Streaming fixed-length HTTP body reader (zero upfront allocation, enforces exact length).
struct ExactLenReader<'a, R> {
    inner: &'a mut R,
    remaining: u64,
    client_err: Option<(u16, &'static str, String)>,
}

impl<'a, R> ExactLenReader<'a, R> {
    fn new(inner: &'a mut R, len: u64) -> Self {
        Self {
            inner,
            remaining: len,
            client_err: None,
        }
    }
}

impl<R: Read> Read for ExactLenReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 {
            return Ok(0);
        }
        let max_read = (self.remaining.min(buf.len() as u64)) as usize;
        match self.inner.read(&mut buf[..max_read]) {
            Ok(0) => {
                self.client_err = Some((400, "Bad Request", "incomplete request body".into()));
                Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "incomplete request body",
                ))
            }
            Ok(n) => {
                self.remaining -= n as u64;
                Ok(n)
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Err(e),
            Err(e) => {
                self.client_err = Some((400, "Bad Request", format!("request body read error: {e}")));
                Err(e)
            }
        }
    }
}

/// Streaming HTTP/1.1 chunked transfer-encoding reader verifying trailing CRLF after every chunk
/// and draining bounded trailer lines until the terminating empty line.
struct ChunkedReader<'a, R> {
    inner: &'a mut R,
    chunk_remaining: u64,
    total_read: u64,
    max_bytes: u64,
    done: bool,
    client_err: Option<(u16, &'static str, String)>,
}

impl<'a, R> ChunkedReader<'a, R> {
    fn new(inner: &'a mut R, max_bytes: u64) -> Self {
        Self {
            inner,
            chunk_remaining: 0,
            total_read: 0,
            max_bytes,
            done: false,
            client_err: None,
        }
    }

    fn fail(&mut self, code: u16, reason: &'static str, msg: String) -> std::io::Error {
        self.done = true;
        self.client_err = Some((code, reason, msg.clone()));
        std::io::Error::new(std::io::ErrorKind::InvalidData, msg)
    }
}

impl<R: BufRead> Read for ChunkedReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.done {
            return Ok(0);
        }
        while self.chunk_remaining == 0 {
            let size_line = match read_bounded_line(self.inner, MAX_CHUNK_LINE_BYTES) {
                LineRead::Line(s) => s,
                LineRead::TooLong => {
                    return Err(self.fail(400, "Bad Request", "chunk size line too long".into()));
                }
                LineRead::Eof => {
                    return Err(self.fail(400, "Bad Request", "unexpected EOF reading chunk size".into()));
                }
                LineRead::Io(e) => {
                    return Err(self.fail(400, "Bad Request", format!("chunked read error: {e}")));
                }
            };
            let hex_part = size_line.split(';').next().unwrap_or("").trim();
            let chunk_len = u64::from_str_radix(hex_part, 16)
                .map_err(|_| self.fail(400, "Bad Request", format!("invalid chunk length: {hex_part}")))?;
            if chunk_len == 0 {
                // Drain all HTTP/1.1 trailer lines up to the terminating empty line.
                let mut trailer_bytes = 0usize;
                loop {
                    let budget = MAX_HEADER_BYTES.saturating_sub(trailer_bytes);
                    if budget == 0 {
                        return Err(self.fail(
                            431,
                            "Request Header Fields Too Large",
                            "chunked trailers too large".into(),
                        ));
                    }
                    match read_bounded_line(self.inner, budget) {
                        LineRead::Line(tline) => {
                            trailer_bytes = trailer_bytes.saturating_add(tline.len());
                            if tline.trim_end_matches(['\r', '\n']).is_empty() {
                                self.done = true;
                                return Ok(0);
                            }
                        }
                        LineRead::TooLong => {
                            return Err(self.fail(
                                431,
                                "Request Header Fields Too Large",
                                "chunked trailer line too large".into(),
                            ));
                        }
                        LineRead::Eof => {
                            return Err(self.fail(
                                400,
                                "Bad Request",
                                "truncated chunked trailers".into(),
                            ));
                        }
                        LineRead::Io(e) => {
                            return Err(self.fail(
                                400,
                                "Bad Request",
                                format!("chunked trailer read error: {e}"),
                            ));
                        }
                    }
                }
            }
            if self.total_read.saturating_add(chunk_len) > self.max_bytes {
                return Err(self.fail(
                    413,
                    "Payload Too Large",
                    "chunked body exceeds limit".into(),
                ));
            }
            self.chunk_remaining = chunk_len;
        }

        let max_read = (self.chunk_remaining.min(buf.len() as u64)) as usize;
        let n = match self.inner.read(&mut buf[..max_read]) {
            Ok(0) => {
                return Err(self.fail(400, "Bad Request", "truncated chunk payload".into()));
            }
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => return Err(e),
            Err(e) => {
                return Err(self.fail(400, "Bad Request", format!("chunk payload read error: {e}")));
            }
        };
        self.chunk_remaining -= n as u64;
        self.total_read = self.total_read.saturating_add(n as u64);

        if self.chunk_remaining == 0 {
            let mut crlf = [0u8; 2];
            if let Err(e) = self.inner.read_exact(&mut crlf) {
                return Err(self.fail(400, "Bad Request", format!("missing chunk CRLF: {e}")));
            }
            if crlf != *b"\r\n" {
                return Err(self.fail(400, "Bad Request", "invalid chunk terminator (expected CRLF)".into()));
            }
        }
        Ok(n)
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
