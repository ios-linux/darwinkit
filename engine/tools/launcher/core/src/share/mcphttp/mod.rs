//! MCP over HTTP at /mcp (Streamable HTTP, MCP 2025-06-18): the same tools as `x86sim mcp` (stdio) for an agent on
//! another machine, through the server's tunnels (tailscale serve / funnel, cloudflared) or the LAN.
//!
//! Sessions: each MCP session is its own x86sim mcp process (its stdio bridged here), started by `initialize` and
//! named by the `Mcp-Session-Id` header: pool leases (phone_take) end with the session, as they do with a stdio client.
//! The process runs calls at once (same device: in turn), so an agent's parallel calls don't queue behind a long one.
//! A session ends on DELETE, when its token is revoked or expires, when the server stops, or when it goes quiet:
//! IDLE_FREE without a request and holding no pool device (clients that never send DELETE), IDLE in any case.
//!
//! Answers: SSE when the client takes it (else one JSON answer). Each event has an id (`<stream>.<n>`): a client that
//! lost the connection asks again with GET /mcp and `Last-Event-ID`, and gets the rest, the answer included, for
//! KEEP_STREAM after the call ended. Progress notifications (a call with a progressToken, every 5 s) and a comment
//! every KEEPALIVE keep a tunnel's proxy from closing a long call.
//!
//! Files (files.rs): download links for files a tool's answer names; file_upload_url for files a tool reads.
//!
//! Access: the tools act on this machine as its user (files, builds, installs), so only the server's owner (the main
//! control token, the user's own local client, the tailnet's owner) and agent links get in: full ones (as the owner)
//! and devices-only ones (scope.rs: device tools only, paths only in the session's upload / output folders, optionally
//! one device). View and control links don't. The token comes as `Authorization: Bearer` (or `?t=`), never from the
//! browser cookie; OAuth clients get theirs from oauth.rs. A request carrying an Origin other than its own Host is
//! refused (a web page can't drive it, DNS rebinding included). Every tool call is in the audit log (audit.rs).
use super::server::{Grant, Req, Server};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub mod audit;
mod files;
pub mod oauth;
pub mod scope;
use files::*;
pub use scope::Scope;

/// A session without a request for this long ends, whatever it holds
const IDLE: Duration = Duration::from_secs(30 * 60);
/// ... and after this long when it holds no pool device and no call is under way
const IDLE_FREE: Duration = Duration::from_secs(5 * 60);
/// IDLE_FREE, or X86SIM_MCP_IDLE_FREE_S (tests)
fn idle_free() -> Duration {
    std::env::var("X86SIM_MCP_IDLE_FREE_S").ok().and_then(|v| v.parse().ok()).map(Duration::from_secs).unwrap_or(IDLE_FREE)
}

/// Sessions at a time (each is a process)
const MAX_SESSIONS: usize = 16;
/// An SSE comment this often while a tool runs: a tunnel's proxy closes a quiet response (cloudflared after 100 s)
const KEEPALIVE: Duration = Duration::from_secs(15);
/// A finished answer stream is kept this long for a client that lost the connection (Last-Event-ID)
const KEEP_STREAM: Duration = Duration::from_secs(10 * 60);

/// How long a download or upload link works (and never past its session)
const FILE_TTL: Duration = Duration::from_secs(3600);
/// Download links in one answer at most
const MAX_LINKS: usize = 20;
/// Folders given as .tar.gz (bundles a tool writes); other folders are not offered
const BUNDLES: [&str; 7] = [".xcresult", ".app", ".xcarchive", ".dSYM", ".trace", ".appex", ".framework"];

/// The agent links' labels (after the "link:" every link has): full (as the owner) and devices-only
pub const AGENT_LABEL: &str = "agent:";
pub const AGENT_DEVICES_LABEL: &str = "agent-devices:";

/// A file offered for download, or a path an upload may write once
struct FileEntry {
    path: std::path::PathBuf,
    expires: Instant,
    upload: bool,
}

/// One POST's answers (or a call's progress): events in order, each with its number; done when every request it
/// carried is answered (or cancelled)
pub(super) struct Stream {
    id: String,
    events: Mutex<Vec<Value>>,
    open: AtomicUsize,
    cv: Condvar,
    ended: Mutex<Option<Instant>>,
    batch: bool,
}

