//! Cross-platform Windows -> Linux/WSL2 MCP path proxy (`FEAT-MCP-1` / Wave O2).
//!
//! Translates Windows host paths (`C:\Users\dev\App.ipa`, `\\?\C:\...`, `\\wsl$\Ubuntu\...`,
//! `\\wsl.localhost\darwinkit\...`) into canonical Linux/WSL2 guest paths for MCP tools
//! (`app_install`, `screenshot`, `sim_documents`, `sim_addmedia`, `xctest_run`, etc.) while
//! strictly preserving every Wave O0 `SEC-9` containment, traversal, device-namespace, ADS,
//! and SMB/UNC isolation guardrail.

use anyhow::{bail, Result};
use serde_json::Value;
use std::path::Path;

/// Default WSL2 Windows-drive mount prefix. Overridable via `X86SIM_WSL_MOUNT_ROOT`.
pub const DEFAULT_WSL_MOUNT_ROOT: &str = "/mnt";

/// Reserved Win32 DOS device names rejected as standalone path components.
const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Configuration for the Windows MCP path proxy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WinPathProxyConfig {
    /// Mount root where Windows drive letters are mounted inside WSL2/Linux (e.g. `"/mnt"`).
    pub wsl_mount_root: String,
    /// Optional explicit allowlist of Windows host root prefixes (case-insensitive, normalized)
    /// when host-side path restriction is enabled. Empty means no extra prefix restriction
    /// beyond structural/traversal checks (Wave O0 `Scope::Devices` still enforces session dirs).
    pub allowed_roots: Vec<String>,
}

impl Default for WinPathProxyConfig {
    fn default() -> Self {
        let root = std::env::var("X86SIM_WSL_MOUNT_ROOT")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| s.starts_with('/') && !s.contains(".."))
            .unwrap_or_else(|| DEFAULT_WSL_MOUNT_ROOT.to_string());
        Self {
            wsl_mount_root: root,
            allowed_roots: Vec::new(),
        }
    }
}

