//! Host-only `0o700` Unix-socket native Debug Adapter Protocol (DAP) server (`darwinkit debug --dap`,
//! `FEAT-S-DX` / Wave S + `SEC-1`).
//!
//! Architecture:
//! - Binds a host-only `0o700` runtime directory + `0o600` Unix socket (never inside guest `/tmp`!)
//!   with `SO_PEERCRED` host-UID & host-namespace enforcement on Linux (`SEC-1` hardened).
//! - Speaks standard Debug Adapter Protocol (`Content-Length: N\r\n\r\n{JSON}` framing, bounded
//!   to 16 MiB against memory DoS).
//! - Includes bidirectional Windows `sourceMap` path translation (`C:\Users\dev\App\Main.swift` <->
//!   `/mnt/c/Users/dev/App/Main.swift`, `\\?\C:\...`, `\\wsl$\<distro>\...`, and explicit
//!   `--source-map` prefix rules) applied transparently to inbound `setBreakpoints` requests and
//!   outbound `stackTrace` / `breakpoint` / `loadedSource` responses/events!
//! - Proxies seamlessly to host `lldb-dap` on Unix via [`LldbDapBackend`] and exposes [`DapBackend`]
//!   so all protocol handling and path translation are unit-tested deterministically on Linux and Windows.

use crate::mcp_path::{is_windows_path, translate_win_path_with, WinPathProxyConfig};
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path};

/// Maximum DAP message body bytes (16 MiB, prevents untrusted Content-Length OOM).
pub const MAX_DAP_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Maximum HTTP-style DAP headers per frame.
pub const MAX_DAP_HEADERS: usize = 64;
/// Maximum single header line length.
pub const MAX_DAP_HEADER_LINE: u64 = 4096;

/// One bidirectional source-path rewrite rule (`guest_prefix` <-> `host_prefix`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceMapRule {
    /// Path prefix recorded in DWARF / Linux / WSL2 build output (e.g. `"/mnt/c/Users/dev/App"`).
    pub guest_prefix: String,
    /// Path prefix used by the IDE on the developer's host (e.g. `r"C:\Users\dev\App"`).
    pub host_prefix: String,
}

/// Bidirectional DAP `sourceMap` translator (Windows IDE host <-> Linux/WSL2 DWARF guest).
#[derive(Clone, Debug, Default)]
pub struct SourceMap {
    rules: Vec<SourceMapRule>,
    win_cfg: WinPathProxyConfig,
}

fn normalize_slashes(p: &str) -> String {
    p.replace('\\', "/")
}

fn trim_trailing_slash(p: &str) -> &str {
    if p.len() > 1 {
        p.trim_end_matches(['/', '\\'])
    } else {
        p
    }
}

fn has_unsafe_path_chars(p: &str) -> bool {
    p.is_empty()
        || p.contains('\0')
        || p.chars().any(char::is_control)
        || Path::new(&normalize_slashes(p))
            .components()
            .any(|c| matches!(c, Component::ParentDir))
}

impl SourceMap {
    pub fn new(mut rules: Vec<SourceMapRule>) -> Self {
        // Longest prefixes first so specific subdirectories win over drive roots.
        rules.sort_by(|a, b| b.guest_prefix.len().cmp(&a.guest_prefix.len()));
        Self {
            rules,
            win_cfg: WinPathProxyConfig::default(),
        }
    }

    pub fn with_wsl_mount_root(mut self, root: impl Into<String>) -> Self {
        self.win_cfg.wsl_mount_root = root.into();
        self
    }