impl Stream {
    fn new(requests: usize, batch: bool) -> Arc<Stream> {
        Arc::new(Stream { id: super::random_token()[..12].to_string(), events: Mutex::new(vec![]), open: AtomicUsize::new(requests), cv: Condvar::new(), ended: Mutex::new(None), batch })
    }

    fn push(&self, v: Value, answers: bool) {
        let mut e = self.events.lock().unwrap();
        e.push(v);
        if answers {
            self.answered();
        }
        self.cv.notify_all();
    }

    /// One request fewer to wait for (answered, or cancelled: no answer)
    fn answered(&self) {
        if self.open.fetch_sub(1, Ordering::SeqCst) == 1 {
            *self.ended.lock().unwrap() = Some(Instant::now());
        }
        self.cv.notify_all();
    }

    fn done(&self) -> bool {
        self.open.load(Ordering::SeqCst) == 0
    }

    /// Events from `from` on (waiting up to `wait` for one), and whether the stream is done
    fn since(&self, from: usize, wait: Duration) -> (Vec<Value>, bool) {
        let e = self.events.lock().unwrap();
        let e = if e.len() <= from && !self.done() { self.cv.wait_timeout(e, wait).unwrap().0 } else { e };
        (e.get(from..).map(|s| s.to_vec()).unwrap_or_default(), self.done())
    }
}

/// A request sent to the process, waiting for its answer
struct Pending {
    stream: Arc<Stream>,
    /// tools/call: the tool and its arguments (audit, files), tools/list: Some("") (the list is adjusted)
    tool: Option<String>,
    args: Value,
    method: String,
    t0: Instant,
    progress: Option<String>,
}

pub(super) struct Session {
    id: String,
    grant: Grant,
    scope: Scope,
    /// who it is, for the audit log and the hub
    who: String,
    started: u64,
    /// download and upload capabilities of this session
    files: Mutex<HashMap<String, FileEntry>>,
    pid: u32,
    child: Mutex<Child>,
    stdin: Mutex<Option<ChildStdin>>,
    pending: Mutex<HashMap<String, Pending>>,
    /// progressToken -> the stream its notifications go to
    progress: Mutex<HashMap<String, Arc<Stream>>>,
    /// answer streams, for a client resuming one (Last-Event-ID)
    streams: Mutex<HashMap<String, Arc<Stream>>>,
    last: Mutex<Instant>,
    dead: AtomicBool,
    /// the public address the session was opened at (download links)
    base: Mutex<String>,
}

impl Session {
    fn write(&self, msg: &Value) -> Result<(), String> {
        let mut s = self.stdin.lock().unwrap();
        let w = s.as_mut().ok_or("session ended")?;
        writeln!(w, "{msg}").and_then(|_| w.flush()).map_err(|e| format!("x86sim-mcp: {e}"))
    }

