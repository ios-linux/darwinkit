//! What an MCP session may do. Full (the owner, a full agent link): everything, as the user. Devices (a devices-only
//! agent link, or an OAuth client given scope mcp:devices): the tools that drive devices and apps, not the ones that
//! reach the machine itself (builds, lldb, sharing, the host's settings and files); a path argument only inside the
//! MCP upload and output folders (what file_upload_url and the capture tools use); download links only for files
//! there or in a device's own folder; and, for a link limited to a device, that device only (and its paired watch).
use super::super::server::Grant;
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Debug, PartialEq)]
pub enum Scope {
    Full,
    Devices { phone: Option<String>, session: String },
}

/// The tools a devices-only session may use. Not: debug_* (lldb runs commands on this machine), dev_* (builds here),
/// share_* (the server, its tokens), sim_add_device / sim_delete / sim_clone / sim_erase / runtime_delete /
/// sim_upgrade (the machine's devices and runtimes), feature_set / features_preset / sim_gpu / sim_translator /
/// sim_limits / sim_fidelity / sim_logverbose / sim_pair* (a device's setup for everyone), sim_install_app_data and
/// sim_diagnose / sim_capture (files of this machine), host_check.
#[rustfmt::skip]
const DEVICE_TOOLS: &[&str] = &[
    "phones_list", "sim_status", "sim_devices", "features_list", "feature_get", "aot_status", "pool_status", "phone_take", "phone_park", "phone_release",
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
    ("xctest_run", &["app", "test_bundle", "xctestrun", "products", "ui_test_runner", "result_bundle", "baselines_project"]),
];

/// Tools that act on more than one device or the pool: a link limited to a device may not use them
const MANY_DEVICES: &[&str] = &["phone_take", "phone_release", "pool_status"];

fn sanitize_session_id(session: &str) -> String {
    let clean: String = session
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(64)
        .collect();
    if clean.is_empty() {
        super::super::random_token()
    } else {
        clean
    }
}

fn ensure_dir_0700(d: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d)?;
    std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700))
}

/// Per-session isolated upload folder (`<scratch>/mcp-upload/<session>`).
pub fn session_upload_dir(session: &str) -> PathBuf {
    let root = crate::aot::scratch().join("mcp-upload");
    let _ = ensure_dir_0700(&root);
    let d = root.join(sanitize_session_id(session));
    let _ = ensure_dir_0700(&d);
    d
}

/// Per-session isolated output folder (`<scratch>/mcp-out/<session>`).
pub fn session_out_dir(session: &str) -> PathBuf {
    let root = crate::aot::scratch().join("mcp-out");
    let _ = ensure_dir_0700(&root);
    let d = root.join(sanitize_session_id(session));
    let _ = ensure_dir_0700(&d);
    d
}

/// Removes a session's isolated upload and output folders when the session ends.
pub fn cleanup_session_dirs(session: &str) {
    let id = sanitize_session_id(session);
    for sub in ["mcp-upload", "mcp-out"] {
        let _ = std::fs::remove_dir_all(crate::aot::scratch().join(sub).join(&id));
    }
}

fn session_dirs(session: &str) -> Vec<PathBuf> {
    [session_out_dir(session), session_upload_dir(session)]
        .into_iter()
        .filter_map(|d| d.canonicalize().ok())
        .collect()
}

impl Scope {
    pub fn of_session(g: &Grant, session: &str) -> Scope {
        match g.agent {
            Some(super::super::AgentKind::Devices) => Scope::Devices {
                phone: g.phone.clone(),
                session: sanitize_session_id(session),
            },
            _ => Scope::Full,
        }
    }

    pub fn of(g: &Grant) -> Scope {
        Self::of_session(g, &super::super::random_token())
    }

    pub fn describe(&self) -> String {
        match self {
            Scope::Full => "full".into(),
            Scope::Devices { phone: None, .. } => "devices".into(),
            Scope::Devices { phone: Some(p), .. } => format!("device {}", crate::instance::find(p).map(|i| i.name).unwrap_or_else(|| p.clone())),
        }
    }

    /// May this call run (its arguments adjusted: a link limited to a device names it when the call doesn't)
    pub fn check(&self, tool: &str, args: &mut Value) -> Result<(), String> {
        let Scope::Devices { phone, session } = self else { return Ok(()) };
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
        let dirs = session_dirs(session);
        let upload_dir = session_upload_dir(session);
        // Translate any Windows host paths (C:\..., \\?\..., \\wsl$\...) BEFORE SEC-9 session containment
        // checks so translated paths remain strictly confined inside this session's isolated sandbox dirs.
        crate::mcp_path::proxy_tool_args(tool, args).map_err(|e| format!("{tool}: {e}"))?;
        check_tool_args(&dirs, &upload_dir, tool, args)?;
        if tool == "batch" {
            if args.get("steps").is_some_and(|v| !v.is_null() && !v.is_array()) {
                return Err("batch steps: must be an array".into());
            }
            let batch_default = phone.as_deref().map(|p| args["phone"].as_str().unwrap_or(p).to_string());
            for st in args["steps"].as_array_mut().into_iter().flatten() {
                let t = st["tool"].as_str().unwrap_or("").to_string();
                if !DEVICE_TOOLS.contains(&t.as_str()) || t == "batch" {
                    return Err(format!("batch step {t}: not for this link"));
                }
                if let Some(p) = phone {
                    if MANY_DEVICES.contains(&t.as_str()) {
                        return Err(format!("batch step {t}: this link is for one device"));
                    }
                    let def = batch_default.as_deref().unwrap_or(p);
                    check_phone_with_default(p, def, st)?;
                }
                check_tool_args(&dirs, &upload_dir, &t, st)?;
            }
        }
        Ok(())
    }