    /// Parses `GUEST=HOST` CLI arguments (e.g. `/workspace=C:\Users\dev\repo`).
    pub fn parse_cli_specs(specs: &[String]) -> Result<Self> {
        let mut rules = Vec::with_capacity(specs.len());
        for s in specs {
            let Some((g, h)) = s.split_once('=') else {
                bail!("invalid --source-map {s:?}: expected GUEST_PREFIX=HOST_PREFIX");
            };
            ensure!(!g.is_empty() && !h.is_empty(), "empty prefix in --source-map {s:?}");
            ensure!(!has_unsafe_path_chars(g) && !has_unsafe_path_chars(h), "unsafe --source-map {s:?}");
            rules.push(SourceMapRule {
                guest_prefix: trim_trailing_slash(g).to_string(),
                host_prefix: trim_trailing_slash(h).to_string(),
            });
        }
        Ok(Self::new(rules))
    }

    /// Parses DAP `attach`/`launch` `arguments.sourceMap` (either `{"/guest": "C:\\host"}` object
    /// or `[["/guest", "C:\\host"], ...]` array of pairs, matching CodeLLDB & lldb-dap conventions).
    pub fn from_dap_value(v: &Value) -> Result<Self> {
        let mut rules = Vec::new();
        match v {
            Value::Object(map) => {
                for (g, hv) in map {
                    let Some(h) = hv.as_str() else { continue };
                    if !has_unsafe_path_chars(g) && !has_unsafe_path_chars(h) {
                        rules.push(SourceMapRule {
                            guest_prefix: trim_trailing_slash(g).to_string(),
                            host_prefix: trim_trailing_slash(h).to_string(),
                        });
                    }
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    if let Some(pair) = item.as_array().filter(|a| a.len() == 2) {
                        if let (Some(g), Some(h)) = (pair[0].as_str(), pair[1].as_str()) {
                            if !has_unsafe_path_chars(g) && !has_unsafe_path_chars(h) {
                                rules.push(SourceMapRule {
                                    guest_prefix: trim_trailing_slash(g).to_string(),
                                    host_prefix: trim_trailing_slash(h).to_string(),
                                });
                            }
                        }
                    }
                }
            }
            Value::Null => {}
            _ => bail!("sourceMap must be an object or array of [guest, host] pairs"),
        }
        Ok(Self::new(rules))
    }

    /// Translates an IDE/host path (e.g. Windows `C:\Users\dev\App.swift`) to the Linux/DWARF path.
    pub fn host_to_guest(&self, host_path: &str) -> Result<String> {
        ensure!(!has_unsafe_path_chars(host_path), "unsafe source path {host_path:?}");
        let stripped = crate::strip_win_verbatim_str(host_path);
        let norm_in = normalize_slashes(&stripped);
        let norm_in_lower = norm_in.to_ascii_lowercase();

        // Check explicit rules sorted by host_prefix length descending.
        let mut by_host: Vec<&SourceMapRule> = self.rules.iter().collect();
        by_host.sort_by(|a, b| b.host_prefix.len().cmp(&a.host_prefix.len()));
        for r in by_host {
            let hp = normalize_slashes(trim_trailing_slash(&r.host_prefix));
            let hp_lower = hp.to_ascii_lowercase();
            let win_rule = is_windows_path(&r.host_prefix);
            let matched = if win_rule {
                norm_in_lower == hp_lower || norm_in_lower.starts_with(&format!("{hp_lower}/"))
            } else {
                norm_in == hp || norm_in.starts_with(&format!("{hp}/"))
            };
            if matched {
                let tail = &norm_in[hp.len()..];
                let gp = trim_trailing_slash(&r.guest_prefix);
                return Ok(format!("{gp}{tail}"));
            }
        }

        // Automatic fallback for Windows drive / WSL UNC paths.
        if is_windows_path(host_path) {
            return translate_win_path_with(host_path, &self.win_cfg);
        }
        Ok(host_path.to_string())
    }

