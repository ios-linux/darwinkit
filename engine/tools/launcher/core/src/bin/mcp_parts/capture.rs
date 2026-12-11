//! x86sim mcp: capture bundles and the frame keeper (core capture.rs): sim_capture.
use serde_json::{json, Value};
use x86sim_core::{capture, instance, json};

pub fn tools(phone: &Value) -> Vec<Value> {
    vec![json!({"name": "sim_capture", "description": "Everything about the device's state now, in one folder for a bug report or a failed test: screen.png, video.mp4 (the last seconds of screen, when the frame keeper runs), ax.txt / ax.json (the accessibility snapshot), app.log (the app's crash report and os_log), state.json (device and app state), summary.md and index.html. Answers the folder and what could not be captured. action=ring_start keeps the device's last `secs` seconds (default 12) of screen in memory from now on, so a later capture has the video (ring_stop / ring_status). x86sim test --capture-on-failure does this for each failed test.",
           "inputSchema": {"type": "object", "properties": {
               "phone": phone,
               "action": {"type": "string", "enum": ["capture", "ring_start", "ring_stop", "ring_status"], "description": "default capture"},
               "out": {"type": "string", "description": "the folder (default: scratch/captures/<device>-<time>)"},
               "bundle_id": {"type": "string", "description": "the app whose log and state to take (default: the app in front)"},
               "label": {"type": "string", "description": "a title (a test's name)"},
               "note": {"type": "string", "description": "why (a failure message)"},
               "secs": {"type": "number", "description": "capture: seconds of video (default all kept); ring_start: seconds to keep (default 12)"},
               "fps": {"type": "number", "description": "ring_start: frames kept a second (default 8)"}}}})]
}

/// Some(json) for sim_capture, None for other tools
pub fn call(name: &str, a: &Value, phone: &dyn Fn() -> anyhow::Result<instance::Instance>) -> Option<anyhow::Result<Value>> {
    if name != "sim_capture" {
        return None;
    }
    Some((|| -> anyhow::Result<Value> {
        let inst = phone()?;
        let s = |k: &str| a[k].as_str().filter(|v| !v.is_empty()).map(String::from);
        match a["action"].as_str().unwrap_or("capture") {
            // (no owner: the MCP server's tools return at once; the keeper ends at ring_stop or after its max life)
            "ring_start" => json::value(&capture::ring_start(&inst, a["secs"].as_f64().unwrap_or(capture::DEFAULT_SECS), a["fps"].as_f64().unwrap_or(capture::DEFAULT_FPS), None, capture::DEFAULT_LIFE)?),
            "ring_stop" => json::value(&capture::ring_stop(&inst)),
            "ring_status" => json::value(&capture::ring_status(&inst)),
            "capture" => {
                let dir = s("out").map(std::path::PathBuf::from).unwrap_or_else(|| {
                    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
                    x86sim_core::aot::scratch().join("captures").join(format!("{}-{t}", inst.name.replace(['/', ' '], "_")))
                });
                let o = capture::BundleOpts { app: s("bundle_id"), label: s("label"), note: s("note"), secs: a["secs"].as_f64(), ..Default::default() };
                json::value(&capture::bundle(&inst, &dir, &o)?)
            }
            o => Err(anyhow::anyhow!("action: capture, ring_start, ring_stop or ring_status, not {o}")),
        }
    })())
}
