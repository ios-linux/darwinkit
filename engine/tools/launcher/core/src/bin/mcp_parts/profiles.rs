//! MCP tool profile filtering & schema compaction (`--tools core`, `--tools all`, comma-separated
//! groups, and `--compact` JSON output mode; `FEAT-MCP-1` / Wave O2).
//!
//! Cuts the `tools/list` schema payload from ~120 KB down to <= 16 KB (~87%+ token reduction) when
//! running with `--tools core` while preserving every parameter name, JSON Schema type, enum, and
//! `required` contract for strict argument validation.

use serde_json::{json, Map, Value};
use std::collections::HashSet;

/// Maximum serialized byte size of `tools/list` JSON under `--tools core` (`E17` gate: `<= 16 KB`).
pub const CORE_TOOLS_LIST_MAX_BYTES: usize = 16_384;

/// Core 20-tool autonomous driving, verification, accessibility, and XCTest profile.
pub const CORE_TOOLS: &[&str] = &[
    "phones_list",
    "sim_start",
    "sim_stop",
    "app_install",
    "app_launch",
    "app_terminate",
    "app_logs",
    "snapshot",
    "screenshot",
    "tap",
    "type",
    "swipe",
    "scroll",
    "key",
    "wait_for",
    "expect",
    "batch",
    "open_url",
    "ax_audit",
    "xctest_run",
];

/// CLI options accepted by `x86sim mcp`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpCliOpts {
    /// Tool selection profile (`"all"`, `"core"`, or comma-separated groups/tool names).
    pub tools_spec: String,
    /// Emit compact single-line JSON outputs instead of pretty-printed JSON.
    pub compact: bool,
}

impl Default for McpCliOpts {
    fn default() -> Self {
        Self {
            tools_spec: "all".into(),
            compact: false,
        }
    }
}

/// Parses `x86sim mcp` CLI flags (`--tools <spec>`, `--tools=<spec>`, `--compact`) with
/// environment fallbacks (`X86SIM_MCP_TOOLS`, `X86SIM_MCP_COMPACT`).
pub fn parse_cli_opts<I, S>(args: I) -> McpCliOpts
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut opts = McpCliOpts {
        tools_spec: std::env::var("X86SIM_MCP_TOOLS")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "all".into()),
        compact: std::env::var("X86SIM_MCP_COMPACT")
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")),
    };
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        let s = arg.as_ref();
        if let Some(v) = s.strip_prefix("--tools=") {
            if !v.trim().is_empty() {
                opts.tools_spec = v.trim().to_string();
            }
        } else if s == "--tools" {
            if let Some(v) = it.next() {
                let v = v.as_ref().trim();
                if !v.is_empty() {
                    opts.tools_spec = v.to_string();
                }
            }
        } else if s == "--compact" {
            opts.compact = true;
        }
    }
    opts
}

fn matches_group(group: &str, name: &str) -> bool {
    match group {
        "all" => true,
        "core" => CORE_TOOLS.contains(&name),
        "device" | "simctl" => {
            name.starts_with("sim_")
                || name.starts_with("feature")
                || name.starts_with("phone_")
                || matches!(name, "phones_list" | "aot_status" | "runtime_delete" | "pool_status")
        }
        "ui" | "ax" => matches!(
            name,
            "snapshot"
                | "screenshot"
                | "tap"
                | "long_press"
                | "type"
                | "fill"
                | "drag"
                | "set_value"
                | "key"
                | "scroll"
                | "scroll_to"
                | "swipe"
                | "pinch"
                | "wait_for"
                | "expect"
                | "batch"
                | "press"
                | "ax_inspect"
                | "ax_audit"
                | "ax_action"
                | "screen_compare"
        ),
        "app" => {
            name.starts_with("app_")
                || matches!(
                    name,
                    "open_url" | "sim_documents" | "sim_addmedia" | "sim_appinfo" | "sim_install_app_data"
                )
        }
        "xctest" => name == "xctest_run",
        "net" => name.starts_with("net_"),
        "web" => name.starts_with("web_"),
        "debug" => name.starts_with("debug_") || name.starts_with("profile_"),
        "dev" => name.starts_with("dev_"),
        "share" => name.starts_with("share_"),
        "capture" => matches!(
            name,
            "sim_capture" | "sim_diagnose" | "sim_record_video" | "sim_screenshot" | "host_check"
        ),
        explicit => name == explicit,
    }
}