    /// Translates a Linux/DWARF guest path back to the IDE's host path (Windows `C:\...` if mapped).
    pub fn guest_to_host(&self, guest_path: &str) -> String {
        if has_unsafe_path_chars(guest_path) {
            return guest_path.to_string();
        }
        let norm_in = normalize_slashes(guest_path);
        for r in &self.rules {
            let gp = normalize_slashes(trim_trailing_slash(&r.guest_prefix));
            if norm_in == gp || norm_in.starts_with(&format!("{gp}/")) {
                let tail = &norm_in[gp.len()..];
                let use_backslash = r.host_prefix.contains('\\') || is_windows_path(&r.host_prefix);
                let hp = trim_trailing_slash(&r.host_prefix);
                return if use_backslash {
                    format!("{hp}{}", tail.replace('/', "\\"))
                } else {
                    format!("{hp}{tail}")
                };
            }
        }

        // Automatic reverse mapping for `/mnt/<drive>/...` -> `<DRIVE>:\...`
        let mount = format!("{}/", self.win_cfg.wsl_mount_root.trim_end_matches('/'));
        if let Some(rest) = norm_in.strip_prefix(&mount) {
            let b = rest.as_bytes();
            if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b'/' {
                let drive = (b[0] as char).to_ascii_uppercase();
                let tail = rest[2..].replace('/', "\\");
                return format!("{drive}:\\{tail}");
            }
        }
        guest_path.to_string()
    }

