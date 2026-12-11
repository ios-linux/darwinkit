//! x86sim mcp: a device's translator settings (core jitconf.rs, <device>/translator.conf): sim_translator.
use serde_json::{json, Value};
use x86sim_core::{instance, jitconf};

pub fn tools(phone: &Value) -> Vec<Value> {
    vec![json!({"name": "sim_translator", "description": "A device's translator settings: X86SIM_A64_* knobs of the arm64 translator (CODECACHE_MB, CODECACHE_OVERFLOW_MB, INTERP, STATS, ...) for every process of the device or one program, kept in <device>/translator.conf and read by each process at its start (env given to a boot never reaches its daemons). Without set/unset/clear: the settings. Processes started after a change get it: relaunch the app, or sim_restart for daemons. A setting that changes translated code (anything not runtime-only, e.g. FUSE_SVC) runs that program without the shared pre-translated image (slower start).",
           "inputSchema": {"type": "object", "properties": {
               "phone": phone,
               "set": {"type": "object", "additionalProperties": {"type": ["string", "number"]}, "description": "KEY: value pairs, KEY with or without X86SIM_A64_ (e.g. {\"CODECACHE_MB\": 1024})"},
               "unset": {"type": "array", "items": {"type": "string"}, "description": "KEYs to remove"},
               "program": {"type": "string", "description": "one program by its file name (SpringBoard, backboardd, an app's executable); default * (every program). With unset, \"all\" removes the KEYs of every program"},
               "clear": {"type": "boolean", "description": "remove every setting"}}}})]
}

/// Some(json) for sim_translator, None for other tools
pub fn call(name: &str, a: &Value, phone: &dyn Fn() -> anyhow::Result<instance::Instance>) -> Option<anyhow::Result<Value>> {
    if name != "sim_translator" {
        return None;
    }
    Some((|| -> anyhow::Result<Value> {
        let inst = phone()?;
        let program = a["program"].as_str().filter(|p| !p.is_empty());
        let mut changed = false;
        if a["clear"].as_bool() == Some(true) {
            jitconf::clear(&inst.dir)?;
            changed = true;
        }
        if let Some(keys) = a["unset"].as_array() {
            let keys: Vec<String> = keys.iter().filter_map(|k| k.as_str().map(String::from)).collect();
            let all = program == Some("all");
            jitconf::unset(&inst.dir, if all { None } else { program }, &keys, all)?;
            changed = true;
        }
        if let Some(m) = a["set"].as_object().filter(|m| !m.is_empty()) {
            let pairs: Vec<String> = m.iter().map(|(k, v)| format!("{k}={}", v.as_str().map(String::from).unwrap_or_else(|| v.to_string()))).collect();
            jitconf::set(&inst.dir, program, &pairs)?;
            changed = true;
        }
        let t = jitconf::info(&inst, changed);
        let mut text = format!("{}: {}", inst.name, jitconf::describe(&t.settings));
        if t.needs_restart {
            text += "\nthis boot predates per-device settings: restart to apply (sim_restart)";
        } else if changed && t.running {
            text += "\napplies to processes started from now on: relaunch the app, or sim_restart for daemons";
        }
        let mut v = x86sim_core::json::value(&t)?;
        v["text"] = json!(text);
        Ok(v)
    })())
}
