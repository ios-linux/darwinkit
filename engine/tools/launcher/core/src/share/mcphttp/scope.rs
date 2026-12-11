//! What an MCP session may do. Full (the owner, a full agent link): everything, as the user. Devices (a devices-only
//! agent link, or an OAuth client given scope mcp:devices): the tools that drive devices and apps, not the ones that
//! reach the machine itself (builds, lldb, sharing, the host's settings and files); a path argument only inside the
//! MCP upload and output folders (what file_upload_url and the capture tools use); download links only for files
//! there or in a device's own folder; and, for a link limited to a device, that device only (and its paired watch).
use super::super::server::Grant;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq)]
pub enum Scope {
    Full,
    Devices { phone: Option<String> },
}

/// The tools a devices-only session may use. Not: debug_* (lldb runs commands on this machine), dev_* (builds here),
/// share_* (the server, its tokens), sim_add_device / sim_delete / sim_clone / sim_erase / runtime_delete /
/// sim_upgrade (the machine's devices and runtimes), feature_set / features_preset / sim_gpu / sim_translator /
/// sim_limits / sim_fidelity / sim_logverbose / sim_pair* (a device's setup for everyone), sim_install_app_data and
/// sim_diagnose / sim_capture (files of this machine), host_check.
#[rustfmt::skip]
const DEVICE_TOOLS: &[&str] = &[
    "phones_list", "sim_status", "sim_devices", "features_list", "feature_get", "aot_status", "pool_status", "phone_take", "phone_release",
    "sim_start", "sim_stop", "sim_restart", "snapshot", "screenshot", "tap", "long_press", "type", "fill", "set_value", "drag", "key", "scroll",
    "scroll_to", "swipe", "pinch", "wait_for", "expect", "batch", "press", "open_url", "app_install", "app_uninstall", "app_launch", "app_terminate",
    "app_list", "app_state", "app_logs", "ax_inspect", "ax_audit", "ax_action", "sim_button", "sim_crown", "sim_fold", "sim_shake",
    "sim_orientation", "sim_biometric", "sim_gamepad", "sim_pointer", "sim_system", "sim_keyboard", "sim_memory_warning", "sim_location",
    "sim_privacy", "sim_push", "sim_addmedia", "sim_appinfo", "sim_getenv", "sim_ui", "sim_status_bar", "sim_pasteboard", "sim_locale",
    "sim_timezone", "sim_keychain_reset", "sim_screenshot", "sim_record_video", "sim_processes", "sim_documents", "net_capture", "net_log",
    "net_request", "net_mock", "web_targets", "web_eval", "web_console", "web_dom", "web_network", "xctest_run", "profile_start", "profile_stop",
    "file_upload_url", "sim_env", "screen_compare",
];

/// Arguments that are paths on this machine, per tool
const PATH_ARGS: &[(&str, &[&str])] = &[
    ("app_install", &["path"]),
    ("screenshot", &["path"]),
    ("sim_record_video", &["path"]),
    ("sim_screenshot", &["path"]),
    // its "path" (remove) is inside the device's storage, kept there by the tool itself
    ("sim_documents", &["paths"]),
    ("sim_addmedia", &["paths"]),
    ("net_mock", &["body_file"]),
    ("profile_stop", &["out"]),
    ("screen_compare", &["baseline", "image", "diff"]),
    ("xctest_run", &["app", "test_bundle", "xctestrun", "result_bundle", "baselines_project"]),
];

/// Tools that act on more than one device or the pool: a link limited to a device may not use them
const MANY_DEVICES: &[&str] = &["phone_take", "phone_release", "pool_status"];

impl Scope {
    pub fn of(g: &Grant) -> Scope {
        match g.agent {
            Some(super::super::AgentKind::Devices) => Scope::Devices { phone: g.phone.clone() },
            _ => Scope::Full,
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Scope::Full => "full".into(),
            Scope::Devices { phone: None } => "devices".into(),
            Scope::Devices { phone: Some(p) } => format!("device {}", crate::instance::find(p).map(|i| i.name).unwrap_or_else(|| p.clone())),
        }
    }