/// Returns true if `raw` looks like a Windows drive, verbatim, or UNC path.
pub fn is_windows_path(raw: &str) -> bool {
    let b = raw.as_bytes();
    if raw.starts_with(r"\\?\")
        || raw.starts_with("//?/")
        || raw.starts_with(r"\\.\")
        || raw.starts_with("//./")
        || raw.starts_with(r"\\")
    {
        return true;
    }
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn is_url(raw: &str) -> bool {
    if let Some((scheme, _)) = raw.split_once("://") {
        !scheme.is_empty()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    } else {
        false
    }
}

fn validate_clean_segments(segments: &[&str], raw: &str) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(segments.len());
    for &seg in segments {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            bail!("path traversal ('..') is forbidden in MCP path {raw:?}");
        }
        if seg.contains(':') {
            bail!("NTFS alternate data stream / colon is forbidden in MCP path {raw:?}");
        }
        if seg.contains('\0') || seg.chars().any(char::is_control) {
            bail!("control character is forbidden in MCP path {raw:?}");
        }
        // Win32 strips trailing spaces and dots from both the full segment and the base stem before
        // checking reserved DOS device names (e.g. `CON .txt`, `NUL.`, `COM1  .ipa`).
        let trimmed = seg.trim_end_matches([' ', '.']);
        if trimmed.is_empty() {
            bail!("invalid whitespace/dot path segment {seg:?} in MCP path {raw:?}");
        }
        let stem = trimmed.split('.').next().unwrap_or(trimmed).trim_end_matches(' ');
        if WINDOWS_RESERVED_NAMES
            .iter()
            .any(|r| stem.eq_ignore_ascii_case(r))
        {
            bail!("reserved Windows device name {seg:?} is forbidden in MCP path {raw:?}");
        }
        out.push(seg.to_string());
    }
    Ok(out)
}

/// Translates a Windows host path (`C:\...`, `\\?\C:\...`, `\\wsl$\<distro>\...`,
/// `\\wsl.localhost\<distro>\...`) into a safe guest/WSL2 POSIX path using `cfg`.
///
/// - Remote URLs (`http://...`, `https://...`, `file://...`) are returned untouched so existing
///   `Scope::Devices` URL/SSRF blocking continues to inspect and reject them.
/// - POSIX paths (`/foo/bar`) are validated for NUL, control characters, and `..` traversal
///   and returned cleanly.
/// - Remote SMB UNC paths (`\\server\share`), Win32 device namespaces (`\\.\PhysicalDrive0`,
///   `\\?\GLOBALROOT\...`, `\\?\Volume{...}`), drive-relative paths (`C:foo`), NTFS ADS
///   (`file.ipa:stream`), reserved DOS names (`CON`, `NUL`, `COM1`), and `..` traversal are
///   strictly rejected.
pub fn translate_win_path_with(raw: &str, cfg: &WinPathProxyConfig) -> Result<String> {
    if raw.is_empty() {
        return Ok(String::new());
    }
    if raw.contains('\0') || raw.chars().any(char::is_control) {
        bail!("control or NUL character is forbidden in MCP path {raw:?}");
    }
    // Preserve URLs intact so Wave O0 SEC-9 URL/SSRF checks still trigger unchanged.
    if is_url(raw) {
        return Ok(raw.to_string());
    }

    // Reject Win32 device namespaces immediately.
    if raw.starts_with(r"\\.\") || raw.starts_with("//./") {
        bail!("Windows device namespace path is forbidden: {raw:?}");
    }

    // Handle verbatim prefix \\?\ or //?/ with a strict allowlist: ONLY case-insensitive
    // `UNC\`/`UNC/` or `<ASCII_ALPHA>:\`/`<ASCII_ALPHA>:/` are permitted. Every other NT object
    // namespace path (`//?/Device/Harddisk0`, `//?/PhysicalDrive0`, `//?/HarddiskVolume1/x`,
    // `\\?\GLOBALROOT\...`, `\\?\Volume{...}`, `\\?\Pipe\...`) is strictly rejected.
    let mut s = raw;
    if let Some(rest) = s.strip_prefix(r"\\?\").or_else(|| s.strip_prefix("//?/")) {
        let rb = rest.as_bytes();
        if rest.len() >= 4
            && rest[..3].eq_ignore_ascii_case("unc")
            && matches!(rb[3], b'\\' | b'/')
        {
            return translate_unc(&rest[4..], raw, cfg);
        }
        let is_verbatim_drive = rb.len() >= 3
            && rb[0].is_ascii_alphabetic()
            && rb[1] == b':'
            && matches!(rb[2], b'\\' | b'/');
        if !is_verbatim_drive {
            bail!("Windows verbatim kernel/device path is forbidden: {raw:?}");
        }
        s = rest;
    }

    // Handle UNC paths: \\wsl$\<distro>\... or \\wsl.localhost\<distro>\...
    if let Some(unc) = s.strip_prefix(r"\\") {
        return translate_unc(unc, raw, cfg);
    }

    // Handle Windows drive letter paths: C:\foo or C:/foo.
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_lowercase();
        let after = &s[2..];
        if !after.starts_with('\\') && !after.starts_with('/') {
            bail!("drive-relative Windows path is forbidden (must be absolute, e.g. C:\\...): {raw:?}");
        }
        let raw_segs: Vec<&str> = after.split(['\\', '/']).collect();
        let segs = validate_clean_segments(&raw_segs, raw)?;
        let mount = cfg.wsl_mount_root.trim_end_matches('/');
        let translated = if segs.is_empty() {
            format!("{mount}/{drive}")
        } else {
            format!("{mount}/{drive}/{}", segs.join("/"))
        };
        enforce_allowed_roots(&translated, cfg)?;
        return Ok(translated);
    }

    // Non-Windows POSIX path: still reject Windows-style backslash traversal or `..`.
    if s.contains('\\') {
        bail!("unexpected backslash in non-Windows MCP path {raw:?}");
    }
    let p = Path::new(s);
    if p.components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        bail!("path traversal ('..') is forbidden in MCP path {raw:?}");
    }
    enforce_allowed_roots(s, cfg)?;
    Ok(s.to_string())
}

