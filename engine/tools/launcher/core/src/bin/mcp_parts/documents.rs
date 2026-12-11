//! x86sim mcp: sim_documents, the Files app's On My iPhone (core documents.rs). Kept apart from mcp.rs's own tools so
//! the two merge easily.
use serde_json::{json, Value};
use x86sim_core::{documents, instance, json};

pub fn tools(phone: &Value) -> Vec<Value> {
    vec![json!({"name": "sim_documents", "description": "Documents in the Files app's On My iPhone (On My iPad): the device's local File Provider storage. action=add copies files or folders from this machine into it (paths; folder: a folder in it, made if needed; same name replaced), list shows what it holds (every level, with sizes), remove deletes a file or folder from it. Files shows them at once and opens them. Names are kept as given; a name given here matches in any Unicode normalization (NFC / NFD). A fresh device gets its storage the first time Files runs: on a running device it is opened once for that.",
           "inputSchema": {"type": "object", "properties": {"phone": phone,
               "action": {"type": "string", "enum": ["add", "list", "remove"], "description": "default list"},
               "paths": {"type": "array", "items": {"type": "string"}, "description": "add: files or folders on this machine"},
               "folder": {"type": "string", "description": "add / list: a folder inside the storage (\"\" its top)"},
               "path": {"type": "string", "description": "remove: the file or folder inside the storage"}}}})]
}

/// Some(json) for sim_documents, None for other tools
pub fn call(name: &str, a: &Value, phone: &dyn Fn() -> anyhow::Result<instance::Instance>) -> Option<anyhow::Result<Value>> {
    if name != "sim_documents" {
        return None;
    }
    Some((|| -> anyhow::Result<Value> {
        let inst = phone()?;
        let folder = a["folder"].as_str().unwrap_or("");
        let title = documents::title(&inst);
        Ok(match a["action"].as_str().unwrap_or("list") {
            "add" => {
                let paths: Vec<std::path::PathBuf> = match &a["paths"] {
                    Value::Array(v) => v.iter().filter_map(|p| p.as_str()).map(Into::into).collect(),
                    Value::String(s) => vec![s.into()],
                    _ => vec![],
                };
                let added = documents::add(&inst, &paths, folder)?;
                let text = format!("{}: added to {title}: {}", inst.name, added.iter().map(|e| e.path.as_str()).collect::<Vec<_>>().join(", "));
                let mut v = json::value(&documents::Documents { added: Some(added), ..documents::Documents::of(&inst) })?;
                v["text"] = json!(text);
                v
            }
            "list" => {
                let (dir, entries) = documents::list(&inst, folder)?;
                json::value(&documents::Documents { host_dir: Some(dir), entries: Some(entries), ..documents::Documents::of(&inst) })?
            }
            "remove" => {
                let p = a["path"].as_str().unwrap_or("");
                let e = documents::remove(&inst, p)?;
                let text = format!("{}: removed {} from {title}", inst.name, e.path);
                let mut v = json::value(&documents::Documents { removed: Some(e), ..documents::Documents::of(&inst) })?;
                v["text"] = json!(text);
                v
            }
            other => anyhow::bail!("sim_documents: action {other:?}: add, list or remove"),
        })
    })())
}