    /// Rewrites `source.path` fields inside an inbound DAP request (`setBreakpoints`, etc.).
    pub fn rewrite_inbound_request(&self, msg: &mut Value) -> Result<()> {
        if msg["type"] != "request" {
            return Ok(());
        }
        match msg["command"].as_str().unwrap_or("") {
            "setBreakpoints" => {
                if let Some(p) = msg["arguments"]["source"]["path"].as_str().map(str::to_string) {
                    let mapped = self.host_to_guest(&p)?;
                    msg["arguments"]["source"]["path"] = json!(mapped);
                }
            }
            "launch" | "attach" => {
                for key in ["program", "cwd"] {
                    if let Some(p) = msg["arguments"][key].as_str().map(str::to_string) {
                        if is_windows_path(&p) {
                            let mapped = self.host_to_guest(&p)?;
                            msg["arguments"][key] = json!(mapped);
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Rewrites `source.path` fields inside outbound DAP responses & events (`stackTrace`,
    /// `setBreakpoints`, `loadedSource`, `breakpoint`).
    pub fn rewrite_outbound_message(&self, msg: &mut Value) {
        fn visit(sm: &SourceMap, v: &mut Value) {
            match v {
                Value::Object(map) => {
                    if let Some(Value::Object(src)) = map.get_mut("source") {
                        if let Some(Value::String(p)) = src.get_mut("path") {
                            *p = sm.guest_to_host(p);
                        }
                    }
                    for val in map.values_mut() {
                        visit(sm, val);
                    }
                }
                Value::Array(arr) => {
                    for val in arr {
                        visit(sm, val);
                    }
                }
                _ => {}
            }
        }
        visit(self, msg);
    }
}

/// Reads one Content-Length-framed DAP JSON message, enforcing strict header & 16 MiB body caps.
pub fn read_dap_frame(r: &mut impl BufRead) -> Result<Option<Value>> {
    let mut content_len: Option<usize> = None;
    let mut saw_blank = false;
    for _ in 0..MAX_DAP_HEADERS {
        let mut line = String::new();
        let n = (&mut *r)
            .take(MAX_DAP_HEADER_LINE + 1)
            .read_line(&mut line)
            .context("reading DAP header")?;
        if n == 0 {
            return Ok(None);
        }
        ensure!(
            line.len() as u64 <= MAX_DAP_HEADER_LINE,
            "DAP header line exceeds {MAX_DAP_HEADER_LINE} bytes"
        );
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            saw_blank = true;
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                let parsed = v
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| anyhow!("invalid DAP Content-Length {v:?}"))?;
                content_len = Some(parsed);
            }
        }
    }
    ensure!(saw_blank, "DAP header block exceeded {MAX_DAP_HEADERS} lines");
    let len = content_len.ok_or_else(|| anyhow!("DAP frame missing Content-Length header"))?;
    ensure!(
        len <= MAX_DAP_FRAME_BYTES,
        "DAP frame size {len} exceeds maximum {MAX_DAP_FRAME_BYTES} bytes"
    );
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).context("reading DAP body")?;
    let val: Value = serde_json::from_slice(&buf).context("parsing DAP JSON body")?;
    Ok(Some(val))
}

/// Writes one Content-Length-framed DAP JSON message.
pub fn write_dap_frame(w: &mut impl Write, msg: &Value) -> Result<()> {
    let body = serde_json::to_vec(msg).context("serializing DAP message")?;
    ensure!(
        body.len() <= MAX_DAP_FRAME_BYTES,
        "outbound DAP message exceeds {MAX_DAP_FRAME_BYTES} bytes"
    );
    write!(w, "Content-Length: {}\r\n\r\n", body.len())?;
    w.write_all(&body)?;
    w.flush()?;
    Ok(())
}

/// Pluggable debugger backend behind [`DapAdapter`] (host `lldb-dap` in production, mock in tests).
pub trait DapBackend: Send {
    /// Forwards a rewritten DAP request to the debugger backend and returns its response + any events.
    fn handle(&mut self, request: &Value) -> Result<(Value, Vec<Value>)>;
}

/// Stateful native DAP adapter wrapping a [`DapBackend`] with `sourceMap` translation and
/// capabilities negotiation.
pub struct DapAdapter<B: DapBackend> {
    backend: B,
    source_map: SourceMap,
    seq: i64,
    initialized: bool,
    disconnected: bool,
}

impl<B: DapBackend> DapAdapter<B> {
    pub fn new(backend: B, source_map: SourceMap) -> Self {
        Self {
            backend,
            source_map,
            seq: 0,
            initialized: false,
            disconnected: false,
        }
    }

    pub fn source_map(&self) -> &SourceMap {
        &self.source_map
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    fn next_seq(&mut self) -> i64 {
        self.seq += 1;
        self.seq
    }

    fn error_response(&mut self, req: &Value, message: &str) -> Value {
        json!({
            "seq": self.next_seq(),
            "type": "response",
            "request_seq": req["seq"].as_i64().unwrap_or(0),
            "success": false,
            "command": req["command"].as_str().unwrap_or(""),
            "message": message,
        })
    }

    /// Processes a single incoming DAP request and returns outbound messages (response + events).
    pub fn dispatch(&mut self, mut req: Value) -> Vec<Value> {
        let cmd = req["command"].as_str().unwrap_or("").to_string();
        if matches!(cmd.as_str(), "attach" | "launch") {
            if let Some(sm_val) = req["arguments"].get("sourceMap") {
                if let Ok(extra) = SourceMap::from_dap_value(sm_val) {
                    let mut merged = extra.rules;
                    merged.extend(self.source_map.rules.clone());
                    self.source_map = SourceMap::new(merged)
                        .with_wsl_mount_root(self.source_map.win_cfg.wsl_mount_root.clone());
                }
            }
        }
        if let Err(e) = self.source_map.rewrite_inbound_request(&mut req) {
            return vec![self.error_response(&req, &format!("{e:#}"))];
        }
        if cmd == "initialize" {
            self.initialized = true;
        }
        if cmd == "disconnect" || cmd == "terminate" {
            self.disconnected = true;
        }
        match self.backend.handle(&req) {
            Ok((mut resp, mut events)) => {
                self.source_map.rewrite_outbound_message(&mut resp);
                let mut out = Vec::with_capacity(1 + events.len());
                out.push(resp);
                for mut ev in events.drain(..) {
                    self.source_map.rewrite_outbound_message(&mut ev);
                    out.push(ev);
                }
                out
            }
            Err(e) => vec![self.error_response(&req, &format!("{e:#}"))],
        }
    }

    /// Runs a framed DAP session over any `Read`/`Write` pair (Unix socket stream or stdio).
    pub fn serve_io(&mut self, reader: impl Read, mut writer: impl Write) -> Result<()> {
        let mut br = BufReader::new(reader);
        while let Some(req) = read_dap_frame(&mut br)? {
            for msg in self.dispatch(req) {
                write_dap_frame(&mut writer, &msg)?;
            }
            if self.disconnected {
                break;
            }
        }
        Ok(())
    }
}

/// Host-only `0o700` Unix socket directory and listener (`SEC-1` hardened; Linux/Unix only).
#[cfg(unix)]
pub mod unix_socket {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    use std::os::unix::io::AsRawFd;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::process::{Child, ChildStdin, ChildStdout, Stdio};

    /// Returns the host-only `0o700` directory where native DAP sockets live
    /// (`$XDG_RUNTIME_DIR/darwinkit-dap` — never inside `<device>/data/tmp`).
    pub fn dap_socket_dir() -> PathBuf {
        crate::rundir::run_dir().join("darwinkit-dap")
    }

    /// Returns the host-only socket path for a device key.
    pub fn dap_socket_path(device_key: &str) -> PathBuf {
        let clean: String = device_key
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            .take(48)
            .collect();
        let name = if clean.is_empty() { "default" } else { &clean };
        dap_socket_dir().join(format!("{name}.sock"))
    }

    /// Ensures `dir` exists, is NOT a symlink, is owned by our effective UID, and has mode `0o700`.
    pub fn ensure_private_dir_0700(dir: &Path) -> Result<()> {
        if let Err(e) = std::fs::DirBuilder::new().mode(0o700).create(dir) {
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                if let Some(p) = dir.parent() {
                    let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(p);
                }
                if let Err(e2) = std::fs::DirBuilder::new().mode(0o700).create(dir) {
                    if e2.kind() != std::io::ErrorKind::AlreadyExists {
                        return Err(e2).with_context(|| dir.display().to_string());
                    }
                }
            }
        }
        let m = std::fs::symlink_metadata(dir).with_context(|| dir.display().to_string())?;
        let uid = unsafe { libc::geteuid() };
        ensure!(
            m.file_type().is_dir() && !m.file_type().is_symlink() && m.uid() == uid,
            "unsafe DAP socket directory {}",
            dir.display()
        );
        if m.mode() & 0o077 != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .with_context(|| dir.display().to_string())?;
        }
        Ok(())
    }

    /// Binds a host-only `0o600` Unix socket inside a `0o700` directory.
    pub fn bind_host_only_socket(path: &Path) -> Result<UnixListener> {
        let parent = path
            .parent()
            .ok_or_else(|| anyhow!("invalid DAP socket path {}", path.display()))?;
        ensure_private_dir_0700(parent)?;
        if std::fs::symlink_metadata(path).is_ok() {
            std::fs::remove_file(path).with_context(|| path.display().to_string())?;
        }
        let ls = UnixListener::bind(path).with_context(|| path.display().to_string())?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| path.display().to_string())?;
        Ok(ls)
    }

    /// Verifies that the connected Unix peer matches our host UID and host pid/mnt/user namespaces
    /// (blocking any Darling guest container process from reaching the host debugger).
    pub fn peer_allowed(stream: &UnixStream) -> bool {
        let mut cred = libc::ucred {
            pid: 0,
            uid: u32::MAX,
            gid: u32::MAX,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `cred` and `len` are valid out-parameters for `SO_PEERCRED`.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                &mut cred as *mut _ as *mut libc::c_void,
                &mut len,
            )
        };
        if rc != 0 || len as usize != std::mem::size_of::<libc::ucred>() {
            return false;
        }
        if cred.uid != unsafe { libc::geteuid() } || cred.pid <= 0 {
            return false;
        }
        for ns in ["pid", "mnt", "user"] {
            let Ok(mine) = std::fs::read_link(format!("/proc/self/ns/{ns}")) else {
                return false;
            };
            let Ok(theirs) = std::fs::read_link(format!("/proc/{}/ns/{ns}", cred.pid)) else {
                return false;
            };
            if mine != theirs {
                return false;
            }
        }
        true
    }

