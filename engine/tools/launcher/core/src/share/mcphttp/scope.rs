//! What an MCP session may do. Full (the owner, a full agent link): everything, as the user. Devices (a devices-only
//! agent link, or an OAuth client given scope mcp:devices): the tools that drive devices and apps, not the ones that
//! reach the machine itself (builds, lldb, sharing, the host's settings and files); a path argument only inside the
//! MCP upload and output folders (what file_upload_url and the capture tools use); download links only for files
//! there or in a device's own folder; and, for a link limited to a device, that device only (and its paired watch).
use super::super::server::Grant;
use serde_json::{json, Value};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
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
        check_tool_args(&dirs, &upload_dir, tool, args)?;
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

/// Returns true if an IP address is loopback, private (RFC1918), link-local (including cloud IMDS 169.254.169.254),
/// unspecified, CGNAT/Tailscale (100.64/10), ULA (fc00::/7), multicast, documentation, or reserved.
fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4),
        IpAddr::V6(v6) => is_blocked_v6(v6),
    }
}

fn is_blocked_v4(v4: Ipv4Addr) -> bool {
    let [a, b, c, _d] = v4.octets();
    v4.is_loopback()                                // 127.0.0.0/8
        || v4.is_private()                          // 10/8, 172.16/12, 192.168/16
        || v4.is_link_local()                       // 169.254.0.0/16 (IMDS)
        || v4.is_unspecified()                      // 0.0.0.0
        || a == 0                                   // 0.0.0.0/8
        || (a == 100 && (b & 0xc0) == 64)           // 100.64.0.0/10 CGNAT / Tailscale
        || v4.is_broadcast()                        // 255.255.255.255
        || v4.is_multicast()                        // 224.0.0.0/4
        || v4.is_documentation()                    // 192.0.2/24, 198.51.100/24, 203.0.113/24
        || (a == 192 && b == 0 && c == 0)           // 192.0.0.0/24
        || (a == 198 && (b == 18 || b == 19))       // 198.18.0.0/15
        || a >= 240                                 // 240.0.0.0/4 reserved
}

fn is_blocked_v6(v6: Ipv6Addr) -> bool {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_blocked_v4(v4);
    }
    let segs = v6.segments();
    // Deprecated IPv4-compatible (::a.b.c.d)
    if segs[0..6] == [0, 0, 0, 0, 0, 0] && !(segs[6] == 0 && (segs[7] == 0 || segs[7] == 1)) {
        let v4 = Ipv4Addr::new((segs[6] >> 8) as u8, segs[6] as u8, (segs[7] >> 8) as u8, segs[7] as u8);
        return is_blocked_v4(v4);
    }
    // NAT64 well-known prefix (64:ff9b::/96)
    if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2..6] == [0, 0, 0, 0] {
        let v4 = Ipv4Addr::new((segs[6] >> 8) as u8, segs[6] as u8, (segs[7] >> 8) as u8, segs[7] as u8);
        return is_blocked_v4(v4);
    }
    v6.is_loopback()                                // ::1
        || v6.is_unspecified()                      // ::
        || v6.is_multicast()                        // ff00::/8
        || (segs[0] & 0xfe00) == 0xfc00             // fc00::/7 ULA
        || (segs[0] & 0xffc0) == 0xfe80             // fe80::/10 link-local
        || (segs[0] & 0xffc0) == 0xfec0             // fec0::/10 deprecated site-local
        || (segs[0] == 0x2001 && segs[1] == 0x0db8) // 2001:db8::/32 documentation
}

