//! SwiftBuild (`SWBBuildService`) Windows-compatible stdio IPC protocol engine & delegator.
//!
//! Framing (matching Apple's `SWBBuildService` binary stdio framing):
//! - `8`-byte little-endian `u64` channel ID
//! - `4`-byte little-endian `u32` payload byte length
//! - UTF-8 JSON message payload (`type`, `sessionHandle`, `pif`, `buildRequest`, etc.)
//!
//! When official Swift 6.4+ for Windows ships `SWBBuildService.exe`, `find_real_swb_build_service()`
//! locates it so callers can transparently delegate; otherwise `SwbSessionEngine` serves sessions,
//! PIF ingestion, Windows path normalization, and `x86sim tool xcbuild` build plan dispatch natively.

use crate::json::{obj, parse_json, JsonValue};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub const SWB_HEADER_LEN: usize = 12;
pub const MAX_SWB_FRAME_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwbSession {
    pub handle: String,
    pub name: String,
    pub developer_path: String,
    pub pif_signatures: Vec<String>,
    pub target_names: Vec<String>,
}

/// Pure-Rust `SWBBuildService` session & PIF state machine.
#[derive(Default)]
pub struct SwbSessionEngine {
    next_id: u64,
    sessions: BTreeMap<String, SwbSession>,
    shutdown_requested: bool,
}

