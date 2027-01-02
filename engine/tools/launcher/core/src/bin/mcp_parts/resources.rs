//! MCP Resources (`resources/list`, `resources/templates/list`, `resources/read`) exposing
//! live simulator state via `darwinkit://device/{name}/{ax,logs,screenshot,metrics}` URIs
//! (`FEAT-MCP-1` / Wave O2).

use serde_json::{json, Value};
use x86sim_core::{ax, instance};

/// Canonical URI prefix for all DarwinKit device resources.
pub const DEVICE_URI_PREFIX: &str = "darwinkit://device/";

/// Resource sub-kind under `darwinkit://device/{name}/...`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResourceKind {
    Ax,
    Logs,
    Screenshot { png: bool },
    Metrics,
}

/// Minimal percent-decoder for URI path segments (rejects invalid hex or control bytes).
fn pct_decode_segment(raw: &str) -> Result<String, String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(format!("truncated percent-escape in {raw:?}"));
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3])
                .map_err(|_| format!("invalid percent-escape in {raw:?}"))?;
            let val = u8::from_str_radix(hex, 16)
                .map_err(|_| format!("invalid hex escape %{hex} in {raw:?}"))?;
            out.push(val);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let decoded = String::from_utf8(out).map_err(|_| "resource URI segment is not valid UTF-8".to_string())?;
    if decoded.is_empty()
        || decoded == "."
        || decoded == ".."
        || decoded.contains('/')
        || decoded.contains('\\')
        || decoded.contains('\0')
        || decoded.chars().any(char::is_control)
    {
        return Err(format!("unsafe device name {decoded:?} in resource URI"));
    }
    Ok(decoded)
}

fn pct_encode_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Parses and validates a `darwinkit://device/{name}/{ax|logs|screenshot|metrics}` URI.
pub fn parse_resource_uri(uri: &str) -> Result<(String, ResourceKind), String> {
    let rest = uri
        .strip_prefix(DEVICE_URI_PREFIX)
        .ok_or_else(|| format!("unsupported resource URI {uri:?} (expected {DEVICE_URI_PREFIX}{{name}}/{{ax|logs|screenshot|metrics}})"))?;
    let (path_part, query) = rest.split_once('?').unwrap_or((rest, ""));
    let mut segs = path_part.split('/');
    let raw_name = segs.next().unwrap_or("");
    let raw_kind = segs.next().unwrap_or("");
    if segs.next().is_some() || raw_name.is_empty() || raw_kind.is_empty() {
        return Err(format!("malformed resource URI {uri:?}"));
    }
    let name = pct_decode_segment(raw_name)?;
    let kind = match raw_kind {
        "ax" => ResourceKind::Ax,
        "logs" => ResourceKind::Logs,
        "screenshot" => {
            let png = query
                .split('&')
                .any(|kv| kv.eq_ignore_ascii_case("format=png"));
            ResourceKind::Screenshot { png }
        }
        "metrics" => ResourceKind::Metrics,
        other => return Err(format!("unknown device resource kind {other:?} (expected ax, logs, screenshot, metrics)")),
    };
    Ok((name, kind))
}

/// Static MCP `resources/templates/list` entries.
pub fn resource_templates() -> Value {
    json!([
        {
            "uriTemplate": "darwinkit://device/{name}/ax",
            "name": "Device Accessibility Tree",
            "description": "Live accessibility element snapshot with @refs for a simulator device.",
            "mimeType": "text/plain"
        },
        {
            "uriTemplate": "darwinkit://device/{name}/logs",
            "name": "Device Logs",
            "description": "Recent simulator boot/system/app logs for a device.",
            "mimeType": "text/plain"
        },
        {
            "uriTemplate": "darwinkit://device/{name}/screenshot",
            "name": "Device Screenshot",
            "description": "Current upright screen capture (JPEG quality 75 by default; ?format=png for PNG).",
            "mimeType": "image/jpeg"
        },
        {
            "uriTemplate": "darwinkit://device/{name}/metrics",
            "name": "Device Metrics",
            "description": "Live simulator state, memory MB, CPU %, processes, uptime, and GPU metrics.",
            "mimeType": "application/json"
        }
    ])
}