fn looks_like_numeric_ipv4(host: &str) -> bool {
    let Some(last) = host.rsplit('.').next().filter(|s| !s.is_empty()) else { return false };
    last.bytes().all(|b| b.is_ascii_digit())
        || last
            .strip_prefix("0x")
            .or_else(|| last.strip_prefix("0X"))
            .is_some_and(|hex| !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn parse_canonical_ipv4(host: &str) -> Option<Ipv4Addr> {
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() != 4 {
        return None;
    }
    for p in &parts {
        if p.is_empty() || (p.len() > 1 && p.starts_with('0')) || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    host.parse::<Ipv4Addr>().ok()
}

/// Validates an `app_install` URL against SSRF (scheme, userinfo, numeric IP encodings, private/loopback/link-local
/// IP ranges, cloud metadata names, and DNS resolution to any blocked IP).
fn validate_url_with_resolver<F>(url: &str, resolve: F) -> Result<(), String>
where
    F: FnOnce(&str, u16) -> Result<Vec<SocketAddr>, String>,
{
    if url.is_empty() || url.len() > 2048 || url.contains('\\') || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!("app_install: invalid URL {url:?}"));
    }
    let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    let (default_port, rest) = if lower.starts_with("https://") {
        (443u16, &url[8..])
    } else if lower.starts_with("http://") {
        (80u16, &url[7..])
    } else {
        return Err(format!("app_install: only http:// and https:// URLs are allowed ({url:?})"));
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(format!("app_install: invalid URL authority in {url:?}"));
    }
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some((inner, tail)) = after_open.split_once(']') else {
            return Err(format!("app_install: invalid IPv6 host in {url:?}"));
        };
        if inner.contains('%') {
            return Err(format!("app_install: IPv6 zone ID not allowed in {url:?}"));
        }
        if !tail.is_empty() {
            let Some(p) = tail.strip_prefix(':') else {
                return Err(format!("app_install: invalid port in {url:?}"));
            };
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) || p.parse::<u16>().ok().filter(|&n| n > 0).is_none() {
                return Err(format!("app_install: invalid port in {url:?}"));
            }
        }
        let Ok(v6) = inner.parse::<Ipv6Addr>() else {
            return Err(format!("app_install: invalid IPv6 address in {url:?}"));
        };
        if is_blocked_v6(v6) {
            return Err(format!("app_install: private/loopback/link-local address {v6} is blocked"));
        }
        return Ok(());
    }
    let (host_raw, port) = match authority.split_once(':') {
        Some((h, p)) => {
            if p.contains(':') || p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("app_install: invalid port in {url:?}"));
            }
            let port = p.parse::<u16>().ok().filter(|&n| n > 0).ok_or_else(|| format!("app_install: invalid port in {url:?}"))?;
            (h, port)
        }
        None => (authority, default_port),
    };
    let host = host_raw.trim_end_matches('.');
    if host.is_empty() || host.starts_with('.') || host.contains("..") {
        return Err(format!("app_install: invalid host in {url:?}"));
    }
    let host_lc = host.to_ascii_lowercase();
    if host_lc == "localhost"
        || host_lc.ends_with(".localhost")
        || host_lc == "metadata.google.internal"
        || host_lc == "metadata.goog"
        || host_lc == "metadata"
        || host_lc == "instance-data"
    {
        return Err(format!("app_install: host {host:?} is blocked"));
    }
    if looks_like_numeric_ipv4(host) {
        let Some(v4) = parse_canonical_ipv4(host) else {
            return Err(format!("app_install: non-canonical numeric IP {host:?} is blocked"));
        };
        if is_blocked_v4(v4) {
            return Err(format!("app_install: private/loopback/link-local address {v4} is blocked"));
        }
        return Ok(());
    }
    if !host.split('.').all(|lbl| !lbl.is_empty() && !lbl.starts_with('-') && !lbl.ends_with('-') && lbl.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')) {
        return Err(format!("app_install: invalid hostname {host:?}"));
    }
    let addrs = resolve(host, port)?;
    if addrs.is_empty() {
        return Err(format!("app_install: host {host:?} did not resolve to any address"));
    }
    for sa in addrs {
        if is_blocked_ip(sa.ip()) {
            return Err(format!("app_install: host {host:?} resolved to blocked address {}", sa.ip()));
        }
    }
    Ok(())
}