fn translate_unc(unc_body: &str, raw: &str, cfg: &WinPathProxyConfig) -> Result<String> {
    let parts: Vec<&str> = unc_body.split(['\\', '/']).collect();
    if parts.len() < 2 || parts[0].is_empty() || parts[1].is_empty() {
        bail!("malformed UNC path: {raw:?}");
    }
    let host = parts[0];
    if !host.eq_ignore_ascii_case("wsl$") && !host.eq_ignore_ascii_case("wsl.localhost") {
        bail!("remote SMB UNC path {raw:?} is blocked (only local WSL UNC or drive paths are allowed)");
    }
    let distro = parts[1];
    if distro == "."
        || distro == ".."
        || !distro
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!("invalid WSL distro name {distro:?} in UNC path {raw:?}");
    }
    let segs = validate_clean_segments(&parts[2..], raw)?;
    let translated = if segs.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", segs.join("/"))
    };
    enforce_allowed_roots(&translated, cfg)?;
    Ok(translated)
}

fn path_under_root_ci(path: &str, root: &str) -> bool {
    let p = path.trim_end_matches('/');
    let r = root.trim_end_matches('/');
    if r.is_empty() {
        return path.starts_with('/');
    }
    if p.len() < r.len() || !p[..r.len()].eq_ignore_ascii_case(r) {
        return false;
    }
    p.len() == r.len() || p.as_bytes()[r.len()] == b'/'
}

fn enforce_allowed_roots(translated: &str, cfg: &WinPathProxyConfig) -> Result<()> {
    if cfg.allowed_roots.is_empty() {
        return Ok(());
    }
    let mount_prefix = format!("{}/", cfg.wsl_mount_root.trim_end_matches('/'));
    let is_win_mount = translated.len() > mount_prefix.len()
        && translated[..mount_prefix.len()].eq_ignore_ascii_case(&mount_prefix);
    let norm = Path::new(translated);
    let ok = cfg.allowed_roots.iter().any(|root| {
        if is_win_mount {
            path_under_root_ci(translated, root)
        } else {
            norm.starts_with(Path::new(root))
        }
    });
    if !ok {
        bail!("translated path {translated:?} is outside configured allowed roots");
    }
    Ok(())
}

/// Convenience wrapper using default environment-aware configuration.
pub fn translate_win_path(raw: &str) -> Result<String> {
    translate_win_path_with(raw, &WinPathProxyConfig::default())
}

/// Known MCP tool path-argument keys that accept host paths (kept in sync with `share/mcphttp/scope.rs`).
pub const MCP_PATH_KEYS: &[(&str, &[&str])] = &[
    ("app_install", &["path"]),
    ("screenshot", &["path"]),
    ("sim_record_video", &["path"]),
    ("sim_screenshot", &["path"]),
    ("sim_documents", &["paths"]),
    ("sim_addmedia", &["paths"]),
    ("sim_install_app_data", &["path"]),
    ("sim_capture", &["out"]),
    ("sim_diagnose", &["output"]),
    ("net_mock", &["body_file"]),
    ("profile_stop", &["out"]),
    ("screen_compare", &["baseline", "image", "diff"]),
    ("debug_start", &["symbols"]),
    (
        "xctest_run",
        &[
            "app",
            "test_bundle",
            "xctestrun",
            "products",
            "ui_test_runner",
            "spm",
            "result_bundle",
            "baselines_project",
        ],
    ),
];

