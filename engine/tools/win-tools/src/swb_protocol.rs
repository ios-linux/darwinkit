//! SwiftBuild (`SWBBuildService`) Windows-compatible stdio IPC protocol engine & delegator.
//!
//! Framing (matching Apple's `SWBBuildService` binary stdio framing):
//! - `8`-byte little-endian `u64` channel ID
//! - `4`-byte little-endian `u32` payload byte length
//! - **MessagePack** payload (Apple's native `SWBBuildService` IPC encoding, supporting both
//!   `["MessageName", { ... }]` array envelopes and `{"type": "MessageName", ...}` maps) OR
//!   UTF-8 JSON fallback (auto-detected per frame, replying in the matching wire encoding).
//!
//! When official Swift 6.4+ for Windows ships `SWBBuildService.exe`, `find_real_swb_build_service()`
//! locates it so callers can transparently delegate; otherwise `SwbSessionEngine` persists
//! transferred PIF objects to disk and genuinely executes `x86sim tool xcbuild` on
//! `CreateBuildRequest` / `StartBuildRequest`, streaming real stdout/stderr diagnostics and exit code.

use crate::json::{obj, parse_json, JsonValue};
use crate::msgpack::{decode_msgpack, encode_msgpack};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const SWB_HEADER_LEN: usize = 12;
pub const MAX_SWB_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Wire serialization format negotiated automatically per incoming frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireEncoding {
    MsgPack,
    Json,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwbSession {
    pub handle: String,
    pub name: String,
    pub developer_path: String,
    pub session_dir: PathBuf,
    pub pif_signatures: Vec<String>,
    pub target_names: Vec<String>,
    pub workspace_path: Option<String>,
}

/// Pure-Rust `SWBBuildService` session, PIF disk cache, and real `xcbuild` execution engine.
pub struct SwbSessionEngine {
    next_id: u64,
    sessions: BTreeMap<String, SwbSession>,
    shutdown_requested: bool,
    state_root: PathBuf,
}

impl Default for SwbSessionEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl SwbSessionEngine {
    pub fn new() -> Self {
        let state_root = std::env::temp_dir().join(format!("darwinkit-swb-{}", std::process::id()));
        Self::with_state_root(state_root)
    }

    pub fn with_state_root(state_root: PathBuf) -> Self {
        Self {
            next_id: 0,
            sessions: BTreeMap::new(),
            shutdown_requested: false,
            state_root,
        }
    }

    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown_requested
    }

    /// Reads one 12-byte-framed `(channel_id, encoding, payload)` message.
    /// Automatically detects JSON vs MessagePack wire encoding. Returns `Ok(None)` on clean EOF.
    pub fn read_frame_with_encoding<R: Read>(
        reader: &mut R,
    ) -> Result<Option<(u64, WireEncoding, JsonValue)>, String> {
        let mut hdr = [0u8; SWB_HEADER_LEN];
        let mut off = 0usize;
        while off < SWB_HEADER_LEN {
            match reader.read(&mut hdr[off..]) {
                Ok(0) if off == 0 => return Ok(None),
                Ok(0) => return Err("truncated 12-byte SWBBuildService frame header".to_string()),
                Ok(n) => off += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("read error: {e}")),
            }
        }
        let channel = u64::from_le_bytes(hdr[0..8].try_into().unwrap());
        let len = u32::from_le_bytes(hdr[8..12].try_into().unwrap()) as usize;
        if len == 0 || len > MAX_SWB_FRAME_BYTES {
            return Err(format!("invalid SWBBuildService frame length {len}"));
        }
        let mut payload = vec![0u8; len];
        reader
            .read_exact(&mut payload)
            .map_err(|e| format!("reading {len}-byte SWBBuildService payload: {e}"))?;

        let first_non_ws = payload
            .iter()
            .copied()
            .find(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'));
        if first_non_ws == Some(b'{') {
            let text = String::from_utf8(payload)
                .map_err(|_| "SWBBuildService JSON payload not UTF-8".to_string())?;
            let val = parse_json(&text)?;
            return Ok(Some((channel, WireEncoding::Json, val)));
        }

        // Try MessagePack first (Apple's native SWBBuildService wire encoding), with JSON array fallback.
        match decode_msgpack(&payload) {
            Ok(val) => Ok(Some((channel, WireEncoding::MsgPack, val))),
            Err(mp_err) => {
                if first_non_ws == Some(b'[') {
                    if let Ok(text) = String::from_utf8(payload) {
                        if let Ok(val) = parse_json(&text) {
                            return Ok(Some((channel, WireEncoding::Json, val)));
                        }
                    }
                }
                Err(format!("decoding SWBBuildService MessagePack frame: {mp_err}"))
            }
        }
    }

    /// Reads one 12-byte-framed `(channel_id, payload)` message (JSON or MessagePack).
    pub fn read_frame<R: Read>(reader: &mut R) -> Result<Option<(u64, JsonValue)>, String> {
        Ok(Self::read_frame_with_encoding(reader)?.map(|(ch, _, val)| (ch, val)))
    }

    /// Writes one 12-byte-framed `(channel_id, payload)` message using `encoding`.
    pub fn write_frame_with_encoding<W: Write>(
        writer: &mut W,
        channel: u64,
        encoding: WireEncoding,
        msg: &JsonValue,
    ) -> Result<(), String> {
        let bytes: Vec<u8> = match encoding {
            WireEncoding::MsgPack => encode_msgpack(msg),
            WireEncoding::Json => msg.to_json_string().into_bytes(),
        };
        let mut hdr = [0u8; SWB_HEADER_LEN];
        hdr[0..8].copy_from_slice(&channel.to_le_bytes());
        hdr[8..12].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
        writer
            .write_all(&hdr)
            .and_then(|_| writer.write_all(&bytes))
            .and_then(|_| writer.flush())
            .map_err(|e| format!("writing SWBBuildService frame: {e}"))
    }

    /// Writes one 12-byte-framed JSON message (convenience helper).
    pub fn write_frame<W: Write>(
        writer: &mut W,
        channel: u64,
        msg: &JsonValue,
    ) -> Result<(), String> {
        Self::write_frame_with_encoding(writer, channel, WireEncoding::Json, msg)
    }

    /// Serves the blocking framed IPC loop until EOF or `ShutdownRequest`, preserving each
    /// client's wire encoding (MessagePack or JSON) and envelope style (array or object).
    pub fn serve_stdio<R: Read, W: Write>(
        &mut self,
        reader: &mut R,
        writer: &mut W,
    ) -> Result<(), String> {
        while let Some((channel, encoding, req)) = Self::read_frame_with_encoding(reader)? {
            let array_envelope = req.as_array().is_some();
            let resp = self.handle_request(&req);
            let wire_resp = if array_envelope {
                let rtype = resp
                    .get("type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Response")
                    .to_string();
                JsonValue::Array(vec![JsonValue::String(rtype), resp])
            } else {
                resp
            };
            Self::write_frame_with_encoding(writer, channel, encoding, &wire_resp)?;
            if self.shutdown_requested {
                break;
            }
        }
        Ok(())
    }

    /// Processes a single `SWBBuildService` request (either `{"type": "..."}` or
    /// MessagePack array envelope `["MessageName", { ... }]`).
    pub fn handle_request(&mut self, raw_req: &JsonValue) -> JsonValue {
        let (msg_type, body) = unwrap_request(raw_req);
        match msg_type {
            "PingRequest" => obj([
                ("type", JsonValue::String("PingResponse".to_string())),
                ("ok", JsonValue::Bool(true)),
            ]),
            "CreateSessionRequest" => {
                self.next_id += 1;
                let handle = format!("S{}", self.next_id);
                let name = body
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("default")
                    .to_string();
                let dev_path = normalize_win_path(
                    body.get("developerPath")
                        .and_then(|v| v.as_str())
                        .unwrap_or(""),
                );
                let session_dir = self.state_root.join(&handle);
                let _ = std::fs::create_dir_all(session_dir.join("pif"));
                self.sessions.insert(
                    handle.clone(),
                    SwbSession {
                        handle: handle.clone(),
                        name,
                        developer_path: dev_path,
                        session_dir,
                        pif_signatures: Vec::new(),
                        target_names: Vec::new(),
                        workspace_path: None,
                    },
                );
                obj([
                    ("type", JsonValue::String("CreateSessionResponse".to_string())),
                    ("sessionHandle", JsonValue::String(handle)),
                    ("diagnostics", JsonValue::Array(Vec::new())),
                ])
            }
            "ListSessionsRequest" => {
                let ids: Vec<JsonValue> = self
                    .sessions
                    .keys()
                    .map(|k| JsonValue::String(k.clone()))
                    .collect();
                obj([
                    ("type", JsonValue::String("ListSessionsResponse".to_string())),
                    ("sessions", JsonValue::Array(ids)),
                ])
            }
            "DeleteSessionRequest" => {
                let handle = body
                    .get("sessionHandle")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let removed = if let Some(sess) = self.sessions.remove(handle) {
                    let _ = std::fs::remove_dir_all(&sess.session_dir);
                    true
                } else {
                    false
                };
                obj([
                    ("type", JsonValue::String("VoidResponse".to_string())),
                    ("deleted", JsonValue::Bool(removed)),
                ])
            }
            "SetSessionSystemInfoRequest" | "SetSessionUserInfoRequest" => obj([
                ("type", JsonValue::String("VoidResponse".to_string())),
                ("ok", JsonValue::Bool(true)),
            ]),
            "TransferSessionPIFRequest" => {
                let handle = body
                    .get("sessionHandle")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let Some(sess) = self.sessions.get_mut(handle) else {
                    return error_response(&format!("unknown session handle '{handle}'"));
                };
                let pif_dir = sess.session_dir.join("pif");
                let _ = std::fs::create_dir_all(&pif_dir);
                if let Some(sig) = body.get("workspaceSignature").and_then(|v| v.as_str()) {
                    if !sess.pif_signatures.iter().any(|s| s == sig) {
                        sess.pif_signatures.push(sig.to_string());
                    }
                }
                if let Some(objects) = body.get("objects").and_then(|v| v.as_array()) {
                    for o in objects {
                        if let Some(sig) = o.get("signature").and_then(|v| v.as_str()) {
                            if !sess.pif_signatures.iter().any(|s| s == sig) {
                                sess.pif_signatures.push(sig.to_string());
                            }
                            // Persist every transferred PIF object onto disk under the session directory.
                            let safe_sig: String = sig
                                .chars()
                                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                                .take(64)
                                .collect();
                            if !safe_sig.is_empty() {
                                let _ = std::fs::write(
                                    pif_dir.join(format!("{safe_sig}.json")),
                                    o.to_json_string(),
                                );
                            }
                        }
                        if o.get("type").and_then(|v| v.as_str()) == Some("workspace") {
                            if let Some(path) = o
                                .get("contents")
                                .and_then(|c| c.get("path"))
                                .and_then(|v| v.as_str())
                            {
                                sess.workspace_path = Some(normalize_win_path(path));
                            }
                        }
                        if o.get("type").and_then(|v| v.as_str()) == Some("target") {
                            if let Some(name) = o
                                .get("contents")
                                .and_then(|c| c.get("name"))
                                .and_then(|v| v.as_str())
                            {
                                if !sess.target_names.iter().any(|t| t == name) {
                                    sess.target_names.push(name.to_string());
                                }
                            }
                        }
                    }
                }
                obj([
                    ("type", JsonValue::String("TransferSessionPIFResponse".to_string())),
                    ("missingObjects", JsonValue::Array(Vec::new())),
                    ("targetCount", JsonValue::Number(sess.target_names.len() as f64)),
                    (
                        "pifDir",
                        JsonValue::String(pif_dir.display().to_string()),
                    ),
                ])
            }
            "CreateBuildRequest" | "StartBuildRequest" => {
                let handle = body
                    .get("sessionHandle")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let Some(sess) = self.sessions.get(handle) else {
                    return error_response(&format!("unknown session handle '{handle}'"));
                };
                let project = normalize_win_path(
                    body.get("projectPath")
                        .and_then(|v| v.as_str())
                        .or(sess.workspace_path.as_deref())
                        .unwrap_or(""),
                );
                let scheme = body
                    .get("scheme")
                    .and_then(|v| v.as_str())
                    .unwrap_or_else(|| sess.target_names.first().map(String::as_str).unwrap_or("App"));
                let sdk = body
                    .get("sdk")
                    .and_then(|v| v.as_str())
                    .unwrap_or("iphonesimulator");
                let configuration = body
                    .get("configuration")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Debug");
                let derived_data = body
                    .get("derivedDataPath")
                    .and_then(|v| v.as_str())
                    .map(normalize_win_path);
                let dry_run = matches!(body.get("dryRun"), Some(JsonValue::Bool(true)));

                let mut xcbuild_args = vec![
                    "tool".to_string(),
                    "xcbuild".to_string(),
                    "-scheme".to_string(),
                    scheme.to_string(),
                    "-configuration".to_string(),
                    configuration.to_string(),
                    "-sdk".to_string(),
                    sdk.to_string(),
                ];
                if !project.is_empty() {
                    let flag = if project.ends_with(".xcworkspace") {
                        "-workspace"
                    } else {
                        "-project"
                    };
                    xcbuild_args.push(flag.to_string());
                    xcbuild_args.push(project.clone());
                }
                if let Some(dd) = &derived_data {
                    if !dd.is_empty() {
                        xcbuild_args.push("-derivedDataPath".to_string());
                        xcbuild_args.push(dd.clone());
                    }
                }
                xcbuild_args.push("build".to_string());

                if dry_run {
                    return obj([
                        ("type", JsonValue::String("CreateBuildResponse".to_string())),
                        ("sessionHandle", JsonValue::String(handle.to_string())),
                        ("engine", JsonValue::String("darwinkit-xcbuild-windows".to_string())),
                        ("executed", JsonValue::Bool(false)),
                        ("succeeded", JsonValue::Bool(true)),
                        ("exitCode", JsonValue::Number(0.0)),
                        (
                            "xcbuildArgs",
                            JsonValue::Array(xcbuild_args.into_iter().map(JsonValue::String).collect()),
                        ),
                        ("diagnostics", JsonValue::Array(Vec::new())),
                    ]);
                }

                // Real build execution: locate and invoke `x86sim tool xcbuild` with captured output.
                let Some(x86sim) = find_x86sim_exe() else {
                    return error_response(
                        "x86sim executable not found on PATH or DARWINKIT_X86SIM_EXE; cannot execute xcbuild",
                    );
                };
                let mut cmd = Command::new(&x86sim);
                cmd.args(&xcbuild_args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                if !sess.developer_path.is_empty() {
                    cmd.env("DEVELOPER_DIR", &sess.developer_path);
                }
                match cmd.output() {
                    Ok(out) => {
                        let code = out.status.code().unwrap_or(1);
                        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
                        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
                        let mut diagnostics = Vec::new();
                        for line in stdout.lines().chain(stderr.lines()) {
                            let trimmed = line.trim();
                            if !trimmed.is_empty() {
                                diagnostics.push(JsonValue::String(trimmed.to_string()));
                            }
                        }
                        obj([
                            ("type", JsonValue::String("CreateBuildResponse".to_string())),
                            ("sessionHandle", JsonValue::String(handle.to_string())),
                            ("engine", JsonValue::String("darwinkit-xcbuild-windows".to_string())),
                            ("executed", JsonValue::Bool(true)),
                            ("succeeded", JsonValue::Bool(out.status.success())),
                            ("exitCode", JsonValue::Number(code as f64)),
                            (
                                "xcbuildArgs",
                                JsonValue::Array(
                                    xcbuild_args.into_iter().map(JsonValue::String).collect(),
                                ),
                            ),
                            ("stdout", JsonValue::String(stdout)),
                            ("stderr", JsonValue::String(stderr)),
                            ("diagnostics", JsonValue::Array(diagnostics)),
                        ])
                    }
                    Err(e) => error_response(&format!(
                        "failed spawning {} tool xcbuild: {e}",
                        x86sim.display()
                    )),
                }
            }
            "ShutdownRequest" => {
                self.shutdown_requested = true;
                obj([
                    ("type", JsonValue::String("ShutdownResponse".to_string())),
                    ("ok", JsonValue::Bool(true)),
                ])
            }
            other => error_response(&format!("unsupported SWBBuildService request type '{other}'")),
        }
    }
}

fn unwrap_request(raw: &JsonValue) -> (&str, &JsonValue) {
    if let Some(arr) = raw.as_array() {
        if let Some(name) = arr.first().and_then(|v| v.as_str()) {
            let body = arr.get(1).unwrap_or(raw);
            return (name, body);
        }
    }
    let msg_type = raw.get("type").and_then(|v| v.as_str()).unwrap_or("");
    (msg_type, raw)
}

fn error_response(msg: &str) -> JsonValue {
    obj([
        ("type", JsonValue::String("ErrorResponse".to_string())),
        ("message", JsonValue::String(msg.to_string())),
    ])
}

/// Normalizes Windows `\\?\` verbatim prefixes for PIF & Xcode paths.
pub fn normalize_win_path(raw: &str) -> String {
    raw.strip_prefix(r"\\?\UNC\")
        .map(|rest| format!(r"\\{rest}"))
        .or_else(|| raw.strip_prefix(r"\\?\").map(String::from))
        .unwrap_or_else(|| raw.to_string())
}

/// Locates `x86sim` / `x86sim.exe` for executing `x86sim tool xcbuild`.
pub fn find_x86sim_exe() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("DARWINKIT_X86SIM_EXE").filter(|v| !v.is_empty()) {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    let exe_name = if cfg!(windows) { "x86sim.exe" } else { "x86sim" };
    if let Ok(cur) = std::env::current_exe() {
        if let Some(dir) = cur.parent() {
            let sib = dir.join(exe_name);
            if sib.is_file() {
                return Some(sib);
            }
        }
    }
    if let Some(path_env) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let cand = dir.join(exe_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// Locates official Swift 6.4+ for Windows' real `SWBBuildService.exe` (excluding `current_exe`
/// itself so the shim never recursively spawns itself).
pub fn find_real_swb_build_service(self_exe: Option<&Path>) -> Option<PathBuf> {
    let is_self = |cand: &Path| -> bool {
        let Some(me) = self_exe else { return false };
        match (std::fs::canonicalize(cand), std::fs::canonicalize(me)) {
            (Ok(a), Ok(b)) => a == b,
            _ => cand == me,
        }
    };
    if let Some(p) = std::env::var_os("DARWINKIT_REAL_SWB_BUILD_SERVICE").filter(|v| !v.is_empty()) {
        let pb = PathBuf::from(p);
        if pb.is_file() && !is_self(&pb) {
            return Some(pb);
        }
    }
    if let Some(path_env) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let swiftc = dir.join(if cfg!(windows) { "swiftc.exe" } else { "swiftc" });
            if swiftc.is_file() {
                let cand = dir.join(if cfg!(windows) {
                    "SWBBuildService.exe"
                } else {
                    "SWBBuildService"
                });
                if cand.is_file() && !is_self(&cand) {
                    return Some(cand);
                }
            }
        }
    }
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        let tc_root = PathBuf::from(local).join("Programs").join("Swift").join("Toolchains");
        if let Ok(entries) = std::fs::read_dir(&tc_root) {
            for e in entries.flatten() {
                let cand = e.path().join("usr").join("bin").join("SWBBuildService.exe");
                if cand.is_file() && !is_self(&cand) {
                    return Some(cand);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn swb_msgpack_framed_session_pif_persistence_and_real_build_exec() {
        let tmp = std::env::temp_dir().join(format!("dk-swb-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        // Real executable helper script/command invoked as DARWINKIT_X86SIM_EXE to verify real subprocess execution.
        #[cfg(unix)]
        let fake_x86sim = {
            use std::os::unix::fs::PermissionsExt;
            let p = tmp.join("x86sim");
            std::fs::write(&p, "#!/bin/sh\necho \"XCBUILD_EXEC:$*\"\nexit 0\n").unwrap();
            let mut perms = std::fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&p, perms).unwrap();
            p
        };
        #[cfg(windows)]
        let fake_x86sim = {
            let p = tmp.join("x86sim.cmd");
            std::fs::write(&p, "@echo off\r\necho XCBUILD_EXEC:%*\r\nexit /b 0\r\n").unwrap();
            p
        };
        std::env::set_var("DARWINKIT_X86SIM_EXE", &fake_x86sim);

        let mut engine = SwbSessionEngine::with_state_root(tmp.join("state"));
        let msgpack_reqs = vec![
            (1u64, JsonValue::Array(vec![JsonValue::String("PingRequest".into()), obj([])])),
            (
                2u64,
                JsonValue::Array(vec![
                    JsonValue::String("CreateSessionRequest".into()),
                    obj([
                        ("name", JsonValue::String("win-ci".into())),
                        ("developerPath", JsonValue::String(r"\\?\D:\dk\Developer".into())),
                    ]),
                ]),
            ),
            (
                3u64,
                JsonValue::Array(vec![
                    JsonValue::String("TransferSessionPIFRequest".into()),
                    obj([
                        ("sessionHandle", JsonValue::String("S1".into())),
                        ("workspaceSignature", JsonValue::String("ws-1".into())),
                        (
                            "objects",
                            JsonValue::Array(vec![obj([
                                ("type", JsonValue::String("target".into())),
                                ("signature", JsonValue::String("tgt-demo".into())),
                                ("contents", obj([("name", JsonValue::String("DemoApp".into()))])),
                            ])]),
                        ),
                    ]),
                ]),
            ),
            (
                4u64,
                JsonValue::Array(vec![
                    JsonValue::String("CreateBuildRequest".into()),
                    obj([
                        ("sessionHandle", JsonValue::String("S1".into())),
                        ("projectPath", JsonValue::String(r"\\?\D:\repo\Demo.xcodeproj".into())),
                        ("sdk", JsonValue::String("iphonesimulator".into())),
                        ("configuration", JsonValue::String("Release".into())),
                    ]),
                ]),
            ),
            (5u64, JsonValue::Array(vec![JsonValue::String("ShutdownRequest".into()), obj([])])),
        ];

        let mut wire = Vec::new();
        for (ch, body) in &msgpack_reqs {
            SwbSessionEngine::write_frame_with_encoding(&mut wire, *ch, WireEncoding::MsgPack, body)
                .unwrap();
        }
        let mut out = Vec::new();
        engine.serve_stdio(&mut Cursor::new(wire), &mut out).unwrap();
        assert!(engine.is_shutdown());
        // Verify PIF object was genuinely persisted on disk before session teardown.
        assert!(tmp.join("state/S1/pif/tgt-demo.json").is_file());

        let mut cur = Cursor::new(out);
        let (c1, enc1, r1) = SwbSessionEngine::read_frame_with_encoding(&mut cur).unwrap().unwrap();
        assert_eq!((c1, enc1), (1, WireEncoding::MsgPack));
        assert_eq!(r1.as_array().unwrap()[0].as_str(), Some("PingResponse"));

        let (_c2, _e2, _r2) = SwbSessionEngine::read_frame_with_encoding(&mut cur).unwrap().unwrap();
        let (_c3, _e3, _r3) = SwbSessionEngine::read_frame_with_encoding(&mut cur).unwrap().unwrap();
        let (c4, enc4, r4) = SwbSessionEngine::read_frame_with_encoding(&mut cur).unwrap().unwrap();
        assert_eq!((c4, enc4), (4, WireEncoding::MsgPack));
        let b4 = &r4.as_array().unwrap()[1];
        assert_eq!(b4.get("executed"), Some(&JsonValue::Bool(true)));
        assert_eq!(b4.get("succeeded"), Some(&JsonValue::Bool(true)));
        assert_eq!(b4.get("exitCode").and_then(|v| v.as_u64()), Some(0));
        assert!(b4
            .get("stdout")
            .and_then(|v| v.as_str())
            .unwrap()
            .contains("XCBUILD_EXEC:tool xcbuild -scheme DemoApp"));

        std::env::remove_var("DARWINKIT_X86SIM_EXE");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn normalizes_verbatim_windows_paths() {
        assert_eq!(normalize_win_path(r"\\?\D:\dk\Demo.xcodeproj"), r"D:\dk\Demo.xcodeproj");
        assert_eq!(normalize_win_path(r"\\?\UNC\srv\share\App.xcworkspace"), r"\\srv\share\App.xcworkspace");
    }
}