fn validate_public_http_url(url: &str) -> Result<(), String> {
    validate_url_with_resolver(url, |host, port| {
        (host, port)
            .to_socket_addrs()
            .map(|it| it.collect())
            .map_err(|e| format!("app_install: DNS lookup failed for {host:?}: {e}"))
    })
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
        for (k, v) in root_dict.iter().filter(|(k, _)| !k.starts_with("__")) {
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
        let vals: Vec<&str> = match &args[*k] {
            Value::String(s) => vec![s.as_str()],
            Value::Array(a) => a.iter().filter_map(|v| v.as_str()).collect(),
            _ => vec![],
        };
        for v in vals {
            if tool == "app_install" && v.contains("://") {
                validate_public_http_url(v)?;
                continue;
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
        assert!(s.check("app_install", &mut json!({"path": "https://93.184.215.14/a.ipa"})).is_ok());
        assert!(s.check("sim_addmedia", &mut json!({"paths": ["/home/x/../../etc/shadow"]})).is_err());
        assert!(s.check("batch", &mut json!({"steps": [{"tool": "tap", "target": "x"}, {"tool": "debug_start", "app": "a"}]})).is_err());

        let up = session_upload_dir(&sid).join("t-scope").join("a.png");
        std::fs::create_dir_all(up.parent().unwrap()).unwrap();
        std::fs::write(&up, b"x").unwrap();
        assert!(s.check("sim_addmedia", &mut json!({"paths": [up.to_string_lossy()]})).is_ok());

        // Cross-session isolation: another session MUST NOT access or download this session's uploads
        let other = Scope::Devices { phone: None, session: format!("other-scope-{}", std::process::id()) };
        assert!(other.check("sim_addmedia", &mut json!({"paths": [up.to_string_lossy()]})).is_err());
        assert!(!other.may_download(&up));
        assert!(s.may_download(&up));

        cleanup_session_dirs(&sid);
        cleanup_session_dirs(&format!("other-scope-{}", std::process::id()));

        assert!(Scope::Full.check("debug_command", &mut json!({})).is_ok());
        let one = Scope::Devices { phone: Some("device-a64-nosuch".into()), session: format!("one-{}", std::process::id()) };
        let mut a = json!({"target": "OK"});
        assert!(one.check("tap", &mut a).is_ok());
        assert_eq!(a["phone"], "device-a64-nosuch");
        assert!(one.check("phone_take", &mut json!({})).is_err());
        assert!(one.check("tap", &mut json!({"phone": "someone-else"})).is_err());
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
    fn devices_scope_blocks_host_pasteboard_and_ssrf_urls() {
        let sid = format!("test-ssrf-{}", std::process::id());
        let s = Scope::Devices { phone: None, session: sid.clone() };

        // sim_pasteboard allows get/set, blocks from_host/to_host directly and in batch
        assert!(s.check("sim_pasteboard", &mut json!({"action": "get"})).is_ok());
        assert!(s.check("sim_pasteboard", &mut json!({"action": "set", "text": "hello"})).is_ok());
        assert!(s.check("sim_pasteboard", &mut json!({"action": "from_host"})).is_err());
        assert!(s.check("sim_pasteboard", &mut json!({"action": "to_host"})).is_err());
        assert!(s.check("batch", &mut json!({"steps": [{"tool": "sim_pasteboard", "action": "from_host"}]})).is_err());

        // app_install blocks SSRF schemes, loopback, RFC1918, link-local IMDS, IPv6, Tailscale/CGNAT, and numeric encodings
        let pub_resolver = |_: &str, p: u16| Ok(vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 215, 14)), p)]);
        let priv_resolver = |_: &str, p: u16| Ok(vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)), p)]);
        let lo_resolver = |_: &str, p: u16| Ok(vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), p)]);
        let mixed_resolver = |_: &str, p: u16| {
            Ok(vec![
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 215, 14)), p),
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), p),
            ])
        };

        assert!(validate_url_with_resolver("https://example.com/app.ipa", pub_resolver).is_ok());
        assert!(validate_url_with_resolver("https://93.184.215.14/app.ipa", pub_resolver).is_ok());
        assert!(validate_url_with_resolver("https://rebind.example/app.ipa", priv_resolver).is_err());
        assert!(validate_url_with_resolver("https://rebind.example/app.ipa", lo_resolver).is_err());
        assert!(validate_url_with_resolver("https://dual.example/app.ipa", mixed_resolver).is_err());

        for bad in [
            "http://169.254.169.254/latest/meta-data/",
            "HTTP://169.254.169.254/latest/meta-data/",
            "http://127.0.0.1:7380/api/urls",
            "http://127.0.1.1/app.ipa",
            "http://localhost:7380/api/urls",
            "http://sub.localhost/app.ipa",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://[::1]:7380/",
            "http://[::ffff:127.0.0.1]/app.ipa",
            "http://[::ffff:169.254.169.254]/",
            "http://[64:ff9b::169.254.169.254]/",
            "http://[fe80::1]/app.ipa",
            "http://[fc00::1]/app.ipa",
            "http://10.0.0.1/app.ipa",
            "http://172.16.0.1/app.ipa",
            "http://192.168.1.1/app.ipa",
            "http://100.64.0.1/app.ipa",
            "http://0.0.0.0/app.ipa",
            "http://0.1.2.3/app.ipa",
            "http://2130706433/app.ipa",
            "http://0x7f000001/app.ipa",
            "http://0177.0.0.1/app.ipa",
            "http://127.1/app.ipa",
            "https://example.com@127.0.0.1/app.ipa",
            "file:///etc/passwd",
            "gopher://127.0.0.1:7380/_GET",
            "ftp://93.184.215.14/app.ipa",
        ] {
            assert!(validate_url_with_resolver(bad, pub_resolver).is_err(), "SSRF URL must be blocked: {bad}");
            assert!(s.check("app_install", &mut json!({"path": bad})).is_err(), "app_install must block: {bad}");
        }
        cleanup_session_dirs(&sid);
    }
}