    /// May this call run (its arguments adjusted: a link limited to a device names it when the call doesn't)
    pub fn check(&self, tool: &str, args: &mut Value) -> Result<(), String> {
        let Scope::Devices { phone } = self else { return Ok(()) };
        if !DEVICE_TOOLS.contains(&tool) {
            return Err(format!("{tool}: not for this link (a devices-only link drives devices and apps; it can't use the tools that reach the machine itself)"));
        }
        if !args.is_object() {
            *args = json!({});
        }
        if let Some(p) = phone {
            if MANY_DEVICES.contains(&tool) {
                return Err(format!("{tool}: this link is for one device"));
            }
            check_phone(p, args)?;
        }
        check_paths(tool, args)?;
        if tool == "batch" {
            for st in args["steps"].as_array_mut().into_iter().flatten() {
                let t = st["tool"].as_str().unwrap_or("").to_string();
                if !DEVICE_TOOLS.contains(&t.as_str()) || t == "batch" {
                    return Err(format!("batch step {t}: not for this link"));
                }
                if let Some(p) = phone {
                    if st.get("phone").is_some() || st.get("device").is_some() {
                        check_phone(p, st)?;
                    }
                }
                check_paths(&t, st)?;
            }
        }
        Ok(())
    }

    /// The list a session sees: only its tools
    pub fn list(&self, tools: &mut Vec<Value>) {
        tools.push(super::files::upload_tool());
        for t in tools.iter_mut().filter(|t| super::files::OUT_TOOLS.iter().any(|(n, _)| t["name"] == *n)) {
            if let Some(r) = t["inputSchema"]["required"].as_array_mut() {
                r.retain(|x| x != "path");
            }
            let d = t["description"].as_str().unwrap_or("").to_string();
            t["description"] = json!(format!("{d} path is optional here: without it the file goes to the x86Sim machine's scratch folder; the answer has a download link."));
        }
        let Scope::Devices { phone } = self else { return };
        tools.retain(|t| t["name"].as_str().is_some_and(|n| DEVICE_TOOLS.contains(&n) && !(phone.is_some() && MANY_DEVICES.contains(&n))));
    }

    /// May a file named in an answer be offered for download
    pub fn may_download(&self, p: &Path) -> bool {
        match self {
            Scope::Full => true,
            Scope::Devices { phone } => {
                let Ok(c) = p.canonicalize() else { return false };
                if under_mcp_dirs(&c) {
                    return true;
                }
                // a device's own folder (its logs, crash reports, app containers)
                crate::instance::list()
                    .iter()
                    .filter(|i| phone.as_ref().is_none_or(|p| *p == i.id || partner(p).as_deref() == Some(i.id.as_str())))
                    .any(|i| i.dir.canonicalize().is_ok_and(|d| c.starts_with(d)))
            }
        }
    }
}

/// The device's pair partner (a link for an iPhone drives its paired watch too): instance id to instance id
fn partner(id: &str) -> Option<String> {
    let all = crate::instance::list();
    let udid = all.iter().find(|i| i.id == id)?.udid.clone();
    let other = crate::pairs::list().into_iter().find_map(|p| p.peer_of(&udid).map(String::from))?;
    all.into_iter().find(|i| i.udid == other).map(|i| i.id)
}

fn check_phone(allowed: &str, args: &mut Value) -> Result<(), String> {
    let named = args["phone"].as_str().or(args["device"].as_str()).map(String::from);
    match named {
        None => {
            args["phone"] = json!(allowed);
            Ok(())
        }
        Some(n) => {
            let id = crate::instance::find(&n).map(|i| i.id);
            if id.as_deref() == Some(allowed) || id.is_some_and(|i| partner(allowed).as_deref() == Some(i.as_str())) {
                Ok(())
            } else {
                Err(format!("{n}: this link is for another device"))
            }
        }
    }
}