fn allowed_phone_env() -> Option<String> {
    std::env::var("X86SIM_MCP_ALLOWED_PHONE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn partner_id(allowed: &str) -> Option<String> {
    let all = instance::list();
    let udid = all.iter().find(|i| i.id == allowed || i.name == allowed)?.udid.clone();
    let other = x86sim_core::pairs::list()
        .into_iter()
        .find_map(|p| p.peer_of(&udid).map(String::from))?;
    all.into_iter().find(|i| i.udid == other).map(|i| i.id)
}

fn device_allowed(dev: &instance::Instance, allowed: &str) -> bool {
    if dev.id == allowed || dev.name == allowed {
        return true;
    }
    partner_id(allowed).as_deref() == Some(dev.id.as_str())
}

/// Concrete MCP `resources/list` entries for all configured simulator devices (filtered by
/// `X86SIM_MCP_ALLOWED_PHONE` when running under a single-device scoped HTTP session).
pub fn list_resources() -> Value {
    let allowed = allowed_phone_env();
    let mut out = Vec::new();
    for dev in instance::list() {
        if let Some(ref a) = allowed {
            if !device_allowed(&dev, a) {
                continue;
            }
        }
        let enc = pct_encode_segment(&dev.name);
        out.push(json!({
            "uri": format!("{DEVICE_URI_PREFIX}{enc}/ax"),
            "name": format!("{} — AX Tree", dev.name),
            "mimeType": "text/plain"
        }));
        out.push(json!({
            "uri": format!("{DEVICE_URI_PREFIX}{enc}/logs"),
            "name": format!("{} — Logs", dev.name),
            "mimeType": "text/plain"
        }));
        out.push(json!({
            "uri": format!("{DEVICE_URI_PREFIX}{enc}/screenshot"),
            "name": format!("{} — Screenshot", dev.name),
            "mimeType": "image/jpeg"
        }));
        out.push(json!({
            "uri": format!("{DEVICE_URI_PREFIX}{enc}/metrics"),
            "name": format!("{} — Metrics", dev.name),
            "mimeType": "application/json"
        }));
    }
    Value::Array(out)
}

/// Reads a single MCP resource URI and returns the MCP `resources/read` result object.
pub fn read_resource(uri: &str, compact: bool) -> Result<Value, (i64, String)> {
    let (name, kind) = parse_resource_uri(uri).map_err(|e| (-32602, e))?;
    let inst = instance::find(&name)
        .ok_or_else(|| (-32602, format!("no device {name:?} for resource {uri}")))?;
    if let Some(ref allowed) = allowed_phone_env() {
        if !device_allowed(&inst, allowed) {
            return Err((-32602, format!("resource {uri:?}: this session is scoped to another device")));
        }
    }

    match kind {
        ResourceKind::Ax => {
            let snap = ax::snapshot(&inst, ax::SnapOpts::default())
                .map_err(|e| (-32603, format!("ax snapshot failed: {e:#}")))?;
            Ok(json!({
                "contents": [{
                    "uri": uri,
                    "mimeType": "text/plain",
                    "text": snap.text()
                }]
            }))
        }
        ResourceKind::Logs => {
            let log_path = inst.log_dir.join("boot.log");
            let text = std::fs::read_to_string(&log_path)
                .map(|s| {
                    let lines: Vec<&str> = s.lines().collect();
                    let start = lines.len().saturating_sub(200);
                    lines[start..].join("\n")
                })
                .unwrap_or_else(|_| format!("(no log file yet at {})", log_path.display()));
            Ok(json!({
                "contents": [{
                    "uri": uri,
                    "mimeType": "text/plain",
                    "text": text
                }]
            }))
        }
        ResourceKind::Screenshot { png } => {
            let div = inst.scale.round().max(1.0) as u32;
            let (png_bytes, _, _) = ax::screenshot(&inst, div)
                .map_err(|e| (-32603, format!("screenshot failed: {e:#}")))?;
            if png {
                Ok(json!({
                    "contents": [{
                        "uri": uri,
                        "mimeType": "image/png",
                        "blob": ax::base64(&png_bytes)
                    }]
                }))
            } else {
                let jpg = super::encode_png_to_jpeg(&png_bytes, 75)
                    .map_err(|e| (-32603, format!("jpeg encode failed: {e:#}")))?;
                Ok(json!({
                    "contents": [{
                        "uri": uri,
                        "mimeType": "image/jpeg",
                        "blob": ax::base64(&jpg)
                    }]
                }))
            }
        }
        ResourceKind::Metrics => {
            let phones = instance::Phones::now();
            let summary = phones
                .phones
                .into_iter()
                .find(|d| d.id == inst.id || d.name == inst.name);
            let payload = match summary {
                Some(s) => serde_json::to_value(s).unwrap_or_else(|_| json!({"name": inst.name})),
                None => json!({"name": inst.name, "id": inst.id, "state": "unknown"}),
            };
            let text = super::mcp_profiles::format_json(&payload, compact);
            Ok(json!({
                "contents": [{
                    "uri": uri,
                    "mimeType": "application/json",
                    "text": text
                }]
            }))
        }
    }
}
