//! The audit log of MCP over HTTP: a JSON line per tool call (who, session, tool, device, ok or the error, time) and
//! per session start and end, in ~/.local/state/x86sim/mcp-audit.log (0600; rotated at 5 MB to .1). Arguments are not
//! written (text typed into a phone may be a password); a call's device is. The hub reads the tail
//! (GET /api/mcp/audit).
use super::Session;
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

const MAX_BYTES: u64 = 5 << 20;
static LOCK: Mutex<()> = Mutex::new(());

pub fn path() -> PathBuf {
    super::super::log_path().with_file_name("mcp-audit.log")
}

fn write(v: Value) {
    if cfg!(test) {
        return;
    }
    use std::os::unix::fs::OpenOptionsExt;
    let _g = LOCK.lock().unwrap();
    let p = path();
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    if std::fs::metadata(&p).is_ok_and(|m| m.len() > MAX_BYTES) {
        let _ = std::fs::rename(&p, p.with_extension("log.1"));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(&p) {
        let _ = writeln!(f, "{v}");
    }
}

fn base(s: &Session) -> Value {
    json!({"t": super::super::now_s(), "session": &s.id[..6], "who": s.who, "scope": s.scope.describe()})
}

pub(super) fn event(s: &Session, what: &str) {
    let mut v = base(s);
    v["event"] = json!(what);
    write(v);
}

/// A tool call and how it ended
pub(super) fn call(s: &Session, tool: &str, args: &Value, result: &Value, took: Duration) {
    let mut v = base(s);
    v["tool"] = json!(tool);
    if let Some(p) = args["phone"].as_str().or(args["device"].as_str()) {
        v["phone"] = json!(p);
    }
    let err = result["isError"].as_bool() == Some(true) || result.get("error").is_some();
    v["ok"] = json!(!err);
    if err {
        let t = result["content"][0]["text"].as_str().or(result["error"]["message"].as_str()).unwrap_or("");
        v["error"] = json!(t.chars().take(200).collect::<String>());
    }
    v["ms"] = json!(took.as_millis() as u64);
    write(v);
}

/// The last `n` lines, newest last
pub fn tail(n: usize) -> Vec<Value> {
    let t = std::fs::read_to_string(path()).unwrap_or_default();
    let lines: Vec<&str> = t.lines().collect();
    lines[lines.len().saturating_sub(n)..].iter().filter_map(|l| serde_json::from_str(l).ok()).collect()
}