    /// The list a session sees: only its tools (and only the device-scoped schema options)
    pub fn list(&self, tools: &mut Vec<Value>) {
        tools.push(super::files::upload_tool());
        for t in tools.iter_mut().filter(|t| super::files::OUT_TOOLS.iter().any(|(n, _)| t["name"] == *n)) {
            if let Some(r) = t["inputSchema"]["required"].as_array_mut() {
                r.retain(|x| x != "path");
            }
            let d = t["description"].as_str().unwrap_or("").to_string();
            t["description"] = json!(format!("{d} path is optional here: without it the file goes to the x86Sim machine's scratch folder; the answer has a download link."));
        }
        let Scope::Devices { phone, .. } = self else { return };
        tools.retain(|t| t["name"].as_str().is_some_and(|n| DEVICE_TOOLS.contains(&n) && !(phone.is_some() && MANY_DEVICES.contains(&n))));
        for t in tools.iter_mut() {
            match t["name"].as_str() {
                Some("app_install") => {
                    t["description"] = json!("Install an app on the device from an archive uploaded to this session via file_upload_url (.app, .ipa, .xcarchive, .zip, .tar.gz, .tgz, or .tar). Remote URLs are disabled for devices-only links.");
                    if let Some(p) = t["inputSchema"]["properties"]["path"].as_object_mut() {
                        p.insert("description".into(), json!("path returned by file_upload_url for an uploaded .app, .ipa, .xcarchive, .zip, or .tar(.gz) archive (remote URLs are not allowed for devices-only links)"));
                    }
                }
                Some("sim_pasteboard") => {
                    if let Some(en) = t["inputSchema"]["properties"]["action"]["enum"].as_array_mut() {
                        en.retain(|v| matches!(v.as_str(), Some("get" | "set")));
                    }
                }
                Some("xctest_run") => {
                    if let Some(props) = t["inputSchema"]["properties"].as_object_mut() {
                        props.remove("spm");
                    }
                }
                _ => {}
            }
        }
    }

    /// Validates that a `resources/read` URI (`darwinkit://device/{name}/{ax|logs|screenshot|metrics}`)
    /// is permitted for this session's scope (enforcing single-device isolation + paired watch partner).
    pub fn check_resource_uri(&self, uri: &str) -> Result<(), String> {
        let name = parse_device_resource_name(uri)?;
        let Scope::Devices { phone, .. } = self else { return Ok(()) };
        if let Some(allowed) = phone {
            if !device_name_allowed(allowed, &name) {
                return Err(format!("resource {uri:?}: this link is for another device"));
            }
        }
        Ok(())
    }

    /// Filters a `resources/list` response array so a device-scoped session ONLY sees resources
    /// belonging to its allowed device (and paired watch partner).
    pub fn filter_resources(&self, resources: &mut Vec<Value>) {
        let Scope::Devices { .. } = self else { return };
        resources.retain(|r| {
            r["uri"]
                .as_str()
                .is_some_and(|uri| self.check_resource_uri(uri).is_ok())
        });
    }