fn concise_description(name: &str, raw: &str) -> String {
    let override_desc = match name {
        "phones_list" => Some("List simulator devices, states, memory/CPU, and readiness."),
        "sim_start" => Some("Start a simulator device (supports queue wait_s and priority)."),
        "sim_stop" => Some("Stop a running simulator device."),
        "app_install" => Some("Install an .app/.ipa/.xcarchive/.zip/.tar or URL onto a device."),
        "app_launch" => Some("Launch an installed app by bundle_id with optional args/env."),
        "app_terminate" => Some("Terminate a running app by bundle_id."),
        "app_logs" => Some("Read an app's crash report and os_log tail."),
        "snapshot" => Some("Accessibility tree snapshot with stable @refs, optional diff/json/ocr."),
        "screenshot" => Some("Capture screen as PNG or JPEG (format, quality, marks, target crop)."),
        "tap" => Some("Tap @ref, id:..., label text, or x/y coordinates."),
        "type" => Some("Type text into focused or targeted field (clear, submit, keys)."),
        "swipe" => Some("Swipe direction, system gesture, or x1,y1->x2,y2."),
        "scroll" => Some("Scroll screen or target container in direction by amount."),
        "key" => Some("Press hardware keyboard key or shortcut (e.g. return, cmd+a)."),
        "wait_for" => Some("Wait for target, any_of conditions, network_idle_ms, or no_crash."),
        "expect" => Some("Assert UI element presence/value/state/count with optional timeout."),
        "batch" => Some("Run multiple tool steps sequentially in one call."),
        "open_url" => Some("Open a URL or deep link on the device."),
        "ax_audit" => Some("Accessibility & layout audit (contrast, hit-region, overlap, RTL, dark mode, ui_diff)."),
        "xctest_run" => Some("Run XCTest/XCUITest/Swift Testing bundle or .xctestrun."),
        _ => None,
    };
    if let Some(d) = override_desc {
        return d.to_string();
    }
    let first_sentence = raw
        .split_once(". ")
        .map(|(a, _)| a)
        .unwrap_or(raw)
        .trim();
    if first_sentence.len() <= 110 {
        first_sentence.to_string()
    } else {
        let mut s: String = first_sentence.chars().take(107).collect();
        s.push_str("...");
        s
    }
}

fn compact_schema_prop(prop_name: &str, prop: &Value) -> Value {
    let Some(obj) = prop.as_object() else {
        return prop.clone();
    };
    let mut out = Map::new();
    for key in ["type", "enum", "minimum", "maximum", "additionalProperties", "required"] {
        if let Some(v) = obj.get(key) {
            out.insert(key.to_string(), v.clone());
        }
    }
    if let Some(items) = obj.get("items") {
        out.insert("items".to_string(), compact_schema_prop("items", items));
    }
    if let Some(props) = obj.get("properties").and_then(Value::as_object) {
        let mut nested = Map::new();
        for (k, v) in props {
            nested.insert(k.clone(), compact_schema_prop(k, v));
        }
        out.insert("properties".to_string(), Value::Object(nested));
    }
    if prop_name == "phone" {
        // Keep phone schema minimal — repeated on nearly every tool!
        return json!({"type": "string"});
    }
    Value::Object(out)
}

/// Compacts a single tool entry while preserving all property names, types, enums, and required keys.
pub fn compact_tool_schema(tool: &Value) -> Value {
    let name = tool["name"].as_str().unwrap_or("");
    let desc = concise_description(name, tool["description"].as_str().unwrap_or(""));
    let mut schema = Map::new();
    schema.insert("type".into(), json!("object"));
    let mut props_out = Map::new();
    if let Some(props) = tool["inputSchema"]["properties"].as_object() {
        for (k, v) in props {
            props_out.insert(k.clone(), compact_schema_prop(k, v));
        }
    }
    schema.insert("properties".into(), Value::Object(props_out));
    if let Some(req) = tool["inputSchema"].get("required") {
        schema.insert("required".into(), req.clone());
    }
    let mut out = json!({
        "name": name,
        "description": desc,
        "inputSchema": Value::Object(schema),
    });
    if let Some(ann) = tool.get("annotations") {
        out["annotations"] = ann.clone();
    }
    out
}

/// Filters `all` tools according to `--tools <spec>` (e.g. `"core"`, `"all"`, `"core,net,debug"`).
/// When `spec` does not include `"all"`, schemas are compacted to slash LLM token overhead by ~87%.
pub fn filter_tools(all: &Value, spec: &str) -> Value {
    let groups: Vec<&str> = spec
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if groups.is_empty() || groups.iter().any(|g| g.eq_ignore_ascii_case("all")) {
        return all.clone();
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for tool in all.as_array().into_iter().flatten() {
        let name = tool["name"].as_str().unwrap_or("");
        if seen.contains(name) {
            continue;
        }
        if groups.iter().any(|g| matches_group(&g.to_ascii_lowercase(), name)) {
            seen.insert(name.to_string());
            out.push(compact_tool_schema(tool));
        }
    }
    Value::Array(out)
}

/// Formats JSON tool output using compact single-line JSON when `compact == true`
/// or pretty-printed JSON when `compact == false`.
pub fn format_json(v: &Value, compact: bool) -> String {
    if compact {
        serde_json::to_string(v).unwrap_or_default()
    } else {
        serde_json::to_string_pretty(v).unwrap_or_default()
    }
}