    /// Ends the process: stdin closed (its loop ends and it lets its leases go), killed after 5 s,
    /// and removes this session's isolated upload/output scratch directories.
    fn end(&self) {
        self.dead.store(true, Ordering::SeqCst);
        *self.stdin.lock().unwrap() = None;
        let mut c = self.child.lock().unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        let mut exited = false;
        while Instant::now() < end {
            if matches!(c.try_wait(), Ok(Some(_))) {
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if !exited {
            let _ = c.kill();
            let _ = c.wait();
        }
        drop(c);
        scope::cleanup_session_dirs(&self.id);
    }

    /// The process's answers and notifications, to the requests' streams (reader thread)
    fn read(self: &Arc<Self>, out: std::process::ChildStdout) {
        for line in BufReader::new(out).lines() {
            let Ok(line) = line else { break };
            let Ok(mut v) = serde_json::from_str::<Value>(&line) else { continue };
            if v["method"] == "notifications/progress" {
                let tok = v["params"]["progressToken"].to_string();
                if let Some(st) = self.progress.lock().unwrap().get(&tok) {
                    st.push(v, false);
                }
                continue;
            }
            let Some(id) = v.get("id").map(|i| i.to_string()) else { continue };
            let Some(p) = self.pending.lock().unwrap().remove(&id) else { continue };
            if let Some(t) = &p.progress {
                self.progress.lock().unwrap().remove(t);
            }
            match p.method.as_str() {
                "tools/list" => {
                    if let Some(t) = v["result"]["tools"].as_array_mut() {
                        self.scope.list(t);
                    }
                }
                "resources/list" => {
                    if let Some(r) = v["result"]["resources"].as_array_mut() {
                        self.scope.filter_resources(r);
                    }
                }
                "tools/call" => {
                    let base = self.base.lock().unwrap().clone();
                    offer_files(self, &base, &mut v["result"]);
                    audit::call(self, p.tool.as_deref().unwrap_or(""), &p.args, &v["result"], p.t0.elapsed());
                }
                _ => {}
            }
            p.stream.push(v, true);
        }
        // the process ended: every call still waiting gets an error
        self.dead.store(true, Ordering::SeqCst);
        let left: Vec<(String, Pending)> = self.pending.lock().unwrap().drain().collect();
        for (id, p) in left {
            p.stream.push(rpc_error(serde_json::from_str(&id).unwrap_or(Value::Null), -32603, "x86sim mcp exited"), true);
        }
    }
}

#[derive(Default)]
pub struct Sessions {
    map: Mutex<HashMap<String, Arc<Session>>>,
    reaper: AtomicBool,
}

impl Sessions {
    /// Every session ended (the server stops)
    pub fn end_all(&self) {
        let all: Vec<_> = self.map.lock().unwrap().drain().map(|(_, s)| s).collect();
        for s in all {
            s.end();
        }
    }

    pub fn count(&self) -> usize {
        self.map.lock().unwrap().len()
    }

    /// The session `id` if it is this grant's token's and alive (another token's is as good as none)
    fn mine(&self, id: &str, g: &Grant) -> Option<Arc<Session>> {
        self.map.lock().unwrap().get(id).filter(|x| x.grant.token == g.token && !x.dead.load(Ordering::SeqCst)).cloned()
    }

    /// The sessions now (the hub's Share, GET /api/mcp/sessions): never their ids or tokens
    pub fn list(&self) -> Vec<Value> {
        let m = self.map.lock().unwrap();
        let mut v: Vec<Value> = m
            .values()
            .map(|x| {
                json!({"who": x.who, "scope": x.scope.describe(), "started": x.started, "idle_s": x.last.lock().unwrap().elapsed().as_secs(),
                       "calls": x.pending.lock().unwrap().values().filter(|p| p.method == "tools/call").count(), "pool_devices": crate::pool::leases_held_by(x.pid)})
            })
            .collect();
        v.sort_by_key(|x| x["started"].as_u64());
        v
    }

    /// Ends the sessions of a token (a link revoked from the hub ends them at once)
    pub fn end_token(&self, token_prefix: &str) {
        let gone: Vec<Arc<Session>> = {
            let mut m = self.map.lock().unwrap();
            let ids: Vec<String> = m.iter().filter(|(_, x)| x.grant.token.as_deref().is_some_and(|t| t.starts_with(token_prefix))).map(|(k, _)| k.clone()).collect();
            ids.iter().filter_map(|k| m.remove(k)).collect()
        };
        for x in gone {
            std::thread::spawn(move || x.end());
        }
    }
}

/// May this grant use /mcp: the owner, or an agent link
pub fn allowed(g: &Grant) -> bool {
    g.role == super::Role::Control && (g.owner || g.agent.is_some())
}

fn spawn(srv: &Arc<Server>, g: &Grant, base: String) -> Result<Arc<Session>, String> {
    let id = super::random_token();
    let scope = Scope::of_session(g, &id);
    let exe = crate::aot::bin();
    let mut cmd = Command::new(&exe);
    cmd.arg("mcp").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
    if let Scope::Devices { ref phone, .. } = scope {
        cmd.env("X86SIM_MCP_DEVICES_ONLY", "1");
        if let Some(p) = phone {
            cmd.env("X86SIM_MCP_ALLOWED_PHONE", p);
        }
    }
    let mut child = crate::proc_guard::spawn_guarded(&mut cmd).map_err(|e| format!("starting {}: {e}", exe.display()))?;
    let stdin = child.stdin.take();
    let out = child.stdout.take().ok_or("x86sim-mcp: no stdout")?;
    let x = Arc::new(Session {
        id: id.clone(),
        grant: g.clone(),
        scope,
        who: who(srv, g),
        started: super::now_s(),
        files: Mutex::new(HashMap::new()),
        pid: child.id(),
        child: Mutex::new(child),
        stdin: Mutex::new(stdin),
        pending: Mutex::new(HashMap::new()),
        progress: Mutex::new(HashMap::new()),
        streams: Mutex::new(HashMap::new()),
        last: Mutex::new(Instant::now()),
        dead: AtomicBool::new(false),
        base: Mutex::new(base),
    });
    let r = x.clone();
    std::thread::spawn(move || r.read(out));
    srv.mcp.map.lock().unwrap().insert(id.clone(), x.clone());
    tracing::info!(session = &id[..6], "MCP session started ({}, {})", x.who, x.scope.describe());
    audit::event(&x, "session started");
    Ok(x)
}

fn status_line(code: u16) -> &'static str {
    match code {
        200 => "200 OK",
        202 => "202 Accepted",
        201 => "201 Created",
        204 => "204 No Content",
        302 => "302 Found",
        400 => "400 Bad Request",
        401 => "401 Unauthorized",
        403 => "403 Forbidden",
        404 => "404 Not Found",
        405 => "405 Method Not Allowed",
        406 => "406 Not Acceptable",
        415 => "415 Unsupported Media Type",
        429 => "429 Too Many Requests",
        _ => "500 Internal Server Error",
    }
}

pub(super) fn reply(s: &mut TcpStream, code: u16, extra: &[(&str, String)], body: Option<&Value>) {
    let b = body.map(|v| v.to_string()).unwrap_or_default();
    let mut h = format!("HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n", status_line(code), b.len());
    if body.is_some() {
        h.push_str("Content-Type: application/json\r\n");
    }
    for (k, v) in extra {
        // Strip CR/LF from headers as defense-in-depth against HTTP response splitting.
        let clean_k = k.replace(['\r', '\n'], "");
        let clean_v = v.replace(['\r', '\n'], "");
        h.push_str(&format!("{clean_k}: {clean_v}\r\n"));
    }
    h.push_str("\r\n");
    let _ = s.write_all(h.as_bytes());
    let _ = s.write_all(b.as_bytes());
}

fn rpc_error(id: Value, code: i64, msg: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": msg}})
}

fn tool_error(id: &Value, msg: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": msg}], "isError": true}})
}

/// A request's Origin, when it has one, is its own Host (a browser's same-origin request): rejects `null`, `file://`,
/// empty hosts, userinfo/path tricks, and any foreign host.
pub(super) fn origin_ok(req: &Req) -> bool {
    match req.headers.get("origin") {
        None => true,
        Some(o) => {
            let Some(oh) = super::server::origin_host(o) else { return false };
            let host = req.headers.get("host").map(String::as_str).unwrap_or("");
            !host.is_empty() && oh.eq_ignore_ascii_case(host)
        }
    }
}

pub fn handle(srv: &Arc<Server>, mut s: TcpStream, mut req: Req) {
    // a file link: its capability is the key (an agent's curl sends no header)
    if req.path.starts_with("/mcp/files/") || req.path.starts_with("/mcp/upload/") {
        return files(srv, s, req);
    }
    if req.path != "/mcp" {
        return reply(&mut s, 404, &[], Some(&json!({"error": "not found"})));
    }
    if !origin_ok(&req) {
        return reply(&mut s, 403, &[], Some(&json!({"error": "Origin not allowed"})));
    }
    // the browser's cookie is not a way in here: an MCP client sends its token itself
    req.headers.remove("cookie");
    let Some(g) = srv.grant(&req) else {
        // where an OAuth client finds how to get a token (RFC 9728)
        let meta = format!("{}/.well-known/oauth-protected-resource", public_base(&req));
        return reply(
            &mut s,
            401,
            &[("WWW-Authenticate", format!("Bearer realm=\"x86sim\", resource_metadata=\"{meta}\""))],
            Some(&json!({"error": "a token is needed: Authorization: Bearer <token> (x86sim serve link --agent), or OAuth"})),
        );
    };
    if !allowed(&g) {
        return reply(&mut s, 403, &[], Some(&json!({"error": "MCP needs the server's owner token or an agent link (x86sim serve link --agent); view and control links can't"})));
    }
    let sessions = &srv.mcp;
    if !sessions.reaper.swap(true, Ordering::Relaxed) {
        let srv = srv.clone();
        std::thread::spawn(move || reap(&srv));
    }
    let sid = req.headers.get("mcp-session-id").cloned();
    match req.method.as_str() {
        "DELETE" => {
            let Some(sid) = sid else { return reply(&mut s, 400, &[], Some(&json!({"error": "Mcp-Session-Id missing"}))) };
            if sessions.mine(&sid, &g).is_none() {
                return reply(&mut s, 404, &[], Some(&json!({"error": "no such session"})));
            }
            if let Some(x) = sessions.map.lock().unwrap().remove(&sid) {
                audit::event(&x, "session ended (DELETE)");
                x.end();
            }
            reply(&mut s, 204, &[], None)
        }
        // only to resume an answer stream (Last-Event-ID): no stream the server opens by itself
        "GET" => {
            let (Some(sid), Some(last)) = (sid, req.headers.get("last-event-id").cloned()) else {
                return reply(&mut s, 405, &[("Allow", "POST, DELETE".into())], None);
            };
            let Some(x) = sessions.mine(&sid, &g) else { return reply(&mut s, 404, &[], Some(&rpc_error(Value::Null, -32001, "no such session (ended or expired): initialize again"))) };
            let (stream_id, n) = last.rsplit_once('.').map(|(a, b)| (a.to_string(), b.parse::<usize>().unwrap_or(0))).unwrap_or((last.clone(), 0));
            let Some(st) = x.streams.lock().unwrap().get(&stream_id).cloned() else {
                return reply(&mut s, 404, &[], Some(&json!({"error": "that stream is gone"})));
            };
            *x.last.lock().unwrap() = Instant::now();
            sse(&mut s, &st, n, &[])
        }
        "POST" => post(srv, s, &req, g, sid),
        _ => reply(&mut s, 405, &[("Allow", "GET, POST, DELETE".into())], None),
    }
}

/// The stream's events from `from` as SSE (ids `<stream>.<n>`), comments while it is quiet, until it is done or the
/// client goes away (the stream stays for a resume)
fn sse(s: &mut TcpStream, st: &Arc<Stream>, from: usize, extra: &[(&str, String)]) {
    let mut h = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: close\r\nX-Accel-Buffering: no\r\nX-Content-Type-Options: nosniff\r\n".to_string();
    for (k, v) in extra {
        h.push_str(&format!("{k}: {v}\r\n"));
    }
    h.push_str("\r\n");
    if s.write_all(h.as_bytes()).is_err() {
        return;
    }
    let _ = s.set_write_timeout(Some(Duration::from_secs(30)));
    let mut n = from;
    loop {
        let (evs, done) = st.since(n, KEEPALIVE);
        if evs.is_empty() && !done {
            if s.write_all(b": keepalive\n\n").is_err() {
                return;
            }
            continue;
        }
        for v in evs {
            n += 1;
            if s.write_all(format!("id: {}.{n}\nevent: message\ndata: {v}\n\n", st.id).as_bytes()).is_err() {
                return;
            }
        }
        if done && st.events.lock().unwrap().len() <= n {
            break;
        }
    }
    let _ = s.flush();
}

fn post(srv: &Arc<Server>, mut s: TcpStream, req: &Req, g: Grant, sid: Option<String>) {
    let sessions = &srv.mcp;
    if !req.headers.get("content-type").is_some_and(|c| c.split(';').next().is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json"))) {
        return reply(&mut s, 415, &[], Some(&json!({"error": "Content-Type: application/json"})));
    }
    let body: Value = match serde_json::from_slice(&req.body) {
        Ok(v) => v,
        Err(e) => return reply(&mut s, 400, &[], Some(&rpc_error(Value::Null, -32700, &format!("parse error: {e}")))),
    };
    // a batch (MCP 2025-03-26) or one message
    let batch = body.is_array();
    let msgs: Vec<Value> = match body {
        Value::Array(a) if !a.is_empty() => a,
        Value::Array(_) => return reply(&mut s, 400, &[], Some(&rpc_error(Value::Null, -32600, "empty batch"))),
        v => vec![v],
    };
    let init = msgs.iter().any(|m| m["method"] == "initialize");
    let base = public_base(req);
    let (sess, new_id) = match (sid, init) {
        (None, true) => {
            if msgs.len() > 1 {
                return reply(&mut s, 400, &[], Some(&rpc_error(Value::Null, -32600, "initialize goes alone")));
            }
            if sessions.count() >= MAX_SESSIONS {
                return reply(&mut s, 429, &[], Some(&json!({"error": format!("{MAX_SESSIONS} MCP sessions already: end one (DELETE /mcp) or wait")})));
            }
            match spawn(srv, &g, base.clone()) {
                Ok(x) => {
                    let id = x.id.clone();
                    (x, Some(id))
                }
                Err(e) => return reply(&mut s, 500, &[], Some(&rpc_error(msgs[0]["id"].clone(), -32603, &e))),
            }
        }
        (None, false) => return reply(&mut s, 400, &[], Some(&rpc_error(Value::Null, -32600, "Mcp-Session-Id missing: initialize first"))),
        (Some(_), true) => return reply(&mut s, 400, &[], Some(&rpc_error(Value::Null, -32600, "initialize starts a new session: send it without Mcp-Session-Id"))),
        (Some(id), false) => match sessions.mine(&id, &g) {
            Some(x) => (x, None),
            None => return reply(&mut s, 404, &[], Some(&rpc_error(Value::Null, -32001, "no such session (ended or expired): initialize again"))),
        },
    };
    *sess.last.lock().unwrap() = Instant::now();
    *sess.base.lock().unwrap() = base.clone();
    let requests = msgs.iter().filter(|m| m.get("method").is_some() && m.get("id").is_some()).count();
    let mut extra = vec![];
    if let Some(id) = &new_id {
        extra.push(("Mcp-Session-Id", id.clone()));
    }
    let st = Stream::new(requests, batch);
    if requests > 0 {
        sess.streams.lock().unwrap().insert(st.id.clone(), st.clone());
    }
    for m in &msgs {
        let method = m["method"].as_str().unwrap_or("");
        let id = m.get("id").filter(|_| !method.is_empty()).cloned();
        // the client stopped waiting for a call: its answer won't come (the process drops it)
        if method == "notifications/cancelled" {
            let key = m["params"]["requestId"].to_string();
            if let Some(p) = sess.pending.lock().unwrap().remove(&key) {
                if let Some(t) = &p.progress {
                    sess.progress.lock().unwrap().remove(t);
                }
                audit::call(&sess, p.tool.as_deref().unwrap_or(""), &p.args, &json!({"isError": true, "content": [{"type": "text", "text": "cancelled"}]}), p.t0.elapsed());
                p.stream.answered();
            }
            let _ = sess.write(m);
            continue;
        }
        let Some(id) = id else {
            let _ = sess.write(m);
            continue;
        };
        let mut m = m.clone();
        let mut tool = None;
        let args = m["params"]["arguments"].clone();
        if method == "tools/call" {
            let name = m["params"]["name"].as_str().unwrap_or("").to_string();
            // this bridge's own tool
            if name == UPLOAD_TOOL {
                let r = upload_url(&sess, &base, &args);
                audit::call(&sess, &name, &args, &r, Duration::ZERO);
                st.push(json!({"jsonrpc": "2.0", "id": id, "result": r}), true);
                continue;
            }
            // what the link may do (devices-only links)
            if let Err(e) = sess.scope.check(&name, &mut m["params"]["arguments"]) {
                let r = tool_error(&id, &e);
                audit::call(&sess, &name, &args, &r["result"], Duration::ZERO);
                st.push(r, true);
                continue;
            }
            m = default_paths(&sess, &m);
            tool = Some(name);
        } else if method == "resources/read" {
            let uri = m["params"]["uri"].as_str().unwrap_or("");
            if let Err(e) = sess.scope.check_resource_uri(uri) {
                audit::call(
                    &sess,
                    "resources/read",
                    &m["params"],
                    &json!({"isError": true, "content": [{"type": "text", "text": e}]}),
                    Duration::ZERO,
                );
                st.push(rpc_error(id, -32602, &e), true);
                continue;
            }
        }
        let progress = m["params"]["_meta"].get("progressToken").map(|t| t.to_string());
        if let Some(t) = &progress {
            sess.progress.lock().unwrap().insert(t.clone(), st.clone());
        }
        sess.pending.lock().unwrap().insert(id.to_string(), Pending { stream: st.clone(), tool, args: m["params"]["arguments"].clone(), method: method.to_string(), t0: Instant::now(), progress });
        if let Err(e) = sess.write(&m) {
            if sess.pending.lock().unwrap().remove(&id.to_string()).is_some() {
                st.push(rpc_error(id, -32603, &e), true);
            }
        }
    }
    if requests == 0 {
        // notifications and responses only: handed over, nothing to answer
        return reply(&mut s, 202, &extra, None);
    }
    if req.headers.get("accept").is_some_and(|a| a.contains("text/event-stream")) {
        return sse(&mut s, &st, 0, &extra);
    }
    // plain JSON: the answers once all are in (no progress, no resume)
    loop {
        let (_, done) = st.since(usize::MAX, Duration::from_secs(60));
        if done {
            break;
        }
    }
    let answers: Vec<Value> = st.events.lock().unwrap().iter().filter(|v| v.get("id").is_some()).cloned().collect();
    sess.streams.lock().unwrap().remove(&st.id);
    let body = if st.batch { Value::Array(answers) } else { answers.into_iter().next().unwrap_or(Value::Null) };
    reply(&mut s, 200, &extra, Some(&body))
}

/// Who a session is (audit, hub): the local user, the tailnet's owner, the owner's token, or a link by its label and id
fn who(srv: &Arc<Server>, g: &Grant) -> String {
    match &g.token {
        None => "this machine's user".into(),
        Some(t) if g.owner => format!("owner token {}…", &t[..6.min(t.len())]),
        Some(t) => format!("{} {}…", srv.link_label(t).unwrap_or_else(|| "agent link".into()), &t[..6.min(t.len())]),
    }
}

/// Ends sessions that went quiet, whose token no longer works (revoked, expired) or whose process died; forgets old
/// answer streams; clears old uploads and outputs
fn reap(srv: &Arc<Server>) {
    let mut n = 0u64;
    loop {
        std::thread::sleep(Duration::from_secs(20));
        n += 1;
        let gone: Vec<(Arc<Session>, &str)> = {
            let mut m = srv.mcp.map.lock().unwrap();
            let mut ids = vec![];
            for (k, x) in m.iter() {
                let idle = x.last.lock().unwrap().elapsed();
                let busy = !x.pending.lock().unwrap().is_empty();
                let why = if !srv.still_valid(&x.grant) {
                    Some("its token was revoked or expired")
                } else if x.dead.load(Ordering::SeqCst) {
                    Some("its process ended")
                } else if idle > IDLE && !busy {
                    Some("idle")
                } else if idle > idle_free() && !busy && crate::pool::leases_held_by(x.pid) == 0 {
                    Some("idle, holding no device")
                } else {
                    None
                };
                if let Some(w) = why {
                    ids.push((k.clone(), w));
                }
            }
            ids.into_iter().filter_map(|(k, w)| m.remove(&k).map(|x| (x, w))).collect()
        };
        for (x, why) in gone {
            tracing::info!(session = &x.id[..6], "MCP session ended ({why})");
            audit::event(&x, &format!("session ended ({why})"));
            std::thread::spawn(move || x.end());
        }
        for x in srv.mcp.map.lock().unwrap().values() {
            x.streams.lock().unwrap().retain(|_, st| st.ended.lock().unwrap().is_none_or(|t| t.elapsed() < KEEP_STREAM));
        }
        // once an hour: uploads and outputs older than a day
        if n % 180 == 1 {
            files::clean_old(Duration::from_secs(86400));
        }
    }
}
