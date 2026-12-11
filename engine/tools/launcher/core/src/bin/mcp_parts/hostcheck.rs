//! x86sim mcp: host_check, can a phone run on this machine and what is missing (core hostcheck.rs). Kept apart from
//! mcp.rs's own tools so the two merge easily.
use serde_json::{json, Value};

pub fn tools() -> Vec<Value> {
    vec![json!({"name": "host_check", "description": "Can a device run on this machine, and what is missing: processor (x86-64), kernel (overlayfs), memory, disk, Vulkan drivers and the GPU a device would render on, programs and libraries, systemd user manager (resource limits), Darling (installed; no-root user namespace mode or setuid), runtimes installed with their pre-translated (AOT) image state, and every device: off / starting / running / unresponsive, home screen, SpringBoard answering. Each check has a level (Ok / Warn / Fail), a detail and what to do; ready is false when any check fails. aot=false skips reading the AOT images (faster).",
           "inputSchema": {"type": "object", "properties": {"aot": {"type": "boolean", "description": "read each runtime's AOT image state (default true; a second or two per runtime)"}}}})]
}

/// Some(json) for host_check, None for other tools
pub fn call(name: &str, a: &Value) -> Option<anyhow::Result<Value>> {
    if name != "host_check" {
        return None;
    }
    let r = x86sim_core::hostcheck::run(a["aot"].as_bool().unwrap_or(true));
    let text = x86sim_core::hostcheck::text(&r);
    Some(serde_json::to_value(&r).map_err(Into::into).map(|mut v| {
        v["text"] = json!(text);
        v
    }))
}