/// The MCP upload and output folders (files.rs), where a devices-only session's paths must be
pub fn mcp_dirs() -> Vec<PathBuf> {
    let s = crate::aot::scratch();
    let mut v = vec![s.join("mcp-out"), s.join("mcp-upload")];
    v.retain(|d| std::fs::create_dir_all(d).is_ok());
    v.into_iter().filter_map(|d| d.canonicalize().ok()).collect()
}

fn under_mcp_dirs(c: &Path) -> bool {
    mcp_dirs().iter().any(|d| c.starts_with(d) && c != d)
}

/// A path argument: its file (or, for one to be written, its folder) is inside the MCP folders, through no symlink
/// out of them
fn path_ok(p: &str) -> bool {
    let p = Path::new(p);
    if !p.is_absolute() || p.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return false;
    }
    match p.canonicalize() {
        Ok(c) => under_mcp_dirs(&c),
        // not there yet (an output): its folder must be
        Err(_) => p.parent().and_then(|d| d.canonicalize().ok()).is_some_and(|d| mcp_dirs().iter().any(|m| d.starts_with(m))),
    }
}

fn check_paths(tool: &str, args: &Value) -> Result<(), String> {
    let Some((_, keys)) = PATH_ARGS.iter().find(|(t, _)| *t == tool) else { return Ok(()) };
    for k in *keys {
        let vals: Vec<&str> = match &args[*k] {
            Value::String(s) => vec![s.as_str()],
            Value::Array(a) => a.iter().filter_map(|v| v.as_str()).collect(),
            _ => vec![],
        };
        for v in vals {
            // an app to install may come from the web
            if tool == "app_install" && (v.starts_with("https://") || v.starts_with("http://")) {
                continue;
            }
            if !path_ok(v) {
                return Err(format!("{tool} {k}={v:?}: a devices-only link reaches only the files it uploaded (file_upload_url) or a tool wrote for it"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_scope_keeps_to_devices() {
        let s = Scope::Devices { phone: None };
        assert!(s.check("tap", &mut json!({"target": "OK"})).is_ok());
        assert!(s.check("debug_command", &mut json!({"command": "platform shell id"})).is_err());
        assert!(s.check("dev_build", &mut json!({})).is_err());
        assert!(s.check("share_status", &mut json!({})).is_err());
        assert!(s.check("app_install", &mut json!({"path": "/etc/passwd"})).is_err());
        assert!(s.check("app_install", &mut json!({"path": "https://example.com/a.ipa"})).is_ok());
        assert!(s.check("sim_addmedia", &mut json!({"paths": ["/home/x/../../etc/shadow"]})).is_err());
        assert!(s.check("batch", &mut json!({"steps": [{"tool": "tap", "target": "x"}, {"tool": "debug_start", "app": "a"}]})).is_err());
        let up = mcp_dirs()[1].join("t-scope").join("a.png");
        std::fs::create_dir_all(up.parent().unwrap()).unwrap();
        std::fs::write(&up, b"x").unwrap();
        assert!(s.check("sim_addmedia", &mut json!({"paths": [up.to_string_lossy()]})).is_ok());
        let _ = std::fs::remove_dir_all(up.parent().unwrap());
        assert!(Scope::Full.check("debug_command", &mut json!({})).is_ok());
        let one = Scope::Devices { phone: Some("device-a64-nosuch".into()) };
        let mut a = json!({"target": "OK"});
        assert!(one.check("tap", &mut a).is_ok());
        assert_eq!(a["phone"], "device-a64-nosuch");
        assert!(one.check("phone_take", &mut json!({})).is_err());
        assert!(one.check("tap", &mut json!({"phone": "someone-else"})).is_err());
    }
}