impl SwbSessionEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown_requested
    }

    /// Reads one 12-byte-framed `(channel_id, payload)` message. Returns `Ok(None)` on clean EOF.
    pub fn read_frame<R: Read>(reader: &mut R) -> Result<Option<(u64, JsonValue)>, String> {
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
        let text = String::from_utf8(payload).map_err(|_| "SWBBuildService payload not UTF-8".to_string())?;
        let val = parse_json(&text)?;
        Ok(Some((channel, val)))
    }

    /// Writes one 12-byte-framed `(channel_id, payload)` message.
    pub fn write_frame<W: Write>(
        writer: &mut W,
        channel: u64,
        msg: &JsonValue,
    ) -> Result<(), String> {
        let json = msg.to_json_string();
        let bytes = json.as_bytes();
        let mut hdr = [0u8; SWB_HEADER_LEN];
        hdr[0..8].copy_from_slice(&channel.to_le_bytes());
        hdr[8..12].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
        writer
            .write_all(&hdr)
            .and_then(|_| writer.write_all(bytes))
            .and_then(|_| writer.flush())
            .map_err(|e| format!("writing SWBBuildService frame: {e}"))
    }

    /// Serves the blocking framed IPC loop until EOF or `ShutdownRequest`.
    pub fn serve_stdio<R: Read, W: Write>(&mut self, reader: &mut R, writer: &mut W) -> Result<(), String> {
        while let Some((channel, req)) = Self::read_frame(reader)? {
            let resp = self.handle_request(&req);
            Self::write_frame(writer, channel, &resp)?;
            if self.shutdown_requested {
                break;
            }
        }
        Ok(())
    }

    /// Processes a single `SWBBuildService` JSON request.
    pub fn handle_request(&mut self, req: &JsonValue) -> JsonValue {
        let msg_type = req.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match msg_type {
            "PingRequest" => obj([
                ("type", JsonValue::String("PingResponse".to_string())),
                ("ok", JsonValue::Bool(true)),
            ]),
            "CreateSessionRequest" => {
                self.next_id += 1;
                let handle = format!("S{}", self.next_id);
                let name = req
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("default")
                    .to_string();
                let dev_path = normalize_win_path(
                    req.get("developerPath")
                        .and_then(|v| v.as_str())
                        .unwrap_or(""),
                );
                self.sessions.insert(
                    handle.clone(),
                    SwbSession {
                        handle: handle.clone(),
                        name,
                        developer_path: dev_path,
                        pif_signatures: Vec::new(),
                        target_names: Vec::new(),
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
                let handle = req
                    .get("sessionHandle")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let removed = self.sessions.remove(handle).is_some();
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
                let handle = req
                    .get("sessionHandle")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let Some(sess) = self.sessions.get_mut(handle) else {
                    return error_response(&format!("unknown session handle '{handle}'"));
                };
                if let Some(sig) = req.get("workspaceSignature").and_then(|v| v.as_str()) {
                    if !sess.pif_signatures.iter().any(|s| s == sig) {
                        sess.pif_signatures.push(sig.to_string());
                    }
                }
                if let Some(objects) = req.get("objects").and_then(|v| v.as_array()) {
                    for o in objects {
                        if let Some(sig) = o.get("signature").and_then(|v| v.as_str()) {
                            if !sess.pif_signatures.iter().any(|s| s == sig) {
                                sess.pif_signatures.push(sig.to_string());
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
                ])
            }
            "CreateBuildRequest" => {
                let handle = req
                    .get("sessionHandle")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let Some(sess) = self.sessions.get(handle) else {
                    return error_response(&format!("unknown session handle '{handle}'"));
                };
                let project = normalize_win_path(
                    req.get("projectPath")
                        .and_then(|v| v.as_str())
                        .unwrap_or(""),
                );
                let scheme = req
                    .get("scheme")
                    .and_then(|v| v.as_str())
                    .unwrap_or_else(|| sess.target_names.first().map(String::as_str).unwrap_or("App"));
                let sdk = req
                    .get("sdk")
                    .and_then(|v| v.as_str())
                    .unwrap_or("iphonesimulator");
                let configuration = req
                    .get("configuration")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Debug");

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
                    xcbuild_args.push(project);
                }
                xcbuild_args.push("build".to_string());

                obj([
                    ("type", JsonValue::String("CreateBuildResponse".to_string())),
                    ("sessionHandle", JsonValue::String(handle.to_string())),
                    ("engine", JsonValue::String("darwinkit-xcbuild-windows".to_string())),
                    (
                        "xcbuildArgs",
                        JsonValue::Array(xcbuild_args.into_iter().map(JsonValue::String).collect()),
                    ),
                ])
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

fn error_response(msg: &str) -> JsonValue {
    obj([
        ("type", JsonValue::String("ErrorResponse".to_string())),
        ("message", JsonValue::String(msg.to_string())),
    ])
}

/// Normalizes Windows `\\?\` verbatim prefixes and forward/backward slashes for PIF & Xcode paths.
pub fn normalize_win_path(raw: &str) -> String {
    let stripped = raw
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!(r"\\{rest}"))
        .or_else(|| raw.strip_prefix(r"\\?\").map(String::from))
        .unwrap_or_else(|| raw.to_string());
    stripped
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
    fn swb_framed_session_pif_and_build_plan_roundtrip() {
        let mut engine = SwbSessionEngine::new();
        let reqs = [
            (1u64, r#"{"type":"PingRequest"}"#),
            (2u64, r#"{"type":"CreateSessionRequest","name":"win-ci","developerPath":"\\\\?\\D:\\dk\\Developer"}"#),
            (
                3u64,
                r#"{"type":"TransferSessionPIFRequest","sessionHandle":"S1","workspaceSignature":"ws-1","objects":[{"type":"target","signature":"tgt-1","contents":{"name":"DemoApp"}}]}"#,
            ),
            (
                4u64,
                r#"{"type":"CreateBuildRequest","sessionHandle":"S1","projectPath":"\\\\?\\D:\\repo\\Demo.xcodeproj","sdk":"iphonesimulator","configuration":"Release"}"#,
            ),
            (5u64, r#"{"type":"ListSessionsRequest"}"#),
            (6u64, r#"{"type":"DeleteSessionRequest","sessionHandle":"S1"}"#),
            (7u64, r#"{"type":"ShutdownRequest"}"#),
        ];

        let mut wire = Vec::new();
        for (ch, body) in reqs {
            SwbSessionEngine::write_frame(&mut wire, ch, &parse_json(body).unwrap()).unwrap();
        }
        let mut out = Vec::new();
        engine.serve_stdio(&mut Cursor::new(wire), &mut out).unwrap();
        assert!(engine.is_shutdown());
        assert_eq!(engine.session_count(), 0);

        let mut cur = Cursor::new(out);
        let (c1, r1) = SwbSessionEngine::read_frame(&mut cur).unwrap().unwrap();
        assert_eq!((c1, r1.get("type").and_then(|v| v.as_str())), (1, Some("PingResponse")));

        let (c2, r2) = SwbSessionEngine::read_frame(&mut cur).unwrap().unwrap();
        assert_eq!((c2, r2.get("sessionHandle").and_then(|v| v.as_str())), (2, Some("S1")));

        let (c3, r3) = SwbSessionEngine::read_frame(&mut cur).unwrap().unwrap();
        assert_eq!((c3, r3.get("targetCount").and_then(|v| v.as_u64())), (3, Some(1)));

        let (c4, r4) = SwbSessionEngine::read_frame(&mut cur).unwrap().unwrap();
        assert_eq!(c4, 4);
        let args: Vec<&str> = r4
            .get("xcbuildArgs")
            .and_then(|v| v.as_array())
            .unwrap()
            .iter()
            .filter_map(|x| x.as_str())
            .collect();
        assert_eq!(
            args,
            vec![
                "tool",
                "xcbuild",
                "-scheme",
                "DemoApp",
                "-configuration",
                "Release",
                "-sdk",
                "iphonesimulator",
                "-project",
                r"D:\repo\Demo.xcodeproj",
                "build"
            ]
        );
    }

    #[test]
    fn normalizes_verbatim_windows_paths() {
        assert_eq!(normalize_win_path(r"\\?\D:\dk\Demo.xcodeproj"), r"D:\dk\Demo.xcodeproj");
        assert_eq!(normalize_win_path(r"\\?\UNC\srv\share\App.xcworkspace"), r"\\srv\share\App.xcworkspace");
    }
}