    /// Production [`DapBackend`] backed by host `lldb-dap` with strict request/response framing.
    pub struct LldbDapBackend {
        stdin: ChildStdin,
        stdout: BufReader<ChildStdout>,
        child: Child,
        setup_commands: Vec<String>,
    }

    impl LldbDapBackend {
        pub fn spawn(lldb: &crate::debug::Lldb, setup_commands: Vec<String>) -> Result<Self> {
            let dap_bin = lldb
                .dap
                .as_ref()
                .ok_or_else(|| anyhow!("no lldb-dap binary next to {}", lldb.lldb.display()))?;
            let mut cmd = lldb.command(dap_bin);
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit());
            let mut child = cmd
                .spawn()
                .with_context(|| format!("spawning {}", dap_bin.display()))?;
            let stdin = child.stdin.take().ok_or_else(|| anyhow!("lldb-dap missing stdin"))?;
            let stdout = BufReader::new(
                child
                    .stdout
                    .take()
                    .ok_or_else(|| anyhow!("lldb-dap missing stdout"))?,
            );
            Ok(Self {
                stdin,
                stdout,
                child,
                setup_commands,
            })
        }
    }

    impl Drop for LldbDapBackend {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    impl DapBackend for LldbDapBackend {
        fn handle(&mut self, request: &Value) -> Result<(Value, Vec<Value>)> {
            let mut fwd = request.clone();
            if fwd["command"] == "attach" && !self.setup_commands.is_empty() {
                if let Some(obj) = fwd["arguments"].as_object_mut() {
                    obj.entry("attachCommands")
                        .or_insert_with(|| json!(self.setup_commands));
                } else {
                    fwd["arguments"] = json!({"attachCommands": self.setup_commands});
                }
            }
            let want_seq = fwd["seq"].as_i64().unwrap_or(0);
            write_dap_frame(&mut self.stdin, &fwd)?;
            let mut events = Vec::new();
            while let Some(msg) = read_dap_frame(&mut self.stdout)? {
                if msg["type"] == "response" && msg["request_seq"].as_i64() == Some(want_seq) {
                    return Ok((msg, events));
                }
                events.push(msg);
            }
            bail!("lldb-dap exited before answering request seq {want_seq}")
        }
    }

    /// Serves a single host-only DAP connection on `socket_path` (or stdio if `socket_path` is `None`).
    pub fn serve_dap(
        lldb: &crate::debug::Lldb,
        setup_commands: Vec<String>,
        source_map: SourceMap,
        socket_path: Option<&Path>,
    ) -> Result<()> {
        let backend = LldbDapBackend::spawn(lldb, setup_commands)?;
        let mut adapter = DapAdapter::new(backend, source_map);
        if let Some(sock) = socket_path {
            let ls = bind_host_only_socket(sock)?;
            eprintln!("darwinkit debug --dap listening on {}", sock.display());
            for conn in ls.incoming().flatten() {
                if !peer_allowed(&conn) {
                    continue;
                }
                let reader = conn.try_clone()?;
                let res = adapter.serve_io(reader, conn);
                let _ = std::fs::remove_file(sock);
                return res;
            }
            let _ = std::fs::remove_file(sock);
            Ok(())
        } else {
            adapter.serve_io(std::io::stdin(), std::io::stdout())
        }
    }

    /// Helper for `x86sim ctl debug --dap` on a device.
    pub fn serve_for_device(
        dev: &crate::simctl::Dev,
        req: &crate::debug::Request,
        source_map: SourceMap,
        socket_path: Option<PathBuf>,
    ) -> Result<()> {
        let ll = crate::debug::Lldb::choose()?;
        let attach = crate::debug::prepare(dev, req, &ll)?;
        serve_dap(&ll, attach.setup, source_map, socket_path.as_deref())
    }
}