/// Rewrites Windows path arguments in an MCP tool's JSON argument object in place.
/// Returns `Ok(true)` if any path argument was rewritten, `Ok(false)` if unchanged,
/// or `Err` if any path violated security/traversal checks.
pub fn proxy_tool_args_with(
    tool: &str,
    args: &mut Value,
    cfg: &WinPathProxyConfig,
) -> Result<bool> {
    let mut changed = false;
    if tool == "batch" {
        if let Some(steps) = args.get_mut("steps").and_then(Value::as_array_mut) {
            for step in steps {
                let st_tool = step
                    .get("tool")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !st_tool.is_empty() && st_tool != "batch" && proxy_tool_args_with(&st_tool, step, cfg)? {
                    changed = true;
                }
            }
        }
        return Ok(changed);
    }
    let Some((_, keys)) = MCP_PATH_KEYS.iter().find(|(t, _)| *t == tool) else {
        return Ok(false);
    };
    let Some(obj) = args.as_object_mut() else {
        return Ok(false);
    };
    for &key in *keys {
        let Some(val) = obj.get_mut(key) else {
            continue;
        };
        match val {
            Value::Null => {}
            Value::String(s) => {
                if is_windows_path(s) {
                    let translated = translate_win_path_with(s, cfg)?;
                    if translated != *s {
                        *s = translated;
                        changed = true;
                    }
                } else if !is_url(s) && s.contains("..") {
                    // Reject POSIX traversal consistently as well.
                    let _ = translate_win_path_with(s, cfg)?;
                }
            }
            Value::Array(arr) => {
                for item in arr.iter_mut() {
                    if let Value::String(s) = item {
                        if is_windows_path(s) {
                            let translated = translate_win_path_with(s, cfg)?;
                            if translated != *s {
                                *s = translated;
                                changed = true;
                            }
                        } else if !is_url(s) && s.contains("..") {
                            let _ = translate_win_path_with(s, cfg)?;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(changed)
}

/// Rewrites Windows path arguments in an MCP tool's JSON argument object using default config.
pub fn proxy_tool_args(tool: &str, args: &mut Value) -> Result<bool> {
    proxy_tool_args_with(tool, args, &WinPathProxyConfig::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cfg() -> WinPathProxyConfig {
        WinPathProxyConfig {
            wsl_mount_root: "/mnt".into(),
            allowed_roots: vec![],
        }
    }

    #[test]
    fn translates_drive_verbatim_and_wsl_unc_paths() {
        assert_eq!(
            translate_win_path_with(r"C:\Users\dev\My App\Demo.ipa", &cfg()).unwrap(),
            "/mnt/c/Users/dev/My App/Demo.ipa"
        );
        assert_eq!(
            translate_win_path_with(r"\\?\D:\builds\out\screen.jpg", &cfg()).unwrap(),
            "/mnt/d/builds/out/screen.jpg"
        );
        assert_eq!(
            translate_win_path_with("//?/E:/Artifacts/App.app", &cfg()).unwrap(),
            "/mnt/e/Artifacts/App.app"
        );
        assert_eq!(
            translate_win_path_with(r"\\wsl$\Ubuntu-24.04\home\dev\app.ipa", &cfg()).unwrap(),
            "/home/dev/app.ipa"
        );
        assert_eq!(
            translate_win_path_with(r"\\wsl.localhost\darwinkit\tmp\shot.png", &cfg()).unwrap(),
            "/tmp/shot.png"
        );
        assert_eq!(
            translate_win_path_with(r"\\?\UNC\wsl.localhost\darwinkit\var\data\a.txt", &cfg()).unwrap(),
            "/var/data/a.txt"
        );
        assert_eq!(
            translate_win_path_with("//?/Unc/wsl$/Ubuntu/tmp/ok.ipa", &cfg()).unwrap(),
            "/tmp/ok.ipa"
        );
        // POSIX paths and URLs pass through safely
        assert_eq!(
            translate_win_path_with("/tmp/mcp-upload/s1/a.ipa", &cfg()).unwrap(),
            "/tmp/mcp-upload/s1/a.ipa"
        );
        assert_eq!(
            translate_win_path_with("https://example.com/a.ipa", &cfg()).unwrap(),
            "https://example.com/a.ipa"
        );
    }

    #[test]
    fn blocks_traversal_ads_device_namespace_and_remote_smb() {
        for bad in [
            r"C:\Users\..\..\etc\passwd",
            r"\\?\C:\Users\dev\..\secret.pem",
            r"\\wsl$\Ubuntu\home\..\etc\shadow",
            r"C:\Users\dev\app.ipa:hidden",
            r"\\.\PhysicalDrive0",
            r"\\?\GLOBALROOT\Device\Harddisk0",
            r"\\?\Volume{1234}\foo",
            "//?/Device/Harddisk0",
            "//?/PhysicalDrive0",
            "//?/HarddiskVolume1/x",
            "//?/Unc/evil-server/share/a.ipa",
            r"\\evil-server\share\payload.ipa",
            r"\\?\UNC\evil-server\share\payload.ipa",
            r"C:relative\app.ipa",
            r"\\?\C:relative\app.ipa",
            r"C:\Users\dev\CON.txt",
            r"C:\Users\dev\CON .txt",
            r"C:\Users\dev\COM1  .ipa",
            r"C:\Users\dev\NUL.",
            r"C:\Users\dev\NUL",
            "C:\\Users\\dev\\bad\0file.ipa",
            "C:\\Users\\dev\\bad\nfile.ipa",
            "/tmp/mcp-upload/../../etc/passwd",
        ] {
            assert!(
                translate_win_path_with(bad, &cfg()).is_err(),
                "expected rejection for malicious path {bad:?}"
            );
        }
    }

    #[test]
    fn proxy_rewrites_tool_and_batch_args_and_respects_allowed_roots() {
        let mut args = json!({"path": r"C:\Users\dev\Demo.ipa", "phone": "iPhone"});
        assert!(proxy_tool_args_with("app_install", &mut args, &cfg()).unwrap());
        assert_eq!(args["path"], "/mnt/c/Users/dev/Demo.ipa");

        let mut docs = json!({
            "action": "add",
            "paths": [r"\\?\C:\Users\dev\doc1.pdf", r"\\wsl$\Ubuntu\tmp\doc2.txt"]
        });
        assert!(proxy_tool_args_with("sim_documents", &mut docs, &cfg()).unwrap());
        assert_eq!(docs["paths"][0], "/mnt/c/Users/dev/doc1.pdf");
        assert_eq!(docs["paths"][1], "/tmp/doc2.txt");

        let mut batch = json!({
            "steps": [
                {"tool": "screenshot", "path": r"D:\shots\s1.jpg"},
                {"tool": "tap", "target": "OK"}
            ]
        });
        assert!(proxy_tool_args_with("batch", &mut batch, &cfg()).unwrap());
        assert_eq!(batch["steps"][0]["path"], "/mnt/d/shots/s1.jpg");

        // Enforce allowed_roots restriction (case-insensitive for Windows /mnt/<drive> paths,
        // without falsely matching sibling prefixes like /mnt/c/allowed2).
        let restricted = WinPathProxyConfig {
            wsl_mount_root: "/mnt".into(),
            allowed_roots: vec!["/mnt/c/allowed".into()],
        };
        let mut ok_args = json!({"path": r"C:\allowed\app.ipa"});
        assert!(proxy_tool_args_with("app_install", &mut ok_args, &restricted).unwrap());
        let mut ok_ci_args = json!({"path": r"C:\ALLOWED\Sub\App.ipa"});
        assert!(proxy_tool_args_with("app_install", &mut ok_ci_args, &restricted).unwrap());
        let mut sibling_denied = json!({"path": r"C:\allowed2\app.ipa"});
        assert!(proxy_tool_args_with("app_install", &mut sibling_denied, &restricted).is_err());
        let mut denied_args = json!({"path": r"C:\Windows\System32\cmd.exe"});
        assert!(proxy_tool_args_with("app_install", &mut denied_args, &restricted).is_err());
    }
}