    /// May a file named in an answer be offered for download
    pub fn may_download(&self, p: &Path) -> bool {
        match self {
            Scope::Full => true,
            Scope::Devices { phone, session } => {
                let Ok(c) = p.canonicalize() else { return false };
                let dirs = session_dirs(session);
                if under_dirs(&dirs, &c) {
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

/// Canonical device MCP resource URI prefix (`darwinkit://device/{name}/{kind}`).
const DEVICE_RESOURCE_URI_PREFIX: &str = "darwinkit://device/";

/// Parses and validates a `darwinkit://device/{name}/{ax|logs|screenshot|metrics}` URI, returning
/// the percent-decoded device name. Rejects traversal, invalid escapes, control bytes, and unknown kinds.
pub fn parse_device_resource_name(uri: &str) -> Result<String, String> {
    let rest = uri
        .strip_prefix(DEVICE_RESOURCE_URI_PREFIX)
        .ok_or_else(|| format!("unsupported resource URI {uri:?}"))?;
    let (path_part, _) = rest.split_once('?').unwrap_or((rest, ""));
    let mut segs = path_part.split('/');
    let raw_name = segs.next().unwrap_or("");
    let raw_kind = segs.next().unwrap_or("");
    if segs.next().is_some() || raw_name.is_empty() || raw_kind.is_empty() {
        return Err(format!("malformed resource URI {uri:?}"));
    }
    if !matches!(raw_kind, "ax" | "logs" | "screenshot" | "metrics") {
        return Err(format!("unknown resource kind {raw_kind:?} in {uri:?}"));
    }
    let bytes = raw_name.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(format!("truncated percent-escape in {uri:?}"));
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3])
                .map_err(|_| format!("invalid percent-escape in {uri:?}"))?;
            let val = u8::from_str_radix(hex, 16)
                .map_err(|_| format!("invalid percent-escape %{hex} in {uri:?}"))?;
            out.push(val);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let decoded = String::from_utf8(out).map_err(|_| format!("non-UTF-8 device name in {uri:?}"))?;
    if decoded.is_empty()
        || decoded == "."
        || decoded == ".."
        || decoded.contains('/')
        || decoded.contains('\\')
        || decoded.contains('\0')
        || decoded.chars().any(char::is_control)
    {
        return Err(format!("unsafe device name in resource URI {uri:?}"));
    }
    Ok(decoded)
}

fn device_name_allowed(allowed: &str, requested: &str) -> bool {
    if requested == allowed {
        return true;
    }
    let id = crate::instance::find(requested).map(|i| i.id);
    if id.as_deref() == Some(allowed) {
        return true;
    }
    if let Some(peer) = partner(allowed) {
        if requested == peer || id.as_deref() == Some(peer.as_str()) {
            return true;
        }
    }
    false
}

/// The device's pair partner (a link for an iPhone drives its paired watch too): instance id to instance id
fn partner(id: &str) -> Option<String> {
    let all = crate::instance::list();
    let udid = all.iter().find(|i| i.id == id)?.udid.clone();
    let other = crate::pairs::list().into_iter().find_map(|p| p.peer_of(&udid).map(String::from))?;
    all.into_iter().find(|i| i.udid == other).map(|i| i.id)
}

fn check_phone(allowed: &str, args: &mut Value) -> Result<(), String> {
    check_phone_with_default(allowed, allowed, args)
}

fn check_phone_with_default(allowed: &str, default_target: &str, args: &mut Value) -> Result<(), String> {
    let mut target: Option<String> = None;
    for k in ["phone", "device"] {
        let Some(v) = args.get(k) else { continue };
        if v.is_null() {
            continue;
        }
        let Some(n) = v.as_str() else {
            return Err(format!("{k}: must be a string"));
        };
        let resolved = if n == allowed {
            allowed.to_string()
        } else {
            let id = crate::instance::find(n).map(|i| i.id);
            if id.as_deref() == Some(allowed) {
                allowed.to_string()
            } else if let Some(peer) = id.filter(|i| partner(allowed).as_deref() == Some(i.as_str())) {
                peer
            } else {
                return Err(format!("{n}: this link is for another device"));
            }
        };
        if let Some(prev) = &target {
            if prev != &resolved {
                return Err("phone and device must name the same device".into());
            }
        } else {
            target = Some(resolved);
        }
    }
    let Some(obj) = args.as_object_mut() else {
        return Err("arguments must be a JSON object".into());
    };
    obj.remove("device");
    obj.insert("phone".into(), json!(target.unwrap_or_else(|| default_target.to_string())));
    Ok(())
}

fn under_dirs(dirs: &[PathBuf], c: &Path) -> bool {
    dirs.iter().any(|d| c.starts_with(d) && c != d)
}

/// A path argument: its file (or, for one to be written, its nearest existing ancestor) is strictly inside this
/// session's isolated MCP folders, through no symlink out of them (and never a dangling symlink).
fn path_ok_in(dirs: &[PathBuf], raw: &str) -> bool {
    if raw.is_empty() || raw.contains('\0') {
        return false;
    }
    let p = Path::new(raw);
    if !p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
        return false;
    }
    if let Ok(m) = std::fs::symlink_metadata(p) {
        // Existing entry (including symlink): canonicalize MUST succeed (rejects dangling symlinks)
        // and resolve strictly inside this session's dirs.
        let _ = m;
        return p.canonicalize().is_ok_and(|c| under_dirs(dirs, &c));
    }
    // Non-existent output target: walk up to nearest existing ancestor and verify it stays inside dirs.
    let mut cur = p.parent();
    while let Some(d) = cur {
        if std::fs::symlink_metadata(d).is_ok() {
            return d.canonicalize().is_ok_and(|c| dirs.iter().any(|m| c.starts_with(m)));
        }
        cur = d.parent();
    }
    false
}

/// Recursively verifies that no symbolic link under `root` resolves outside `dirs`.
fn check_tree_symlinks(dirs: &[PathBuf], root: &Path, depth: usize) -> Result<(), String> {
    if depth > 64 {
        return Err(format!("{}: directory nesting too deep", root.display()));
    }
    let Ok(m) = std::fs::symlink_metadata(root) else { return Ok(()) };
    if m.file_type().is_symlink() {
        let ok = root.canonicalize().is_ok_and(|c| under_dirs(dirs, &c));
        if !ok {
            return Err(format!("{}: symbolic link escapes session sandbox", root.display()));
        }
        return Ok(());
    }
    if m.file_type().is_dir() {
        for e in std::fs::read_dir(root).map_err(|e| format!("{}: {e}", root.display()))?.flatten() {
            check_tree_symlinks(dirs, &e.path(), depth + 1)?;
        }
    }
    Ok(())
}

fn validate_xctestrun_path(
    label: &str,
    raw: &str,
    effective_root: &Path,
    host_dir: Option<&Path>,
    canon_upload: &Path,
    allow_platforms_xctest: bool,
) -> Result<Option<PathBuf>, String> {
    if raw.is_empty() || raw.contains('\0') || raw.chars().any(char::is_control) {
        return Err(format!("xctest_run: invalid {label} path {raw:?}"));
    }
    if raw.contains("/Volumes/SystemRoot") {
        return Err(format!("xctest_run: {label} may not reference /Volumes/SystemRoot"));
    }
    if let Some(rest) = raw.strip_prefix("__PLATFORMS__/") {
        if !allow_platforms_xctest
            || Path::new(rest).components().any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
            || !(rest.ends_with("/xctest") || rest.contains("/Agents/"))
        {
            return Err(format!("xctest_run: disallowed __PLATFORMS__ path in {label}: {raw:?}"));
        }
        return Ok(None);
    }
    let candidate = if let Some(rest) = raw.strip_prefix("__TESTHOST__/") {
        let Some(hd) = host_dir else {
            return Err(format!("xctest_run: {label} uses __TESTHOST__ without a valid TestHostPath"));
        };
        if Path::new(rest).components().any(|c| !matches!(c, Component::Normal(_) | Component::CurDir)) {
            return Err(format!("xctest_run: traversal in {label}: {raw:?}"));
        }
        hd.join(rest)
    } else if raw == "__TESTHOST__" {
        let Some(hd) = host_dir else {
            return Err(format!("xctest_run: {label} uses __TESTHOST__ without a valid TestHostPath"));
        };
        hd.to_path_buf()
    } else if let Some(rest) = raw.strip_prefix("__TESTROOT__/") {
        if Path::new(rest).components().any(|c| !matches!(c, Component::Normal(_) | Component::CurDir)) {
            return Err(format!("xctest_run: traversal in {label}: {raw:?}"));
        }
        effective_root.join(rest)
    } else if raw == "__TESTROOT__" {
        effective_root.to_path_buf()
    } else {
        if raw.contains("__TESTROOT__") || raw.contains("__TESTHOST__") || raw.contains("__PLATFORMS__") {
            return Err(format!("xctest_run: malformed placeholder in {label}: {raw:?}"));
        }
        let p = Path::new(raw);
        if !p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(format!("xctest_run: {label} must resolve inside this session's upload folder ({raw:?})"));
        }
        p.to_path_buf()
    };

    let allowed = [canon_upload.to_path_buf()];
    let cand_str = candidate.to_str().ok_or_else(|| format!("xctest_run: non-UTF-8 {label} path"))?;
    if !path_ok_in(&allowed, cand_str) {
        return Err(format!("xctest_run: {label} ({raw:?}) escapes this session's upload folder"));
    }
    check_tree_symlinks(&allowed, &candidate, 0)?;
    Ok(Some(candidate))
}

fn validate_xctestrun_env_dict(
    dict_name: &str,
    dict: &plist::Dictionary,
    effective_root: &Path,
    host_dir: Option<&Path>,
    canon_upload: &Path,
) -> Result<(), String> {
    for (k, v) in dict {
        let ku = k.to_ascii_uppercase();
        if ku.starts_with("X86SIM_") || ku.starts_with("LD_") || ku.starts_with("SIMCTL_") {
            return Err(format!("xctest_run: {dict_name} key {k:?} is not allowed in devices-only scope"));
        }
        let val = match v {
            plist::Value::String(s) => s.as_str(),
            plist::Value::Boolean(_) | plist::Value::Integer(_) | plist::Value::Real(_) => continue,
            _ => return Err(format!("xctest_run: unsupported value type for {dict_name}.{k}")),
        };
        if val.contains('\0') || val.contains("/Volumes/SystemRoot") {
            return Err(format!("xctest_run: disallowed value in {dict_name}.{k}"));
        }
        if ku.starts_with("DYLD_") {
            for seg in val.split(':').filter(|s| !s.is_empty()) {
                if seg.starts_with("__TESTROOT__") || seg.starts_with("__TESTHOST__") {
                    validate_xctestrun_path(&format!("{dict_name}.{k}"), seg, effective_root, host_dir, canon_upload, false)?;
                } else if let Some(rest) = seg.strip_prefix("__PLATFORMS__/") {
                    if Path::new(rest).components().any(|c| !matches!(c, Component::Normal(_) | Component::CurDir)) {
                        return Err(format!("xctest_run: traversal in {dict_name}.{k}: {seg:?}"));
                    }
                } else if seg.starts_with("/System/") || seg.starts_with("/usr/lib/") || seg.starts_with("/Developer/") {
                    if Path::new(seg).components().any(|c| matches!(c, Component::ParentDir)) {
                        return Err(format!("xctest_run: traversal in {dict_name}.{k}: {seg:?}"));
                    }
                } else {
                    return Err(format!("xctest_run: host path {seg:?} in {dict_name}.{k} is not allowed in devices-only scope"));
                }
            }
        } else if (val.contains("__TESTROOT__") || val.contains("__TESTHOST__") || val.contains("__PLATFORMS__"))
            && val.contains("..")
        {
            return Err(format!("xctest_run: path traversal in {dict_name}.{k}"));
        }
    }
    Ok(())
}

/// Validates an uploaded `.xctestrun` plist (FormatVersion 1 or 2) so every host path and environment variable stays
/// strictly inside this session's isolated upload directory.
fn validate_xctestrun_plist(plist_path: &Path, products: Option<&str>, upload_dir: &Path) -> Result<(), String> {
    let canon_upload = upload_dir
        .canonicalize()
        .map_err(|e| format!("xctest_run: session upload dir unavailable: {e}"))?;
    let canon_plist = plist_path
        .canonicalize()
        .map_err(|e| format!("xctest_run: cannot open {}: {e}", plist_path.display()))?;
    if !canon_plist.starts_with(&canon_upload) || canon_plist == canon_upload {
        return Err(format!("xctest_run: {} is outside this session's upload folder", plist_path.display()));
    }
    let effective_root = match products.filter(|s| !s.is_empty()) {
        Some(p) => {
            let c = Path::new(p)
                .canonicalize()
                .map_err(|e| format!("xctest_run: products {p:?}: {e}"))?;
            if !c.starts_with(&canon_upload) || c == canon_upload {
                return Err(format!("xctest_run: products {p:?} escapes this session's upload folder"));
            }
            c
        }
        None => {
            let parent = canon_plist.parent().ok_or_else(|| "xctest_run: invalid plist parent".to_string())?.to_path_buf();
            if !parent.starts_with(&canon_upload) {
                return Err("xctest_run: plist parent escapes this session's upload folder".into());
            }
            parent
        }
    };
    let val = plist::Value::from_file(&canon_plist)
        .map_err(|e| format!("xctest_run: invalid .xctestrun plist: {e}"))?;
    let Some(root_dict) = val.as_dictionary() else {
        return Err("xctest_run: .xctestrun root must be a dictionary".into());
    };
    let meta = root_dict.get("__xctestrun_metadata__").and_then(plist::Value::as_dictionary);
    if let Some(src_root) = meta.and_then(|m| m.get("SweetPadSourceRoot")).and_then(plist::Value::as_string).filter(|s| !s.is_empty()) {
        validate_xctestrun_path("SweetPadSourceRoot", src_root, &effective_root, None, &canon_upload, false)?;
    }
    for infos in [
        root_dict.get("CodeCoverageBuildableInfos"),
        meta.and_then(|m| m.get("CodeCoverageBuildableInfos")),
    ]
    .into_iter()
    .flatten()
    {
        for info in infos.as_array().into_iter().flatten().filter_map(plist::Value::as_dictionary) {
            if let Some(pre) = info.get("SourceFilesCommonPathPrefix").and_then(plist::Value::as_string).filter(|s| !s.is_empty()) {
                validate_xctestrun_path("SourceFilesCommonPathPrefix", pre, &effective_root, None, &canon_upload, false)?;
            }
            for f in info.get("SourceFiles").and_then(plist::Value::as_array).into_iter().flatten().filter_map(plist::Value::as_string) {
                if f.starts_with('/') || f.contains("..") || f.contains("/Volumes/SystemRoot") {
                    validate_xctestrun_path("SourceFiles", f, &effective_root, None, &canon_upload, false)?;
                }
            }
        }
    }

    let v2 = meta
        .and_then(|m| m.get("FormatVersion"))
        .and_then(plist::Value::as_signed_integer)
        .unwrap_or(1)
        >= 2
        || root_dict.contains_key("TestConfigurations");
    let mut targets: Vec<&plist::Dictionary> = vec![];
    if v2 {
        for c in root_dict.get("TestConfigurations").and_then(plist::Value::as_array).into_iter().flatten().filter_map(plist::Value::as_dictionary) {
            for t in c.get("TestTargets").and_then(plist::Value::as_array).into_iter().flatten().filter_map(plist::Value::as_dictionary) {
                targets.push(t);
            }
        }
    } else {
        for (_, v) in root_dict.iter().filter(|(k, _)| !k.starts_with("__")) {
            if let Some(t) = v.as_dictionary() {
                targets.push(t);
            }
        }
    }
    if targets.is_empty() {
        return Err("xctest_run: .xctestrun contains no test targets".into());
    }
    for t in targets {
        let host_dir = match t.get("TestHostPath").and_then(plist::Value::as_string).filter(|s| !s.is_empty()) {
            Some(h) => validate_xctestrun_path("TestHostPath", h, &effective_root, None, &canon_upload, true)?,
            None => None,
        };
        if let Some(app) = t.get("UITargetAppPath").and_then(plist::Value::as_string).filter(|s| !s.is_empty()) {
            validate_xctestrun_path("UITargetAppPath", app, &effective_root, host_dir.as_deref(), &canon_upload, false)?;
        }
        if let Some(bundle) = t.get("TestBundlePath").and_then(plist::Value::as_string).filter(|s| !s.is_empty()) {
            validate_xctestrun_path("TestBundlePath", bundle, &effective_root, host_dir.as_deref(), &canon_upload, false)?;
        }
        for dep in t.get("DependentProductPaths").and_then(plist::Value::as_array).into_iter().flatten().filter_map(plist::Value::as_string) {
            validate_xctestrun_path("DependentProductPaths", dep, &effective_root, host_dir.as_deref(), &canon_upload, false)?;
        }
        for key in ["EnvironmentVariables", "TestingEnvironmentVariables", "UITargetAppEnvironmentVariables"] {
            if let Some(env_dict) = t.get(key).and_then(plist::Value::as_dictionary) {
                validate_xctestrun_env_dict(key, env_dict, &effective_root, host_dir.as_deref(), &canon_upload)?;
            }
        }
    }
    Ok(())
}

fn check_tool_args(dirs: &[PathBuf], upload_dir: &Path, tool: &str, args: &Value) -> Result<(), String> {
    if tool == "xctest_run" {
        if args.get("spm").is_some_and(|v| !v.is_null() && v.as_str() != Some("")) {
            return Err("xctest_run spm: SwiftPM host compilation is blocked for devices-only links".into());
        }
        if args["record_baselines"].as_bool() == Some(true)
            && !args["baselines_project"].as_str().is_some_and(|s| !s.is_empty())
        {
            return Err("xctest_run record_baselines: requires baselines_project inside this session's folders".into());
        }
    }
    if tool == "sim_pasteboard" {
        let act = args["action"].as_str().unwrap_or("");
        if !matches!(act, "get" | "set") {
            return Err(format!("sim_pasteboard action={act:?}: a devices-only link may only get or set the device pasteboard (host clipboard access is blocked)"));
        }
    }
    check_paths_in(dirs, tool, args)?;
    if tool == "xctest_run" {
        if let Some(x) = args["xctestrun"].as_str().filter(|s| !s.is_empty()) {
            validate_xctestrun_plist(Path::new(x), args["products"].as_str(), upload_dir)?;
        }
    }
    Ok(())
}

fn check_paths_in(dirs: &[PathBuf], tool: &str, args: &Value) -> Result<(), String> {
    let Some((_, keys)) = PATH_ARGS.iter().find(|(t, _)| *t == tool) else { return Ok(()) };
    for k in *keys {
        let val = &args[*k];
        if val.is_null() {
            continue;
        }
        let vals: Vec<&str> = match val {
            Value::String(s) => vec![s.as_str()],
            Value::Array(a) => {
                let mut out = Vec::with_capacity(a.len());
                for item in a {
                    let Some(s) = item.as_str() else {
                        return Err(format!("{tool} {k}: path arguments must be strings"));
                    };
                    out.push(s);
                }
                out
            }
            _ => return Err(format!("{tool} {k}: path argument must be a string")),
        };
        for v in vals {
            if tool == "app_install" && v.contains("://") {
                return Err(format!(
                    "app_install path={v:?}: remote URLs are blocked for devices-only links; upload the app archive via file_upload_url first"
                ));
            }
            if !path_ok_in(dirs, v) {
                return Err(format!("{tool} {k}={v:?}: a devices-only link reaches only the files it uploaded (file_upload_url) or a tool wrote for it"));
            }
            if matches!(tool, "sim_documents" | "sim_addmedia" | "xctest_run") {
                check_tree_symlinks(dirs, Path::new(v), 0)?;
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
        let sid = format!("test-scope-{}", std::process::id());
        let s = Scope::Devices { phone: None, session: sid.clone() };
        assert!(s.check("tap", &mut json!({"target": "OK"})).is_ok());
        assert!(s.check("phone_park", &mut json!({"phone": "x"})).is_ok());
        assert!(s.check("debug_command", &mut json!({"command": "platform shell id"})).is_err());
        assert!(s.check("dev_build", &mut json!({})).is_err());
        assert!(s.check("share_status", &mut json!({})).is_err());
        assert!(s.check("app_install", &mut json!({"path": "/etc/passwd"})).is_err());
        assert!(s.check("app_install", &mut json!({"path": "https://93.184.215.14/a.ipa"})).is_err());
        assert!(s.check("sim_addmedia", &mut json!({"paths": ["/home/x/../../etc/shadow"]})).is_err());
        assert!(s.check("batch", &mut json!({"steps": [{"tool": "tap", "target": "x"}, {"tool": "debug_start", "app": "a"}]})).is_err());

        // Non-string path arguments must fail closed rather than slipping through to JSON string coercion
        assert!(s.check("app_install", &mut json!({"path": 123})).is_err());
        assert!(s.check("screenshot", &mut json!({"path": 123})).is_err());
        assert!(s.check("screenshot", &mut json!({"path": true})).is_err());
        assert!(s.check("sim_documents", &mut json!({"paths": [123]})).is_err());
        assert!(s.check("sim_addmedia", &mut json!({"paths": [123]})).is_err());
        assert!(s.check("batch", &mut json!({"steps": [{"tool": "app_install", "path": 123}]})).is_err());

        let up = session_upload_dir(&sid).join("t-scope").join("a.png");
        std::fs::create_dir_all(up.parent().unwrap()).unwrap();
        std::fs::write(&up, b"x").unwrap();
        assert!(s.check("sim_addmedia", &mut json!({"paths": [up.to_string_lossy()]})).is_ok());
        assert!(s.check("sim_addmedia", &mut json!({"paths": [up.to_string_lossy(), 42]})).is_err());

        // Cross-session isolation: another session MUST NOT access or download this session's uploads
        let other = Scope::Devices { phone: None, session: format!("other-scope-{}", std::process::id()) };
        assert!(other.check("sim_addmedia", &mut json!({"paths": [up.to_string_lossy()]})).is_err());
        assert!(!other.may_download(&up));
        assert!(s.may_download(&up));

        cleanup_session_dirs(&sid);
        cleanup_session_dirs(&format!("other-scope-{}", std::process::id()));

        assert!(Scope::Full.check("debug_command", &mut json!({})).is_ok());
        assert!(Scope::Full.check("app_install", &mut json!({"path": "https://example.com/a.ipa"})).is_ok());
        let one = Scope::Devices { phone: Some("device-a64-nosuch".into()), session: format!("one-{}", std::process::id()) };
        let mut a = json!({"target": "OK"});
        assert!(one.check("tap", &mut a).is_ok());
        assert_eq!(a["phone"], "device-a64-nosuch");
        assert!(one.check("phone_take", &mut json!({})).is_err());
        assert!(one.check("tap", &mut json!({"phone": "someone-else"})).is_err());
        assert!(one.check("tap", &mut json!({"phone": 123})).is_err());
        // MANY_DEVICES tools are also rejected inside batch steps for a single-device link
        assert!(one.check("batch", &mut json!({"steps": [{"tool": "pool_status"}]})).is_err());
        assert!(one.check("batch", &mut json!({"steps": [{"tool": "phone_take"}]})).is_err());
        assert!(one.check("batch", &mut json!({"steps": [{"tool": "phone_release", "phone": "device-a64-nosuch"}]})).is_err());
        // Regression: {"phone": null, "device": "<allowed>"} must never leave phone=null or unpinned batch steps
        let mut batch_args = json!({
            "phone": null,
            "device": "device-a64-nosuch",
            "steps": [
                {"tool": "screenshot"},
                {"tool": "tap", "phone": null, "device": "device-a64-nosuch", "target": "OK"}
            ]
        });
        assert!(one.check("batch", &mut batch_args).is_ok());
        assert_eq!(batch_args["phone"], "device-a64-nosuch");
        assert!(batch_args.get("device").is_none());
        assert_eq!(batch_args["steps"][0]["phone"], "device-a64-nosuch");
        assert!(batch_args["steps"][0].get("device").is_none());
        assert_eq!(batch_args["steps"][1]["phone"], "device-a64-nosuch");
        assert!(batch_args["steps"][1].get("device").is_none());
        assert!(one.check("batch", &mut json!({"phone": null, "device": "someone-else", "steps": [{"tool": "screenshot"}]})).is_err());
        assert!(one.check("batch", &mut json!({"steps": [{"tool": "screenshot", "phone": null, "device": "someone-else"}]})).is_err());
        cleanup_session_dirs(&format!("one-{}", std::process::id()));
    }

    #[test]
    fn devices_scope_blocks_spm_products_ui_runner_and_xctestrun_escapes() {
        let sid = format!("test-xctest-{}", std::process::id());
        let s = Scope::Devices { phone: None, session: sid.clone() };
        let up = session_upload_dir(&sid).join("run1");
        std::fs::create_dir_all(&up).unwrap();

        // spm compilation blocked even inside session upload dir, both directly and inside batch
        assert!(s.check("xctest_run", &mut json!({"spm": up.to_string_lossy()})).is_err());
        assert!(s.check("xctest_run", &mut json!({"spm": "/etc"})).is_err());
        assert!(s.check("batch", &mut json!({"steps": [{"tool": "xctest_run", "spm": up.to_string_lossy()}]})).is_err());

        // products and ui_test_runner outside session dir are blocked
        assert!(s.check("xctest_run", &mut json!({"products": "/tmp"})).is_err());
        assert!(s.check("xctest_run", &mut json!({"ui_test_runner": "/etc/passwd"})).is_err());

        // Valid .xctestrun inside session upload dir succeeds
        let app = up.join("App.app");
        let bundle = app.join("PlugIns/AppTests.xctest");
        std::fs::create_dir_all(&bundle).unwrap();
        let good_plist = up.join("good.xctestrun");
        std::fs::write(
            &good_plist,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>AppTests</key><dict>
    <key>TestHostPath</key><string>__TESTROOT__/App.app</string>
    <key>TestBundlePath</key><string>__TESTHOST__/PlugIns/AppTests.xctest</string>
    <key>TestingEnvironmentVariables</key><dict>
      <key>DYLD_FRAMEWORK_PATH</key><string>__TESTROOT__:/System/Library/Frameworks</string>
    </dict>
  </dict>
</dict></plist>"#,
        )
        .unwrap();
        assert!(s.check("xctest_run", &mut json!({"xctestrun": good_plist.to_string_lossy()})).is_ok());

        // Malicious .xctestrun referencing host paths, traversal, DYLD_INSERT_LIBRARIES, or X86SIM_* is rejected
        for (idx, body) in [
            r#"<key>TestHostPath</key><string>/etc/passwd</string>"#,
            r#"<key>TestHostPath</key><string>__TESTROOT__/../../../etc/passwd</string>"#,
            r#"<key>UITargetAppPath</key><string>/home/victim/Secret.app</string>"#,
            r#"<key>TestBundlePath</key><string>__TESTROOT__/../escape.xctest</string>"#,
            r#"<key>DependentProductPaths</key><array><string>/etc/shadow</string></array>"#,
            r#"<key>TestingEnvironmentVariables</key><dict><key>DYLD_INSERT_LIBRARIES</key><string>/tmp/evil.dylib</string></dict>"#,
            r#"<key>EnvironmentVariables</key><dict><key>X86SIM_DEVICE</key><string>/etc</string></dict>"#,
            r#"<key>EnvironmentVariables</key><dict><key>FOO</key><string>/Volumes/SystemRoot/etc/passwd</string></dict>"#,
        ]
        .iter()
        .enumerate()
        {
            let bad = up.join(format!("bad-{idx}.xctestrun"));
            std::fs::write(
                &bad,
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>T</key><dict>{body}</dict></dict></plist>"#
                ),
            )
            .unwrap();
            let err = s.check("xctest_run", &mut json!({"xctestrun": bad.to_string_lossy()})).unwrap_err();
            assert!(!err.contains("invalid .xctestrun plist"), "case {idx} failed XML parse instead of sandbox check: {err}");
        }

        // Symlink inside upload dir pointing outside is rejected inside .xctestrun
        let link_app = up.join("Link.app");
        std::os::unix::fs::symlink("/etc", &link_app).unwrap();
        let sym_plist = up.join("sym.xctestrun");
        std::fs::write(
            &sym_plist,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>T</key><dict><key>TestHostPath</key><string>__TESTROOT__/Link.app</string></dict></dict></plist>"#,
        )
        .unwrap();
        let err = s.check("xctest_run", &mut json!({"xctestrun": sym_plist.to_string_lossy()})).unwrap_err();
        assert!(!err.contains("invalid .xctestrun plist"), "symlink case failed XML parse instead of sandbox check: {err}");

        cleanup_session_dirs(&sid);
    }

    #[test]
    fn devices_scope_blocks_host_pasteboard_and_remote_app_install_urls() {
        let sid = format!("test-ssrf-{}", std::process::id());
        let s = Scope::Devices { phone: None, session: sid.clone() };

        // sim_pasteboard allows get/set, blocks from_host/to_host directly and in batch
        assert!(s.check("sim_pasteboard", &mut json!({"action": "get"})).is_ok());
        assert!(s.check("sim_pasteboard", &mut json!({"action": "set", "text": "hello"})).is_ok());
        assert!(s.check("sim_pasteboard", &mut json!({"action": "from_host"})).is_err());
        assert!(s.check("sim_pasteboard", &mut json!({"action": "to_host"})).is_err());
        assert!(s.check("batch", &mut json!({"steps": [{"tool": "sim_pasteboard", "action": "from_host"}]})).is_err());

        // app_install blocks ALL remote URLs (public and private/loopback/metadata/redirect/DNS-rebind SSRF)
        // for Scope::Devices, requiring session-uploaded archives via file_upload_url instead.
        for bad in [
            "https://example.com/app.ipa",
            "https://93.184.215.14/app.ipa",
            "http://example.com/redirect-to-imds.ipa",
            "http://169.254.169.254/latest/meta-data/",
            "HTTP://169.254.169.254/latest/meta-data/",
            "http://127.0.0.1:7380/api/urls",
            "http://localhost:7380/api/urls",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://[::1]:7380/",
            "http://[::ffff:169.254.169.254]/",
            "http://10.0.0.1/app.ipa",
            "http://172.16.0.1/app.ipa",
            "http://192.168.1.1/app.ipa",
            "http://0.0.0.0/app.ipa",
            "file:///etc/passwd",
            "gopher://127.0.0.1:7380/_GET",
            "ftp://93.184.215.14/app.ipa",
        ] {
            let err = s.check("app_install", &mut json!({"path": bad})).unwrap_err();
            assert!(err.contains("file_upload_url"), "expected upload guidance for {bad}, got: {err}");
            assert!(s.check("batch", &mut json!({"steps": [{"tool": "app_install", "path": bad}]})).is_err());
        }

        // Uploaded local archive inside this session's mcp-upload/<session> succeeds
        let ipa = session_upload_dir(&sid).join("app1").join("Demo.ipa");
        std::fs::create_dir_all(ipa.parent().unwrap()).unwrap();
        std::fs::write(&ipa, b"PK\x03\x04").unwrap();
        assert!(s.check("app_install", &mut json!({"path": ipa.to_string_lossy()})).is_ok());

        // Windows host path proxy preserves Wave O0 SEC-9 containment: Windows paths escaping session
        // upload dirs, traversal, ADS, and SMB UNC paths are all rejected!
        for win_bad in [
            r"C:\Users\victim\secret.ipa",
            r"\\?\C:\Windows\System32\cmd.exe",
            r"C:\Users\dev\..\..\etc\passwd",
            r"\\wsl$\Ubuntu\etc\passwd",
            r"\\evil\share\a.ipa",
        ] {
            assert!(
                s.check("app_install", &mut json!({"path": win_bad})).is_err(),
                "expected SEC-9 rejection for Windows path {win_bad:?}"
            );
        }
        assert!(s.check("app_install", &mut json!({"path": ipa.to_string_lossy()})).is_ok());

        // Another session's uploaded archive is rejected
        let other = Scope::Devices { phone: None, session: format!("test-ssrf-other-{}", std::process::id()) };
        assert!(other.check("app_install", &mut json!({"path": ipa.to_string_lossy()})).is_err());

        // Schema advertised to devices-only sessions no longer advertises remote URLs on app_install
        let mut tools = vec![json!({
            "name": "app_install",
            "description": "install app or URL",
            "inputSchema": {"type": "object", "properties": {"path": {"type": "string", "description": "or an http(s) URL"}}}
        })];
        s.list(&mut tools);
        let inst = tools.iter().find(|t| t["name"] == "app_install").unwrap();
        assert!(inst["description"].as_str().unwrap().contains("file_upload_url"));
        assert!(inst["inputSchema"]["properties"]["path"]["description"].as_str().unwrap().contains("file_upload_url"));

        cleanup_session_dirs(&sid);
        cleanup_session_dirs(&format!("test-ssrf-other-{}", std::process::id()));
    }

    #[test]
    fn devices_scope_isolates_mcp_resources_read_and_list() {
        let scoped = Scope::Devices {
            phone: Some("device-A".into()),
            session: format!("res-scope-{}", std::process::id()),
        };

        // Allowed device URIs succeed
        assert!(scoped.check_resource_uri("darwinkit://device/device-A/ax").is_ok());
        assert!(scoped.check_resource_uri("darwinkit://device/device-A/screenshot?format=png").is_ok());
        assert!(scoped.check_resource_uri("darwinkit://device/device-A/logs").is_ok());
        assert!(scoped.check_resource_uri("darwinkit://device/device-A/metrics").is_ok());

        // Cross-device access (plain & percent-encoded) and traversal/non-darwinkit URIs are DENIED
        for denied in [
            "darwinkit://device/device-B/screenshot",
            "darwinkit://device/device-B/ax",
            "darwinkit://device/device-B/logs",
            "darwinkit://device/%64evice-B/screenshot",
            "darwinkit://device/../device-B/ax",
            "darwinkit://device/device-A%2F..%2Fdevice-B/ax",
            "file:///etc/passwd",
            "darwinkit://device/device-A/unknown",
        ] {
            assert!(
                scoped.check_resource_uri(denied).is_err(),
                "expected Scope::Devices(device-A) to DENY {denied}"
            );
        }

        // resources/list strips every device-B URI so device-A token never sees device-B
        let mut resources = vec![
            json!({"uri": "darwinkit://device/device-A/ax", "name": "device-A — AX"}),
            json!({"uri": "darwinkit://device/device-B/screenshot", "name": "device-B — Screenshot"}),
            json!({"uri": "darwinkit://device/device-A/metrics", "name": "device-A — Metrics"}),
            json!({"uri": "darwinkit://device/device-B/logs", "name": "device-B — Logs"}),
        ];
        scoped.filter_resources(&mut resources);
        let uris: Vec<&str> = resources.iter().filter_map(|r| r["uri"].as_str()).collect();
        assert_eq!(
            uris,
            vec!["darwinkit://device/device-A/ax", "darwinkit://device/device-A/metrics"]
        );

        // Scope::Full still permits valid darwinkit device URIs for any device
        assert!(Scope::Full.check_resource_uri("darwinkit://device/device-B/screenshot").is_ok());
    }
}