/// Simple in-memory mock DAP backend used by unit tests and offline protocol validation.
#[derive(Default)]
pub struct MockDapBackend {
    pub breakpoints_by_file: HashMap<String, Vec<i64>>,
    pub stack_file_guest: String,
    pub seq: i64,
}

impl DapBackend for MockDapBackend {
    fn handle(&mut self, req: &Value) -> Result<(Value, Vec<Value>)> {
        self.seq += 1;
        let cmd = req["command"].as_str().unwrap_or("");
        let req_seq = req["seq"].as_i64().unwrap_or(0);
        match cmd {
            "initialize" => Ok((
                json!({
                    "seq": self.seq,
                    "type": "response",
                    "request_seq": req_seq,
                    "success": true,
                    "command": cmd,
                    "body": {
                        "supportsConfigurationDoneRequest": true,
                        "supportsFunctionBreakpoints": true,
                        "supportsEvaluateForHovers": true
                    }
                }),
                vec![json!({"seq": self.seq + 1000, "type": "event", "event": "initialized"})],
            )),
            "setBreakpoints" => {
                let path = req["arguments"]["source"]["path"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                let lines: Vec<i64> = req["arguments"]["breakpoints"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|b| b["line"].as_i64())
                    .collect();
                self.breakpoints_by_file.insert(path.clone(), lines.clone());
                let bps: Vec<Value> = lines
                    .iter()
                    .enumerate()
                    .map(|(i, l)| {
                        json!({
                            "id": i + 1,
                            "verified": true,
                            "line": l,
                            "source": {"path": path}
                        })
                    })
                    .collect();
                Ok((
                    json!({
                        "seq": self.seq,
                        "type": "response",
                        "request_seq": req_seq,
                        "success": true,
                        "command": cmd,
                        "body": {"breakpoints": bps}
                    }),
                    vec![],
                ))
            }
            "stackTrace" => Ok((
                json!({
                    "seq": self.seq,
                    "type": "response",
                    "request_seq": req_seq,
                    "success": true,
                    "command": cmd,
                    "body": {
                        "stackFrames": [{
                            "id": 1,
                            "name": "ContentView.body",
                            "line": 42,
                            "column": 1,
                            "source": {"name": "ContentView.swift", "path": self.stack_file_guest}
                        }],
                        "totalFrames": 1
                    }
                }),
                vec![],
            )),
            "configurationDone" | "attach" | "launch" | "disconnect" | "terminate" => Ok((
                json!({
                    "seq": self.seq,
                    "type": "response",
                    "request_seq": req_seq,
                    "success": true,
                    "command": cmd,
                    "body": {}
                }),
                vec![],
            )),
            other => bail!("unsupported DAP command {other:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_map_bidirectional_windows_and_explicit_rules() {
        let sm = SourceMap::parse_cli_specs(&[
            r"/workspace/ios=C:\Users\dev\MyApp".to_string(),
            r"/mnt/d/sdk=D:\AppleSDK".to_string(),
        ])
        .unwrap();

        // Explicit Windows -> Linux/DWARF (case-insensitive drive/prefix)
        assert_eq!(
            sm.host_to_guest(r"c:\users\dev\myapp\Sources\App.swift").unwrap(),
            "/workspace/ios/Sources/App.swift"
        );
        assert_eq!(
            sm.host_to_guest(r"\\?\C:\Users\dev\MyApp\View.swift").unwrap(),
            "/workspace/ios/View.swift"
        );
        // Automatic fallback Windows drive -> /mnt/<drive>
        assert_eq!(
            sm.host_to_guest(r"E:\other\Main.swift").unwrap(),
            "/mnt/e/other/Main.swift"
        );
        // Reverse Linux/DWARF -> Windows IDE path
        assert_eq!(
            sm.guest_to_host("/workspace/ios/Sources/App.swift"),
            r"C:\Users\dev\MyApp\Sources\App.swift"
        );
        assert_eq!(
            sm.guest_to_host("/mnt/e/other/Main.swift"),
            r"E:\other\Main.swift"
        );
        // Traversal rejected
        assert!(sm.host_to_guest(r"C:\Users\dev\..\..\etc\passwd").is_err());
    }

    #[test]
    fn dap_session_rewrites_breakpoints_and_stacktrace_end_to_end() {
        let sm = SourceMap::parse_cli_specs(&[r"/workspace=C:\Users\dev\Proj".into()]).unwrap();
        let backend = MockDapBackend {
            stack_file_guest: "/workspace/Sources/ContentView.swift".into(),
            ..Default::default()
        };
        let mut adapter = DapAdapter::new(backend, sm);

        let mut in_wire = Vec::new();
        for req in [
            json!({"seq": 1, "type": "request", "command": "initialize", "arguments": {"adapterID": "darwinkit"}}),
            json!({
                "seq": 2,
                "type": "request",
                "command": "setBreakpoints",
                "arguments": {
                    "source": {"path": r"C:\Users\dev\Proj\Sources\ContentView.swift"},
                    "breakpoints": [{"line": 42}]
                }
            }),
            json!({"seq": 3, "type": "request", "command": "stackTrace", "arguments": {"threadId": 1}}),
            json!({"seq": 4, "type": "request", "command": "disconnect", "arguments": {}}),
        ] {
            write_dap_frame(&mut in_wire, &req).unwrap();
        }

        let mut out_wire = Vec::new();
        adapter.serve_io(&in_wire[..], &mut out_wire).unwrap();
        assert!(adapter.is_initialized());

        // Backend received guest POSIX path
        assert_eq!(
            adapter
                .backend
                .breakpoints_by_file
                .get("/workspace/Sources/ContentView.swift"),
            Some(&vec![42])
        );

        // Parse outbound frames and verify Windows paths restored for IDE
        let mut cursor = BufReader::new(&out_wire[..]);
        let mut frames = Vec::new();
        while let Some(m) = read_dap_frame(&mut cursor).unwrap() {
            frames.push(m);
        }
        let bp_resp = frames
            .iter()
            .find(|m| m["command"] == "setBreakpoints")
            .unwrap();
        assert_eq!(
            bp_resp["body"]["breakpoints"][0]["source"]["path"],
            r"C:\Users\dev\Proj\Sources\ContentView.swift"
        );
        let st_resp = frames.iter().find(|m| m["command"] == "stackTrace").unwrap();
        assert_eq!(
            st_resp["body"]["stackFrames"][0]["source"]["path"],
            r"C:\Users\dev\Proj\Sources\ContentView.swift"
        );
    }

    #[test]
    fn dap_framing_rejects_oversized_and_malformed_frames() {
        let mut huge = BufReader::new(b"Content-Length: 999999999\r\n\r\n{}".as_slice());
        assert!(read_dap_frame(&mut huge).is_err());
        let mut missing = BufReader::new(b"X-Other: 1\r\n\r\n{}".as_slice());
        assert!(read_dap_frame(&mut missing).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn host_only_unix_socket_enforces_0700_0600_and_peercred() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixStream;

        let dir = std::env::temp_dir().join(format!("dk-dap-sock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sock = dir.join("test.sock");
        let _ls = unix_socket::bind_host_only_socket(&sock).unwrap();
        assert_eq!(
            std::fs::symlink_metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::symlink_metadata(&sock).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let (a, _b) = UnixStream::pair().unwrap();
        assert!(unix_socket::peer_allowed(&a));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
